//! Strictly non-blocking `WH_KEYBOARD_LL` + `WH_MOUSE_LL` hook layer.
//! - Zero classification, zero I/O, zero `Engine` mutex contention inside `LowLevelKeyboardProc`!
//! - Key state (`phys_pressed`, `capslock`) lives thread-locally on the hook thread (`RefCell`).
//! - O(1) atomic `HoldPolicyBits` decides instantly whether a trigger key should be held & queued
//!   while the worker thread classifies, verifies UIA/focus, switches HKL, and executes `SendInput`.

use crate::hold_queue::{CapsLockTracker, DoubleShiftDetector, EnqueueResult, HoldQueue};
use crate::inject::{QueuedWinKey, RASKLAD_MAGIC_EXTRA_INFO};
use rasklad_core::ModifierState;
use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, VK_BACK, VK_CAPITAL, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_PAUSE,
    VK_RCONTROL, VK_RETURN, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SPACE, VK_Z,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, PostThreadMessageW, SetWindowsHookExW,
    TranslateMessage, UnhookWindowsHookEx, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, LLKHF_INJECTED, MSG,
    WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_QUIT,
    WM_RBUTTONDOWN, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

const REPLAY_DEADLINE: Duration = Duration::from_millis(220);
const HARD_REPLAY_DEADLINE: Duration = Duration::from_millis(440);
const MAX_QUEUED_KEYS: usize = 64;

// Bitflags packed into AtomicU32 for lock-free O(1) hold decisions inside `LowLevelKeyboardProc`.
pub const POLICY_ACTIVE: u32 = 1 << 0;
pub const POLICY_HOLD_SPACE: u32 = 1 << 1;
pub const POLICY_HOLD_ENTER: u32 = 1 << 2;
pub const POLICY_HOLD_BACKSPACE_UNDO: u32 = 1 << 3;
pub const POLICY_HOLD_PAUSE: u32 = 1 << 4;
pub const POLICY_HOLD_CTRL_SHIFT_SPACE: u32 = 1 << 5;
pub const POLICY_HOLD_CTRL_SHIFT_Z: u32 = 1 << 6;
pub const POLICY_UIPI_BLOCKED: u32 = 1 << 7;
pub const POLICY_HOLD_DOUBLE_SHIFT: u32 = 1 << 8;

#[derive(Debug)]
pub enum HookEvent {
    Key {
        vk: u16,
        scan: u16,
        extended: bool,
        is_down: bool,
        is_repeat: bool,
        mods: ModifierState,
        hold_id: Option<u64>,
        at: Instant,
    },
    ForeignInjectedReset,
    PointerClick,
}

/// Shared lock-free / synchronized bridge between hook thread and worker thread.
pub struct HookBridge {
    pub policy_bits: AtomicU32,
    pub hold_queue: HoldQueue<QueuedWinKey>,
    pub event_tx: Sender<HookEvent>,
}

impl HookBridge {
    pub fn new(event_tx: Sender<HookEvent>) -> Self {
        Self {
            policy_bits: AtomicU32::new(0),
            hold_queue: HoldQueue::new(),
            event_tx,
        }
    }

    pub fn set_policy_bits(&self, bits: u32) {
        self.policy_bits.store(bits, Ordering::Release);
    }

    #[inline]
    pub fn is_replaying(&self) -> bool {
        self.hold_queue.is_replaying()
    }

    pub fn try_begin_hold(&self, hold_id: u64) -> bool {
        self.hold_queue.try_begin_hold(hold_id)
    }

    pub fn try_claim_for_replay(&self, hold_id: u64) -> bool {
        self.hold_queue.try_claim_for_replay(hold_id)
    }

    pub fn is_replaying_hold(&self, hold_id: u64) -> bool {
        self.hold_queue.is_replaying_hold(hold_id)
    }

    pub fn try_enqueue(&self, expected_hold_id: u64, key: QueuedWinKey) -> EnqueueResult {
        self.hold_queue
            .try_enqueue(expected_hold_id, key, MAX_QUEUED_KEYS)
    }

    pub fn expire_hold(&self, expected_hold_id: u64, force: bool) -> bool {
        self.hold_queue.expire_hold(expected_hold_id, force)
    }

