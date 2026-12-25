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

use rasklad_core::{Engine, EngineAction, ModifierState, PhysicalKey};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, TryLockError};
use std::time::{Duration, Instant};

const HOOK_TRY_LOCK_ATTEMPTS: usize = 128;
const DOUBLE_SHIFT_WINDOW: Duration = Duration::from_millis(350);

pub const VK_RETURN_CODE: u16 = 0x0D;
pub const VK_LSHIFT_CODE: u32 = 0xA0;
pub const VK_RSHIFT_CODE: u32 = 0xA1;

/// Physical key event captured while a Windows replacement is in flight (`Replaying` queue).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueuedWinKey {
    pub vk: u16,
    pub scan: u16,
    pub extended: bool,
    pub is_up: bool,
    pub mods: ModifierState,
}

/// Feed a drained batch of queued physical keys back into `Engine` preserving their captured
/// `ModifierState`, and roll back any unheld `Replace`/`Undo` actions that cannot perform
/// `SendInput` here so layout, `total_corrections`, and Undo state stay synchronized.
pub fn feed_queued_keys_to_engine(
    engine: &mut Engine,
    batch: &[QueuedWinKey],
    drop_enter: bool,
    now: Instant,
) {
    for &q in batch {
        if drop_enter && q.vk == VK_RETURN_CODE {
            continue;
        }
        let key = PhysicalKey::from_win_scan(q.scan, q.extended, q.vk as u32);
        let layout_before = engine.layout();
        let act = if !q.is_up {
            engine.on_key_down(key, q.mods, now)
        } else {
            engine.on_key_up(key, now)
        };
        match act {
            EngineAction::Replace(_) => {
                engine.rollback_unconfirmed_replacement(layout_before);
            }
            EngineAction::Undo(_) => {
                engine.rollback_unconfirmed_undo(layout_before, false);
            }
            EngineAction::Pass | EngineAction::ConvertSelection => {}
        }
    }
}

/// Tracks CapsLock toggle state on the Windows `WH_KEYBOARD_LL` thread across both physical
/// non-repeat presses and synthetic `VK_CAPITAL` events (including our own Inverted-CapsLock
/// `SendInput` toggles so `capslock_on` never becomes permanently inverted).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapsLockTracker {
    capslock_on: bool,
    synth_down: bool,
}

impl CapsLockTracker {
    pub const fn new(initial: bool) -> Self {
        Self {
            capslock_on: initial,
            synth_down: false,
        }
    }

    #[inline]
    pub const fn is_on(&self) -> bool {
        self.capslock_on
    }

    pub fn on_physical_capslock(&mut self, is_down: bool, is_repeat: bool) {
        if is_down && !is_repeat {
            self.capslock_on = !self.capslock_on;
        }
    }

    pub fn on_synthetic_capslock(&mut self, is_down: bool) {
        if is_down {
            if !self.synth_down {
                self.capslock_on = !self.capslock_on;
                self.synth_down = true;
            }
        } else {
            self.synth_down = false;
        }
    }
}

/// Pure double-Shift tap detector used by the Windows hook thread to arm a hold on the second
/// Shift key-up within 350 ms without delaying Shift itself.
#[derive(Debug, Default, Clone, Copy)]
pub struct DoubleShiftDetector {
    armed_vk: Option<u32>,
    last_tap: Option<(u32, Instant)>,
}

impl DoubleShiftDetector {
    pub fn reset(&mut self) {
        self.armed_vk = None;
        self.last_tap = None;
    }

    pub fn on_key_down(
        &mut self,
        vk: u32,
        is_repeat: bool,
        mods: ModifierState,
        other_shift_down: bool,
    ) {
        if (vk == VK_LSHIFT_CODE || vk == VK_RSHIFT_CODE)
            && !is_repeat
            && !mods.ctrl
            && !mods.alt
            && !mods.meta
            && !other_shift_down
        {
            self.armed_vk = Some(vk);
        } else {
            self.reset();
        }
    }

