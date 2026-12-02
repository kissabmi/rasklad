//! Strictly non-blocking `WH_KEYBOARD_LL` + `WH_MOUSE_LL` hook layer.
//! - Zero classification, zero I/O, zero `Engine` mutex contention inside `LowLevelKeyboardProc`!
//! - Key state (`phys_pressed`, `capslock`) lives thread-locally on the hook thread (`RefCell`).
//! - O(1) atomic `HoldPolicyBits` decides instantly whether a trigger key should be held & queued
//!   while the worker thread classifies, verifies UIA/focus, switches HKL, and executes `SendInput`.

use crate::hold_queue::{EnqueueResult, HoldQueue};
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
    capslock_on: bool,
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
            capslock_on,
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

    // 1. Recognize OUR OWN synthetic events strictly by BOTH LLKHF_INJECTED AND dwExtraInfo!
    if injected && kb.dwExtraInfo == RASKLAD_MAGIC_EXTRA_INFO {
        return CallNextHookEx(None, n_code, w_param, l_param);
    }

    let Some(bridge) = HOOK_BRIDGE.get() else {
        return CallNextHookEx(None, n_code, w_param, l_param);
    };

    // 2. Foreign synthetic input: reset word buffer on worker and pass straight through.
    if injected {
        let _ = bridge.event_tx.send(HookEvent::ForeignInjectedReset);
        return CallNextHookEx(None, n_code, w_param, l_param);
    }

    let msg = w_param.0 as u32;
    let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
    let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
    if !is_down && !is_up {
        return CallNextHookEx(None, n_code, w_param, l_param);
    }

    let now = Instant::now();
    let extended = (kb.flags.0 & LLKHF_EXTENDED.0) != 0;

    let suppress = LOCAL.with(|cell| {
        let mut loc = cell.borrow_mut();

        // Always keep `phys_pressed` & `capslock_on` accurately synchronized on EVERY physical edge!
        let is_repeat = is_down && loc.phys_pressed.contains(&kb.vkCode);
        if is_down {
            loc.phys_pressed.insert(kb.vkCode);
            if kb.vkCode == VK_CAPITAL.0 as u32 && !is_repeat {
                loc.capslock_on = !loc.capslock_on;
            }
        } else {
            loc.phys_pressed.remove(&kb.vkCode);
        }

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
                    match bridge.try_enqueue(
                        expected_hid,
                        QueuedWinKey {
                            vk: kb.vkCode as u16,
                            scan: kb.scanCode as u16,
                            extended,
                            is_up,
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
            return false;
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
            capslock: loc.capslock_on,
        };

        // O(1) decision whether this key-down might trigger replacement and should be held briefly.
        let vk = kb.vkCode as u16;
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
            if let Some(bridge) = HOOK_BRIDGE.get() {
                let _ = bridge.event_tx.send(HookEvent::PointerClick);
            }
        }
    }
    CallNextHookEx(None, n_code, w_param, l_param)
}