    /// Atomically drain queued keys for `<= hold_id`, OR close `hold_id` under the SAME mutex
    /// once no queued keys remain — eliminates any race between draining and closing the queue!
    pub fn drain_or_finish(&self, hold_id: u64) -> Option<Vec<QueuedWinKey>> {
        self.hold_queue.drain_or_finish(hold_id)
    }
}

struct HookThreadLocal {
    phys_pressed: HashSet<u32>,
    caps: CapsLockTracker,
    double_shift: DoubleShiftDetector,
    suppress_up_vk: Option<u32>,
    active_hold_id: Option<u64>,
    hold_started_at: Option<Instant>,
    next_hold_id: u64,
}

impl HookThreadLocal {
    fn new() -> Self {
        let capslock_on = unsafe { (GetKeyState(VK_CAPITAL.0 as i32) & 1) != 0 };
        Self {
            phys_pressed: HashSet::with_capacity(16),
            caps: CapsLockTracker::new(capslock_on),
            double_shift: DoubleShiftDetector::default(),
            suppress_up_vk: None,
            active_hold_id: None,
            hold_started_at: None,
            next_hold_id: 1,
        }
    }
}

static HOOK_BRIDGE: OnceLock<Arc<HookBridge>> = OnceLock::new();

thread_local! {
    static LOCAL: RefCell<HookThreadLocal> = RefCell::new(HookThreadLocal::new());
}

pub fn init_hook_bridge(bridge: Arc<HookBridge>) {
    let _ = HOOK_BRIDGE.set(bridge);
}

pub fn run_hook_message_loop() -> Result<(), String> {
    unsafe {
        let kb_hook = SetWindowsHookExW(
            WH_KEYBOARD_LL,
            Some(low_level_keyboard_proc),
            HINSTANCE::default(),
            0,
        )
        .map_err(|e| format!("SetWindowsHookExW(WH_KEYBOARD_LL) failed: {e}"))?;

        let mouse_hook = SetWindowsHookExW(
            WH_MOUSE_LL,
            Some(low_level_mouse_proc),
            HINSTANCE::default(),
            0,
        )
        .ok();

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = UnhookWindowsHookEx(kb_hook);
        if let Some(mh) = mouse_hook {
            let _ = UnhookWindowsHookEx(mh);
        }
    }
    Ok(())
}