    pub fn on_key_up(&mut self, vk: u32, now: Instant) -> bool {
        if (vk == VK_LSHIFT_CODE || vk == VK_RSHIFT_CODE) && self.armed_vk == Some(vk) {
            self.armed_vk = None;
            if let Some((prev_vk, prev_time)) = self.last_tap {
                if prev_vk == vk && now.saturating_duration_since(prev_time) <= DOUBLE_SHIFT_WINDOW
                {
                    self.last_tap = None;
                    return true;
                }
            }
            self.last_tap = Some((vk, now));
        }
        false
    }
}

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

    #[test]
    fn feed_queued_keys_preserves_modifiers_and_rolls_back_unheld_actions() {
        use rasklad_core::{encode_text_as_strokes, FieldState, Layout, RaskladConfig};

        let cfg = RaskladConfig {
            strict_password_guard: false,
            auto_learn_on_undo: true,
            ..Default::default()
        };
        let mut engine = Engine::new(cfg, Layout::En, true);
        engine.set_focus(Some("notepad"), FieldState::EditableNormal);
        let now = Instant::now();
        let plain = ModifierState::default();

        // 1. Perform a confirmed replacement (`ghbdtn` + Space -> `привет`, layout Ru, corrections=1).
        for s in encode_text_as_strokes("ghbdtn", Layout::En) {
            assert_eq!(engine.on_key_down(s.key, plain, now), EngineAction::Pass);
        }
        assert!(matches!(
            engine.on_key_down(PhysicalKey::Space, plain, now),
            EngineAction::Replace(_)
        ));
        assert_eq!(engine.layout(), Layout::Ru);
        assert_eq!(engine.total_corrections(), 1);

        // 2. Queued Backspace immediately after Replace triggers EngineAction::Undo -> MUST be
        //    rolled back so layout stays Ru, total_corrections stays 1, and undo-learning stays empty!
        let queued_bs = [QueuedWinKey {
            vk: 0x08,
            scan: 0x0E,
            extended: false,
            is_up: false,
            mods: plain,
        }];
        feed_queued_keys_to_engine(&mut engine, &queued_bs, false, now);
        assert_eq!(engine.layout(), Layout::Ru);
        assert_eq!(engine.total_corrections(), 1);
        assert!(!engine.is_session_ignored("ghbdtn"));

        // 3. Queued shifted letter + rest of word + Space (`Ghbdtn `) in EN layout:
        //    first test queued Replace rollback (Space inside batch does NOT mutate layout/counter).
        engine.set_layout(Layout::En, false);
        let shift_mods = ModifierState {
            shift: true,
            ..Default::default()
        };
        let mut queued_word_and_space = vec![
            QueuedWinKey {
                vk: 0x47,
                scan: 0x22, // G
                extended: false,
                is_up: false,
                mods: shift_mods,
            },
            QueuedWinKey {
                vk: 0x48,
                scan: 0x23, // H
                extended: false,
                is_up: false,
                mods: plain,
            },
            QueuedWinKey {
                vk: 0x42,
                scan: 0x30, // B
                extended: false,
                is_up: false,
                mods: plain,
            },
            QueuedWinKey {
                vk: 0x44,
                scan: 0x20, // D
                extended: false,
                is_up: false,
                mods: plain,
            },
            QueuedWinKey {
                vk: 0x54,
                scan: 0x14, // T
                extended: false,
                is_up: false,
                mods: plain,
            },
            QueuedWinKey {
                vk: 0x4E,
                scan: 0x31, // N
                extended: false,
                is_up: false,
                mods: plain,
            },
        ];
        // Feed letters WITHOUT Space first and verify Shift modifier was preserved (`Привет`, not `привет`)!
        feed_queued_keys_to_engine(&mut engine, &queued_word_and_space, false, now);
        match engine.on_key_down(PhysicalKey::Space, plain, now) {
            EngineAction::Replace(plan) => {
                assert_eq!(
                    plan.replacement_text, "Привет",
                    "queued Shift modifier must be preserved when feeding Engine"
                );
            }
            other => panic!("expected Replace with capitalized Привет, got {other:?}"),
        }

        // Now feed full word + Space inside the queued batch -> unheld Replace MUST roll back!
        engine.set_layout(Layout::En, false);
        let corrections_before = engine.total_corrections();
        queued_word_and_space.push(QueuedWinKey {
            vk: 0x20,
            scan: 0x39, // Space
            extended: false,
            is_up: false,
            mods: plain,
        });
        feed_queued_keys_to_engine(&mut engine, &queued_word_and_space, false, now);
        assert_eq!(
            engine.layout(),
            Layout::En,
            "queued Space triggering Replace without SendInput must roll back layout"
        );
        assert_eq!(
            engine.total_corrections(),
            corrections_before,
            "queued Space triggering Replace without SendInput must roll back total_corrections"
        );

        // 4. Queued Ctrl+A clears buffer instead of being misread as plain 'a' without Ctrl.
        let ctrl_mods = ModifierState {
            ctrl: true,
            ..Default::default()
        };
        feed_queued_keys_to_engine(
            &mut engine,
            &[
                QueuedWinKey {
                    vk: 0x47,
                    scan: 0x22,
                    extended: false,
                    is_up: false,
                    mods: plain,
                },
                QueuedWinKey {
                    vk: 0x41,
                    scan: 0x1E,
                    extended: false,
                    is_up: false,
                    mods: ctrl_mods,
                },
            ],
            false,
            now,
        );
        // Pressing Space after Ctrl+A must Pass (buffer was cleared by Ctrl shortcut).
        assert_eq!(
            engine.on_key_down(PhysicalKey::Space, plain, now),
            EngineAction::Pass
        );
    }

    #[test]
    fn capslock_tracker_syncs_on_own_synthetic_vk_capital_and_ignores_repeat() {
        let mut caps = CapsLockTracker::new(false);
        assert!(!caps.is_on());

        // Physical press turns CapsLock ON; autorepeat does not flip it back.
        caps.on_physical_capslock(true, false);
        assert!(caps.is_on());
        caps.on_physical_capslock(true, true);
        assert!(caps.is_on());
        caps.on_physical_capslock(false, false);
        assert!(caps.is_on());

        // Own synthetic VK_CAPITAL (Inverted-CapsLock toggle_capslock = true) flips OFF cleanly!
        caps.on_synthetic_capslock(true);
        assert!(!caps.is_on());
        caps.on_synthetic_capslock(false);
        assert!(!caps.is_on());

        // Undo re-toggle flips back ON cleanly!
        caps.on_synthetic_capslock(true);
        assert!(caps.is_on());
        caps.on_synthetic_capslock(false);
        assert!(caps.is_on());
    }

    #[test]
    fn double_shift_detector_requires_two_pure_same_shift_taps_within_window() {
        let mut det = DoubleShiftDetector::default();
        let plain = ModifierState::default();
        let t0 = Instant::now();

        // Shift -> letter -> Shift does NOT fire.
        det.on_key_down(VK_LSHIFT_CODE, false, plain, false);
        det.on_key_down(
            0x41,
            false,
            ModifierState {
                shift: true,
                ..plain
            },
            false,
        );
        assert!(!det.on_key_up(VK_LSHIFT_CODE, t0 + Duration::from_millis(20)));

        // Two pure LeftShift taps within 350ms fire on the second key-up.
        det.on_key_down(VK_LSHIFT_CODE, false, plain, false);
        assert!(!det.on_key_up(VK_LSHIFT_CODE, t0 + Duration::from_millis(100)));
        det.on_key_down(VK_LSHIFT_CODE, false, plain, false);
        assert!(det.on_key_up(VK_LSHIFT_CODE, t0 + Duration::from_millis(220)));

        // Mismatched LeftShift then RightShift does NOT fire.
        det.on_key_down(VK_LSHIFT_CODE, false, plain, false);
        assert!(!det.on_key_up(VK_LSHIFT_CODE, t0 + Duration::from_millis(400)));
        det.on_key_down(VK_RSHIFT_CODE, false, plain, false);
        assert!(!det.on_key_up(VK_RSHIFT_CODE, t0 + Duration::from_millis(480)));
    }
}
