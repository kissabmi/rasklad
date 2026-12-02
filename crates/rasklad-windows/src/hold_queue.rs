//! Synchronized hold-and-queue state shared between the Windows `WH_KEYBOARD_LL` hook thread
//! and the worker thread.
//!
//! Eliminates BOTH races under a single `Mutex`:
//! 1. Queue-close race: worker calls `drain_or_finish(hold_id)` in a loop, clearing `phase` and
//!    `replaying_active` atomically ONLY when NO queued keys for `<= hold_id` remain; hook
//!    re-checks `phase` under the SAME mutex before appending & suppressing a key.
//! 2. Timeout-vs-SendInput race: worker atomically claims `Holding(hold_id) -> Replaying(hold_id)`
//!    via `try_claim_for_replay(hold_id)` immediately before `SendInput`. If the hook already
//!    expired the hold on timeout, `try_claim_for_replay` returns `false` so stale Backspaces can
//!    NEVER delete newly typed characters; once claimed `Replaying`, a soft timeout does not cut
//!    out from under `SendInput`!

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, TryLockError};

const HOOK_TRY_LOCK_ATTEMPTS: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnqueueResult {
    /// Key was appended to the active hold's queue; hook should suppress it.
    Queued,
    /// Hold already closed (or expired); hook MUST NOT suppress this key.
    HoldClosed,
    /// Hold queue hit its safety bound; hook should expire hold and pass key through.
    QueueFull,
    /// Mutex remained contended beyond bounded non-blocking spin; hook should pass key through.
    Contended,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HoldPhase {
    Idle,
    /// Hook started hold; worker is classifying / probing UIA / switching HKL.
    Holding(u64),
    /// Worker atomically claimed `hold_id` right before `SendInput`.
    Replaying(u64),
}

struct HoldQueueInner<T> {
    phase: HoldPhase,
    queued: Vec<(u64, T)>,
}

pub struct HoldQueue<T> {
    /// Lock-free fast-path hint so 99.9% of non-held hook keystrokes and focus polls avoid locking.
    /// Authoritative state is ALWAYS `inner.phase` under `self.inner`!
    replaying_active: AtomicBool,
    inner: Mutex<HoldQueueInner<T>>,
}

impl<T> Default for HoldQueue<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> HoldQueue<T> {
    pub fn new() -> Self {
        Self {
            replaying_active: AtomicBool::new(false),
            inner: Mutex::new(HoldQueueInner {
                phase: HoldPhase::Idle,
                queued: Vec::with_capacity(16),
            }),
        }
    }

    #[inline]
    pub fn is_replaying(&self) -> bool {
        self.replaying_active.load(Ordering::Acquire)
    }

    fn try_lock_bounded(&self) -> Option<std::sync::MutexGuard<'_, HoldQueueInner<T>>> {
        for attempt in 0..HOOK_TRY_LOCK_ATTEMPTS {
            match self.inner.try_lock() {
                Ok(guard) => return Some(guard),
                Err(TryLockError::Poisoned(p)) => return Some(p.into_inner()),
                Err(TryLockError::WouldBlock) => {
                    if attempt < 32 {
                        std::hint::spin_loop();
                    } else {
                        std::thread::yield_now();
                    }
                }
            }
        }
        None
    }

    /// Attempt to start a new hold with `hold_id` from the hook thread.
    /// Returns `false` if another hold is still active or mutex could not be acquired promptly.
    pub fn try_begin_hold(&self, hold_id: u64) -> bool {
        if hold_id == 0 {
            return false;
        }
        let Some(mut guard) = self.try_lock_bounded() else {
            return false;
        };
        if guard.phase != HoldPhase::Idle {
            return false;
        }
        guard.phase = HoldPhase::Holding(hold_id);
        self.replaying_active.store(true, Ordering::Release);
        true
    }

    /// Atomically verify `hold_id` is STILL active (not expired/closed by the hook) and transition
    /// it from `Holding(hold_id)` -> `Replaying(hold_id)` under the `HoldQueue` mutex RIGHT BEFORE
    /// `SendInput`. Returns `false` if the hold already timed out or closed!
    pub fn try_claim_for_replay(&self, hold_id: u64) -> bool {
        if hold_id == 0 {
            return false;
        }
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if guard.phase == HoldPhase::Holding(hold_id) {
            guard.phase = HoldPhase::Replaying(hold_id);
            true
        } else {
            false
        }
    }

    /// Verify under the `HoldQueue` mutex that `hold_id` is STILL actively in `Replaying(hold_id)`
    /// (i.e. NOT expired to `Idle` by the hard watchdog) immediately before `SendInput`.
    pub fn is_replaying_hold(&self, hold_id: u64) -> bool {
        if hold_id == 0 {
            return false;
        }
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.phase == HoldPhase::Replaying(hold_id)
    }

    /// Re-verify `expected_hold_id` under the SAME mutex as `drain_or_finish` before queuing `item`.
    pub fn try_enqueue(&self, expected_hold_id: u64, item: T, max_len: usize) -> EnqueueResult {
        if expected_hold_id == 0 {
            return EnqueueResult::HoldClosed;
        }
        let Some(mut guard) = self.try_lock_bounded() else {
            return EnqueueResult::Contended;
        };
        let active_match = matches!(
            guard.phase,
            HoldPhase::Holding(id) | HoldPhase::Replaying(id) if id == expected_hold_id
        );
        if !active_match {
            return EnqueueResult::HoldClosed;
        }
        if guard.queued.len() >= max_len {
            return EnqueueResult::QueueFull;
        }
        guard.queued.push((expected_hold_id, item));
        EnqueueResult::Queued
    }

    /// Attempt to expire `expected_hold_id` from the hook thread.
    /// - When `force == false` (soft 220 ms deadline): expires `Holding(expected_hold_id)` -> `Idle`
    ///   and returns `true`, but returns `false` if the worker already claimed `Replaying(expected_hold_id)`
    ///   so keys arriving during <1 ms `SendInput` stay cleanly queued in order.
    /// - When `force == true` (hard deadline / queue saturation): releases `expected_hold_id`
    ///   and returns `true`.
    /// - Returns `false` if the mutex remained contended beyond bounded non-blocking spin so the
    ///   caller never assumes expiration succeeded without actually mutating `phase`.
    /// - Returns `true` if `expected_hold_id` is already closed/idle.
    pub fn expire_hold(&self, expected_hold_id: u64, force: bool) -> bool {
        let Some(mut guard) = self.try_lock_bounded() else {
            return false;
        };
        match guard.phase {
            HoldPhase::Holding(id) if id == expected_hold_id => {
                guard.phase = HoldPhase::Idle;
                self.replaying_active.store(false, Ordering::Release);
                true
            }
            HoldPhase::Replaying(id) if id == expected_hold_id => {
                if force {
                    guard.phase = HoldPhase::Idle;
                    self.replaying_active.store(false, Ordering::Release);
                    true
                } else {
                    false
                }
            }
            _ => true,
        }
    }

    /// Atomically drain queued keys belonging to `<= hold_id`, OR close `hold_id` when empty!
    ///
    /// - Returns `Some(batch)` while at least one queued key for `<= hold_id` exists (keeping
    ///   `phase` / `replaying_active` asserted so the hook continues queuing in order).
    /// - Returns `None` once NO queued keys for `<= hold_id` remain, clearing `phase` to `Idle`
    ///   and `replaying_active` to `false` under the exact same mutex acquisition!
    pub fn drain_or_finish(&self, hold_id: u64) -> Option<Vec<T>> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let mut drained = Vec::new();
        let mut remaining = Vec::new();
        for (item_hid, item) in guard.queued.drain(..) {
            if item_hid <= hold_id {
                drained.push(item);
            } else {
                remaining.push((item_hid, item));
            }
        }
        guard.queued = remaining;
        if !drained.is_empty() {
            return Some(drained);
        }
        if matches!(
            guard.phase,
            HoldPhase::Holding(id) | HoldPhase::Replaying(id) if id == hold_id
        ) {
            guard.phase = HoldPhase::Idle;
            self.replaying_active.store(false, Ordering::Release);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn enqueue_after_drain_or_finish_returns_hold_closed_and_strands_nothing() {
        let q = HoldQueue::<u32>::new();
        assert!(q.try_begin_hold(1));
        assert!(q.try_claim_for_replay(1));
        assert!(q.is_replaying());
        assert_eq!(q.try_enqueue(1, 10, 64), EnqueueResult::Queued);
        assert_eq!(q.try_enqueue(1, 20, 64), EnqueueResult::Queued);

        // First drain returns queued keys and keeps hold open.
        assert_eq!(q.drain_or_finish(1), Some(vec![10, 20]));
        assert!(q.is_replaying());
        // Late key arriving before final close is still queued and drained!
        assert_eq!(q.try_enqueue(1, 30, 64), EnqueueResult::Queued);
        assert_eq!(q.drain_or_finish(1), Some(vec![30]));

        // Queue is now empty -> closes atomically under the same mutex!
        assert_eq!(q.drain_or_finish(1), None);
        assert!(!q.is_replaying());

        // Any subsequent enqueue for hold 1 MUST see HoldClosed and NEVER strand the key!
        assert_eq!(q.try_enqueue(1, 40, 64), EnqueueResult::HoldClosed);
        assert!(q.inner.lock().unwrap().queued.is_empty());
    }

    #[test]
    fn expired_hold_cannot_be_claimed_for_send_input_replay() {
        let q = HoldQueue::<u32>::new();
        assert!(q.try_begin_hold(1));
        assert_eq!(q.try_enqueue(1, 100, 64), EnqueueResult::Queued);

        // Soft 220 ms watchdog expires Holding(1) before worker reaches SendInput.
        assert!(q.expire_hold(1, false));
        assert!(!q.is_replaying());

        // Worker arrives late -> MUST NOT be allowed to claim & fire SendInput Backspaces!
        assert!(!q.try_claim_for_replay(1));

        // Pre-expiry queued key is still drained cleanly without stealing newer holds.
        assert!(q.try_begin_hold(2));
        assert_eq!(q.try_enqueue(2, 200, 64), EnqueueResult::Queued);
        assert_eq!(q.drain_or_finish(1), Some(vec![100]));
        assert_eq!(q.drain_or_finish(1), None);
        assert!(q.is_replaying());
        assert!(q.try_claim_for_replay(2));
        assert_eq!(q.drain_or_finish(2), Some(vec![200]));
        assert_eq!(q.drain_or_finish(2), None);
        assert!(!q.is_replaying());
    }

    #[test]
    fn claimed_replaying_hold_resists_soft_timeout_but_yields_to_hard_timeout() {
        let q = HoldQueue::<u32>::new();
        assert!(q.try_begin_hold(5));
        assert!(q.try_claim_for_replay(5));

        // Soft deadline MUST NOT cancel an actively executing SendInput!
        assert!(!q.expire_hold(5, false));
        assert!(q.is_replaying());
        assert_eq!(q.try_enqueue(5, 55, 64), EnqueueResult::Queued);

        // Hard deadline CAN still force-release as a last-resort anti-freeze guard.
        assert!(q.is_replaying_hold(5));
        assert!(!q.is_replaying_hold(6));
        assert!(q.expire_hold(5, true));
        assert!(!q.is_replaying());
        assert!(!q.is_replaying_hold(5));
        assert_eq!(q.drain_or_finish(5), Some(vec![55]));
        assert_eq!(q.drain_or_finish(5), None);
    }

    #[test]
    fn expire_hold_returns_false_under_contention_without_mutating_state() {
        let q = Arc::new(HoldQueue::<u32>::new());
        assert!(q.try_begin_hold(7));
        assert!(q.try_claim_for_replay(7));
        assert!(q.is_replaying_hold(7));

        let guard = q.inner.lock().unwrap();
        let q_hook = Arc::clone(&q);
        let handle =
            thread::spawn(move || (q_hook.expire_hold(7, true), q_hook.expire_hold(7, false)));
        let (force_res, soft_res) = handle.join().unwrap();
        assert!(!force_res, "contended force expire MUST return false");
        assert!(!soft_res, "contended soft expire MUST return false");
        drop(guard);

        // State must remain unchanged after contended attempts.
        assert!(q.is_replaying());
        assert!(q.is_replaying_hold(7));
        assert!(q.expire_hold(7, true));
        assert!(!q.is_replaying());
        assert!(!q.is_replaying_hold(7));
    }

    #[test]
    fn concurrent_stress_never_strands_or_duplicates_keys() {
        let q = Arc::new(HoldQueue::<u64>::new());
        let total_holds = 2_000u64;
        let q_worker = Arc::clone(&q);
        let (hold_tx, hold_rx) = std::sync::mpsc::channel::<u64>();

        let worker = thread::spawn(move || {
            let mut drained_keys = Vec::new();
            while let Ok(hid) = hold_rx.recv() {
                let _ = q_worker.try_claim_for_replay(hid);
                while let Some(batch) = q_worker.drain_or_finish(hid) {
                    drained_keys.extend(batch);
                }
            }
            drained_keys
        });

        let mut passed_through = Vec::new();
        let mut expected_all = Vec::new();
        let mut seq = 1u64;

        for hid in 1..=total_holds {
            while !q.try_begin_hold(hid) {
                thread::yield_now();
            }
            hold_tx.send(hid).unwrap();
            // Hammer try_enqueue concurrently while worker is claiming, draining & closing `hid`!
            for _ in 0..8 {
                let k = seq;
                seq += 1;
                expected_all.push(k);
                match q.try_enqueue(hid, k, 64) {
                    EnqueueResult::Queued => {}
                    EnqueueResult::HoldClosed
                    | EnqueueResult::QueueFull
                    | EnqueueResult::Contended => {
                        passed_through.push(k);
                    }
                }
            }
        }
        drop(hold_tx);
        let mut drained = worker.join().unwrap();

        assert!(
            q.inner.lock().unwrap().queued.is_empty(),
            "zero keys may ever remain stranded after all holds finish!"
        );
        assert!(!q.is_replaying());

        drained.extend(passed_through);
        drained.sort_unstable();
        assert_eq!(drained, expected_all);
    }
}