pub fn post_quit_to_thread(thread_id: u32) {
    unsafe {
        let _ = PostThreadMessageW(thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
    }
}

unsafe extern "system" fn low_level_keyboard_proc(
    n_code: i32,
    w_param: WPARAM,
    l_param: LPARAM,
) -> LRESULT {
    if n_code < 0 {
        return CallNextHookEx(None, n_code, w_param, l_param);
    }

    let kb = &*(l_param.0 as *const KBDLLHOOKSTRUCT);
    let injected = (kb.flags.0 & LLKHF_INJECTED.0) != 0;
    let msg = w_param.0 as u32;
    let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
    let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;

    // 1. Recognize OUR OWN synthetic events strictly by BOTH LLKHF_INJECTED AND dwExtraInfo!
    //    Still synchronize `caps` when our own SendInput toggles `VK_CAPITAL` (Inverted-CapsLock
    //    fix / Undo) so local CapsLock state never becomes permanently inverted against Windows.
    if injected && kb.dwExtraInfo == RASKLAD_MAGIC_EXTRA_INFO {
        if kb.vkCode == VK_CAPITAL.0 as u32 && (is_down || is_up) {
            LOCAL.with(|cell| {
                cell.borrow_mut().caps.on_synthetic_capslock(is_down);
            });
        }
        return CallNextHookEx(None, n_code, w_param, l_param);
    }

    let Some(bridge) = HOOK_BRIDGE.get() else {
        return CallNextHookEx(None, n_code, w_param, l_param);
    };

    // 2. Foreign synthetic input: keep CapsLock synced, reset word buffer on worker, pass through.
    if injected {
        LOCAL.with(|cell| {
            let mut loc = cell.borrow_mut();
            loc.double_shift.reset();
            if kb.vkCode == VK_CAPITAL.0 as u32 && (is_down || is_up) {
                loc.caps.on_synthetic_capslock(is_down);
            }
        });
        let _ = bridge.event_tx.send(HookEvent::ForeignInjectedReset);
        return CallNextHookEx(None, n_code, w_param, l_param);
    }

    if !is_down && !is_up {
        return CallNextHookEx(None, n_code, w_param, l_param);
    }

    let now = Instant::now();
    let extended = (kb.flags.0 & LLKHF_EXTENDED.0) != 0;

    let suppress = LOCAL.with(|cell| {
        let mut loc = cell.borrow_mut();

        // Always keep `phys_pressed` & `caps` accurately synchronized on EVERY physical edge!
        let is_repeat = is_down && loc.phys_pressed.contains(&kb.vkCode);
        if is_down {
            loc.phys_pressed.insert(kb.vkCode);
            if kb.vkCode == VK_CAPITAL.0 as u32 {
                loc.caps.on_physical_capslock(true, is_repeat);
            }
        } else {
            loc.phys_pressed.remove(&kb.vkCode);
            if kb.vkCode == VK_CAPITAL.0 as u32 {
                loc.caps.on_physical_capslock(false, false);
            }
        }

        let mods = ModifierState {
            shift: loc.phys_pressed.contains(&(VK_LSHIFT.0 as u32))
                || loc.phys_pressed.contains(&(VK_RSHIFT.0 as u32)),
            ctrl: loc.phys_pressed.contains(&(VK_LCONTROL.0 as u32))
                || loc.phys_pressed.contains(&(VK_RCONTROL.0 as u32)),
            alt: loc.phys_pressed.contains(&(VK_LMENU.0 as u32))
                || loc.phys_pressed.contains(&(VK_RMENU.0 as u32)),
            meta: loc.phys_pressed.contains(&(VK_LWIN.0 as u32))
                || loc.phys_pressed.contains(&(VK_RWIN.0 as u32)),
            capslock: loc.caps.is_on(),
        };

        // If a replacement is currently in flight on worker thread, re-verify `expected_hid`
        // under the SAME synchronization as `drain_or_finish` before suppressing & queuing!
        if let Some(expected_hid) = loc.active_hold_id {
            if !bridge.is_replaying() {
                loc.active_hold_id = None;
                loc.hold_started_at = None;
            } else {
                let elapsed = loc
                    .hold_started_at
                    .map(|t| now.duration_since(t))
                    .unwrap_or_default();
                let hard_deadline_reached = elapsed >= HARD_REPLAY_DEADLINE;
                let expired = if hard_deadline_reached {
                    bridge.expire_hold(expected_hid, true)
                } else if elapsed >= REPLAY_DEADLINE {
                    bridge.expire_hold(expected_hid, false)
                } else {
                    false
                };
                if expired {
                    // Deadline expired -> stop suppressing new input.
                    loc.active_hold_id = None;
                    loc.hold_started_at = None;
                } else if !hard_deadline_reached {
                    // Consume the matching key-up of the suppressed trigger without re-queuing it!
                    if is_up && loc.suppress_up_vk == Some(kb.vkCode) {
                        loc.suppress_up_vk = None;
                        return true;
                    }
                    loc.double_shift.reset();
                    match bridge.try_enqueue(
                        expected_hid,
                        QueuedWinKey {
                            vk: kb.vkCode as u16,
                            scan: kb.scanCode as u16,
                            extended,
                            is_up,
                            mods,
                        },
                    ) {
                        EnqueueResult::Queued => return true,
                        EnqueueResult::HoldClosed => {
                            // Worker already drained & closed this hold -> pass key through normally!
                            loc.active_hold_id = None;
                            loc.hold_started_at = None;
                        }
                        EnqueueResult::QueueFull | EnqueueResult::Contended => {
                            if bridge.expire_hold(expected_hid, true) {
                                loc.active_hold_id = None;
                                loc.hold_started_at = None;
                            }
                        }
                    }
                }
            }
        }

        // Consume paired key-up of a trigger we suppressed on key-down.
        if is_up && loc.suppress_up_vk == Some(kb.vkCode) {
            loc.suppress_up_vk = None;
            return true;
        }

        let bits = bridge.policy_bits.load(Ordering::Acquire);
        if (bits & POLICY_UIPI_BLOCKED) != 0 {
            loc.double_shift.reset();
            return false;
        }

        let double_shift_fired = if is_down {
            let other_shift = if kb.vkCode == VK_LSHIFT.0 as u32 {
                loc.phys_pressed.contains(&(VK_RSHIFT.0 as u32))
            } else if kb.vkCode == VK_RSHIFT.0 as u32 {
                loc.phys_pressed.contains(&(VK_LSHIFT.0 as u32))
            } else {
                false
            };
            loc.double_shift
                .on_key_down(kb.vkCode, is_repeat, mods, other_shift);
            false
        } else {
            loc.double_shift.on_key_up(kb.vkCode, now)
        };

        let vk = kb.vkCode as u16;
        if double_shift_fired
            && (bits & POLICY_ACTIVE) != 0
            && (bits & POLICY_HOLD_DOUBLE_SHIFT) != 0
        {
            let hold_id = loc.next_hold_id;
            if bridge.try_begin_hold(hold_id) {
                loc.next_hold_id = loc.next_hold_id.wrapping_add(1).max(1);
                loc.active_hold_id = Some(hold_id);
                loc.hold_started_at = Some(now);
                // Pass Shift release through cleanly so Shift never sticks in Windows!
                let _ = bridge.event_tx.send(HookEvent::Key {
                    vk,
                    scan: kb.scanCode as u16,
                    extended,
                    is_down,
                    is_repeat,
                    mods,
                    hold_id: Some(hold_id),
                    at: now,
                });
                return false;
            }
        }

        // O(1) decision whether this key-down might trigger replacement and should be held briefly.
        let should_hold = is_down
            && !is_repeat
            && (bits & POLICY_ACTIVE) != 0
            && (((vk == VK_SPACE.0 && (bits & POLICY_HOLD_SPACE) != 0)
                && !mods.ctrl
                && !mods.alt
                && !mods.meta)
                || ((vk == VK_RETURN.0 && (bits & POLICY_HOLD_ENTER) != 0)
                    && !mods.shift
                    && !mods.ctrl
                    && !mods.alt
                    && !mods.meta)
                || ((vk == VK_BACK.0 && (bits & POLICY_HOLD_BACKSPACE_UNDO) != 0)
                    && !mods.shift
                    && !mods.ctrl
                    && !mods.alt
                    && !mods.meta)
                || ((vk == VK_PAUSE.0 && (bits & POLICY_HOLD_PAUSE) != 0)
                    && !mods.ctrl
                    && !mods.alt
                    && !mods.meta)
                || ((vk == VK_SPACE.0 && (bits & POLICY_HOLD_CTRL_SHIFT_SPACE) != 0)
                    && mods.ctrl
                    && mods.shift
                    && !mods.alt
                    && !mods.meta)
                || ((vk == VK_Z.0 && (bits & POLICY_HOLD_CTRL_SHIFT_Z) != 0)
                    && mods.ctrl
                    && mods.shift
                    && !mods.alt
                    && !mods.meta));

        if should_hold {
            let hold_id = loc.next_hold_id;
            if bridge.try_begin_hold(hold_id) {
                loc.next_hold_id = loc.next_hold_id.wrapping_add(1).max(1);
                loc.active_hold_id = Some(hold_id);
                loc.hold_started_at = Some(now);
                loc.suppress_up_vk = Some(kb.vkCode);
                let _ = bridge.event_tx.send(HookEvent::Key {
                    vk,
                    scan: kb.scanCode as u16,
                    extended,
                    is_down,
                    is_repeat,
                    mods,
                    hold_id: Some(hold_id),
                    at: now,
                });
                return true;
            }
        }

        let _ = bridge.event_tx.send(HookEvent::Key {
            vk,
            scan: kb.scanCode as u16,
            extended,
            is_down,
            is_repeat,
            mods,
            hold_id: None,
            at: now,
        });
        false
    });

    if suppress {
        LRESULT(1)
    } else {
        CallNextHookEx(None, n_code, w_param, l_param)
    }
}

unsafe extern "system" fn low_level_mouse_proc(
    n_code: i32,
    w_param: WPARAM,
    l_param: LPARAM,
) -> LRESULT {
    if n_code >= 0 {
        let msg = w_param.0 as u32;
        if msg == WM_LBUTTONDOWN || msg == WM_RBUTTONDOWN || msg == WM_MBUTTONDOWN {
            LOCAL.with(|cell| cell.borrow_mut().double_shift.reset());
            if let Some(bridge) = HOOK_BRIDGE.get() {
                let _ = bridge.event_tx.send(HookEvent::PointerClick);
            }
        }
    }
    CallNextHookEx(None, n_code, w_param, l_param)
}
