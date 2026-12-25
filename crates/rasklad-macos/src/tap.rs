//! Strictly 0-ms lock-free `CGEventTap` input layer on a dedicated `CFRunLoop` thread.
//! - ZERO mutexes, ZERO allocations, ZERO logging, ZERO AX/TIS calls inside the callback!
//! - Pre-allocated bounded SPSC ring buffers (`rtrb`):
//!   - `event_tx` (256 slots): tap -> worker physical events
//!   - `queue_tx` (64 slots): tap -> worker physical keys queued during an active hold (tagged with `hold_id`)
//! - Reserves SPSC slots BEFORE suppressing any trigger key; disables hold if watchdog timer creation fails.
//! - Synchronously increments `focus_epoch` on mouse click, foreign synthetic input, tap disable, or overflow.
//! - Retries `CGEventTapCreate` every 2 s if initial TCC permissions are missing, and re-enables tap on resume.

use crate::ffi::{
    kCFRunLoopCommonModes, CFAbsoluteTimeGetCurrent, CFMachPortCreateRunLoopSource,
    CFMachPortInvalidate, CFMachPortRef, CFRunLoopAddSource, CFRunLoopAddTimer,
    CFRunLoopGetCurrent, CFRunLoopRef, CFRunLoopRun, CFRunLoopStop, CFRunLoopTimerCallBack,
    CFRunLoopTimerContext, CFRunLoopTimerCreate, CFRunLoopTimerInvalidate, CFRunLoopTimerRef,
    CFRunLoopWakeUp, CFTypeRef, CGEventFlags, CGEventGetFlags, CGEventGetIntegerValueField,
    CGEventRef, CGEventTapCreate, CGEventTapEnable, CGEventTapIsEnabled, CGEventTapProxy,
    CGEventType, CfOwned, K_CG_EVENT_FLAGS_CHANGED, K_CG_EVENT_FLAG_MASK_ALPHA_SHIFT,
    K_CG_EVENT_FLAG_MASK_ALTERNATE, K_CG_EVENT_FLAG_MASK_COMMAND, K_CG_EVENT_FLAG_MASK_CONTROL,
    K_CG_EVENT_FLAG_MASK_SECONDARY_FN, K_CG_EVENT_FLAG_MASK_SHIFT, K_CG_EVENT_KEY_DOWN,
    K_CG_EVENT_KEY_UP, K_CG_EVENT_LEFT_MOUSE_DOWN, K_CG_EVENT_OTHER_MOUSE_DOWN,
    K_CG_EVENT_RIGHT_MOUSE_DOWN, K_CG_EVENT_SOURCE_UNIX_PROCESS_ID, K_CG_EVENT_SOURCE_USER_DATA,
    K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT, K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT,
    K_CG_EVENT_TAP_OPTION_DEFAULT, K_CG_HEAD_INSERT_EVENT_TAP, K_CG_KEYBOARD_EVENT_AUTOREPEAT,
    K_CG_KEYBOARD_EVENT_KEYCODE, K_CG_SESSION_EVENT_TAP, NX_DEVICE_LALT_MASK, NX_DEVICE_LCMD_MASK,
    NX_DEVICE_LCTL_MASK, NX_DEVICE_LSHIFT_MASK, NX_DEVICE_RALT_MASK, NX_DEVICE_RCMD_MASK,
    NX_DEVICE_RCTL_MASK, NX_DEVICE_RSHIFT_MASK,
};
use crate::inject::{QueuedMacKey, RASKLAD_MAGIC_USER_DATA};
use crate::logic::MacDoubleShiftDetector;
use rasklad_core::ModifierState;
use rtrb::{Consumer, Producer, RingBuffer};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const HOLD_DEADLINE: Duration = Duration::from_millis(220);

const KVK_RETURN: u16 = 0x24;
const KVK_SPACE: u16 = 0x31;
const KVK_BACKSPACE: u16 = 0x33;
const KVK_Z: u16 = 0x06;
const KVK_LSHIFT: u16 = 0x38;
const KVK_RSHIFT: u16 = 0x3C;
const KVK_LCTRL: u16 = 0x3B;
const KVK_RCTRL: u16 = 0x3E;
const KVK_LOPT: u16 = 0x3A;
const KVK_ROPT: u16 = 0x3D;
const KVK_LCMD: u16 = 0x37;
const KVK_RCMD: u16 = 0x36;

// Atomic O(1) policy bits mirrored from worker -> tap thread.
pub const POLICY_ACTIVE: u32 = 1 << 0;
pub const POLICY_HOLD_SPACE: u32 = 1 << 1;
pub const POLICY_HOLD_ENTER: u32 = 1 << 2;
pub const POLICY_HOLD_BACKSPACE_UNDO: u32 = 1 << 3;
pub const POLICY_HOLD_CTRL_SHIFT_SPACE: u32 = 1 << 4;
pub const POLICY_HOLD_CTRL_SHIFT_Z: u32 = 1 << 5;
pub const POLICY_HOLD_DOUBLE_SHIFT: u32 = 1 << 6;

#[derive(Debug, Clone, Copy)]
pub enum TapEvent {
    Key {
        keycode: u16,
        is_down: bool,
        is_repeat: bool,
        mods: ModifierState,
        raw_flags: CGEventFlags,
        secondary_fn: bool,
        hold_id: Option<u64>,
        focus_epoch: u64,
        at: Instant,
    },
    PointerClick,
    ForeignSyntheticReset,
    TapDisabled {
        by_timeout: bool,
        reenabled: bool,
    },
    HoldTimedOut {
        hold_id: u64,
    },
}

/// Convert raw `CGEventFlags` into `ModifierState`.
#[inline]
pub const fn mods_from_cg_flags(flags: CGEventFlags) -> ModifierState {
    ModifierState {
        shift: (flags & K_CG_EVENT_FLAG_MASK_SHIFT) != 0,
        ctrl: (flags & K_CG_EVENT_FLAG_MASK_CONTROL) != 0,
        alt: (flags & K_CG_EVENT_FLAG_MASK_ALTERNATE) != 0,
        meta: (flags & K_CG_EVENT_FLAG_MASK_COMMAND) != 0,
        capslock: (flags & K_CG_EVENT_FLAG_MASK_ALPHA_SHIFT) != 0,
    }
}

/// Lock-free shared atomics between tap thread and worker thread.
pub struct TapShared {
    pub policy_bits: AtomicU32,
    pub focus_epoch: AtomicU64,
    pub active_hold_id: AtomicU64,
    /// Set by worker immediately before final queue drain so tap stops suppressing new keys
    /// for `hold_id` without racing against a newer hold!
    pub closing_hold_id: AtomicU64,
    /// True while `tap_callback` is actively executing on the tap thread; lets worker wait
    /// (<= 2 ms spin) after setting `closing_hold_id` so no in-flight callback can push a late
    /// `QueuedMacKey` after the final queue drain!
    pub tap_in_cb: AtomicBool,
    pub replaying_active: AtomicBool,
    pub live_flags: AtomicU64,
    pub user_paused: AtomicBool,
    pub tap_enabled: AtomicBool,
    pub shutdown: AtomicBool,
    pub tap_runloop_ptr: AtomicUsize,
}

impl Default for TapShared {
    fn default() -> Self {
        Self::new()
    }
}

impl TapShared {
    pub fn new() -> Self {
        Self {
            policy_bits: AtomicU32::new(0),
            focus_epoch: AtomicU64::new(1),
            active_hold_id: AtomicU64::new(0),
            closing_hold_id: AtomicU64::new(0),
            tap_in_cb: AtomicBool::new(false),
            replaying_active: AtomicBool::new(false),
            live_flags: AtomicU64::new(0),
            user_paused: AtomicBool::new(false),
            tap_enabled: AtomicBool::new(false),
            shutdown: AtomicBool::new(false),
            tap_runloop_ptr: AtomicUsize::new(0),
        }
    }

    pub fn set_policy_bits(&self, bits: u32) {
        self.policy_bits.store(bits, Ordering::Release);
    }

    /// Signal tap to stop queuing additional keys for `hold_id` and wait (<= 5 ms, yielding after
    /// brief spin) for any in-flight 0-ms lock-free `tap_callback` to finish pushing before the
    /// worker's final drain.
    pub fn begin_closing_hold(&self, hold_id: u64) {
        if self.active_hold_id.load(Ordering::SeqCst) == hold_id {
            self.closing_hold_id.store(hold_id, Ordering::SeqCst);
            let deadline = Instant::now() + Duration::from_millis(5);
            let mut spins = 0u32;
            while self.tap_in_cb.load(Ordering::SeqCst) && Instant::now() < deadline {
                if spins < 64 {
                    std::hint::spin_loop();
                    spins += 1;
                } else {
                    std::thread::yield_now();
                }
            }
        }
    }

    /// Complete replay ONLY if `active_hold_id` still equals `hold_id` (prevents an old expired
    /// hold A from accidentally cancelling a newer hold B!).
    pub fn finish_replay(&self, hold_id: u64) {
        if self
            .active_hold_id
            .compare_exchange(hold_id, 0, Ordering::SeqCst, Ordering::Acquire)
            .is_ok()
        {
            self.replaying_active.store(false, Ordering::SeqCst);
        }
        let _ =
            self.closing_hold_id
                .compare_exchange(hold_id, 0, Ordering::SeqCst, Ordering::Acquire);
    }

    pub fn stop_tap_loop(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let ptr = self.tap_runloop_ptr.load(Ordering::SeqCst) as CFRunLoopRef;
        if !ptr.is_null() {
            unsafe {
                CFRunLoopStop(ptr);
                CFRunLoopWakeUp(ptr);
            }
        }
    }
}

struct TapCbGuard(*const AtomicBool);

impl Drop for TapCbGuard {
    fn drop(&mut self) {
        unsafe {
            (*self.0).store(false, Ordering::Release);
        }
    }
}

pub struct TapConsumers {
    pub event_rx: Consumer<TapEvent>,
    pub queue_rx: Consumer<QueuedMacKey>,
}

pub struct TapProducers {
    pub event_tx: Producer<TapEvent>,
    pub queue_tx: Producer<QueuedMacKey>,
}

pub fn create_tap_channels() -> (TapProducers, TapConsumers) {
    let (event_tx, event_rx) = RingBuffer::<TapEvent>::new(256);
    let (queue_tx, queue_rx) = RingBuffer::<QueuedMacKey>::new(64);
    (
        TapProducers { event_tx, queue_tx },
        TapConsumers { event_rx, queue_rx },
    )
}

struct TapContext {
    shared: Arc<TapShared>,
    port: CFMachPortRef,
    event_tx: Producer<TapEvent>,
    queue_tx: Producer<QueuedMacKey>,
    watchdog_ok: bool,
    suppress_up_kc: Option<u16>,
    double_shift: MacDoubleShiftDetector,
    hold_started_at: Option<Instant>,
    hold_started_id: u64,
    next_hold_id: u64,
    last_flags: CGEventFlags,
    last_reenable_attempt: Instant,
    self_pid: i64,
}

/// Run the `CGEventTap` + 30 ms watchdog `CFRunLoop` on the dedicated tap thread.
/// If initial `CGEventTapCreate` fails (e.g. TCC permissions not yet granted), keeps retrying
/// every 2 s until granted or shutdown is requested!
pub fn run_tap_thread(shared: Arc<TapShared>, producers: TapProducers) {
    let mask: u64 = (1u64 << K_CG_EVENT_KEY_DOWN)
        | (1u64 << K_CG_EVENT_KEY_UP)
        | (1u64 << K_CG_EVENT_FLAGS_CHANGED)
        | (1u64 << K_CG_EVENT_LEFT_MOUSE_DOWN)
        | (1u64 << K_CG_EVENT_RIGHT_MOUSE_DOWN)
        | (1u64 << K_CG_EVENT_OTHER_MOUSE_DOWN);

    let mut ctx = Box::new(TapContext {
        shared: Arc::clone(&shared),
        port: std::ptr::null_mut(),
        event_tx: producers.event_tx,
        queue_tx: producers.queue_tx,
        watchdog_ok: false,
        suppress_up_kc: None,
        double_shift: MacDoubleShiftDetector::default(),
        hold_started_at: None,
        hold_started_id: 0,
        next_hold_id: 1,
        last_flags: 0,
        last_reenable_attempt: Instant::now() - Duration::from_secs(10),
        self_pid: std::process::id() as i64,
    });
    let ctx_ptr: *mut TapContext = &mut *ctx;

    while !shared.shutdown.load(Ordering::Acquire) {
        unsafe {
            let port = CGEventTapCreate(
                K_CG_SESSION_EVENT_TAP,
                K_CG_HEAD_INSERT_EVENT_TAP,
                K_CG_EVENT_TAP_OPTION_DEFAULT,
                mask,
                tap_callback,
                ctx_ptr.cast::<c_void>(),
            );
            if port.is_null() {
                shared.tap_enabled.store(false, Ordering::Release);
                for _ in 0..20 {
                    if shared.shutdown.load(Ordering::Acquire) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                continue;
            }

            let port_owned = CfOwned::from_owned(port as CFTypeRef).unwrap();
            ctx.port = port;

            let Some(source) =
                CfOwned::from_owned(
                    CFMachPortCreateRunLoopSource(std::ptr::null(), port, 0) as CFTypeRef
                )
            else {
                CFMachPortInvalidate(port);
                ctx.port = std::ptr::null_mut();
                shared.tap_enabled.store(false, Ordering::Release);
                std::thread::sleep(Duration::from_secs(2));
                continue;
            };

            let mut timer_ctx = CFRunLoopTimerContext {
                version: 0,
                info: ctx_ptr.cast::<c_void>(),
                retain: None,
                release: None,
                copy_description: None,
            };
            let Some(timer) = CfOwned::from_owned(CFRunLoopTimerCreate(
                std::ptr::null(),
                CFAbsoluteTimeGetCurrent() + 0.03,
                0.03,
                0,
                0,
                watchdog_timer_callback as CFRunLoopTimerCallBack,
                &mut timer_ctx,
            ) as CFTypeRef) else {
                // Never enter `CFRunLoopRun()` without the 30 ms watchdog/shutdown timer!
                CFMachPortInvalidate(port_owned.as_mut_ptr());
                ctx.port = std::ptr::null_mut();
                ctx.watchdog_ok = false;
                shared.tap_enabled.store(false, Ordering::Release);
                for _ in 0..20 {
                    if shared.shutdown.load(Ordering::Acquire) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                continue;
            };
            ctx.watchdog_ok = true;

            let rl = CFRunLoopGetCurrent();
            shared.tap_runloop_ptr.store(rl as usize, Ordering::SeqCst);

            CFRunLoopAddSource(rl, source.as_mut_ptr(), kCFRunLoopCommonModes);
            CFRunLoopAddTimer(rl, timer.as_mut_ptr(), kCFRunLoopCommonModes);
            CGEventTapEnable(port, 1);
            shared
                .tap_enabled
                .store(CGEventTapIsEnabled(port) != 0, Ordering::Release);

            // Re-check shutdown AFTER publishing `tap_runloop_ptr` (`SeqCst` Dekker pair with
            // `stop_tap_loop`), backed by the 30 ms watchdog shutdown check so teardown never hangs!
            if !shared.shutdown.load(Ordering::SeqCst) {
                CFRunLoopRun();
            }

            shared.tap_runloop_ptr.store(0, Ordering::SeqCst);
            shared.tap_enabled.store(false, Ordering::Release);
            ctx.port = std::ptr::null_mut();
            CFRunLoopTimerInvalidate(timer.as_mut_ptr());
            CFMachPortInvalidate(port_owned.as_mut_ptr());
        }
        break;
    }
}

unsafe extern "C" fn watchdog_timer_callback(_timer: CFRunLoopTimerRef, info: *mut c_void) {
    if info.is_null() {
        return;
    }
    let ctx = &mut *(info as *mut TapContext);

    // 0. Guarantee runloop exits promptly even if `stop_tap_loop` raced right before `CFRunLoopRun`.
    if ctx.shared.shutdown.load(Ordering::Acquire) {
        CFRunLoopStop(CFRunLoopGetCurrent());
        return;
    }

    // 1. Re-enable tap if it was disabled while paused and the user has now resumed.
    if !ctx.shared.user_paused.load(Ordering::Acquire)
        && !ctx.shared.tap_enabled.load(Ordering::Acquire)
        && !ctx.port.is_null()
        && ctx.last_reenable_attempt.elapsed() >= Duration::from_secs(1)
    {
        ctx.last_reenable_attempt = Instant::now();
        CGEventTapEnable(ctx.port, 1);
        let ok = CGEventTapIsEnabled(ctx.port) != 0;
        ctx.shared.tap_enabled.store(ok, Ordering::Release);
    }

    // 2. Enforce independent hold deadline even when no subsequent key arrives.
    if !ctx.shared.replaying_active.load(Ordering::Acquire) {
        ctx.hold_started_at = None;
        ctx.hold_started_id = 0;
        return;
    }
    if let Some(started) = ctx.hold_started_at {
        if started.elapsed() >= HOLD_DEADLINE {
            let expected = ctx.hold_started_id;
            ctx.hold_started_at = None;
            ctx.hold_started_id = 0;
            ctx.suppress_up_kc = None;
            if expected != 0
                && ctx
                    .shared
                    .active_hold_id
                    .compare_exchange(expected, 0, Ordering::SeqCst, Ordering::Acquire)
                    .is_ok()
            {
                let _ = ctx.shared.closing_hold_id.compare_exchange(
                    expected,
                    0,
                    Ordering::SeqCst,
                    Ordering::Acquire,
                );
                ctx.shared.replaying_active.store(false, Ordering::SeqCst);
                ctx.shared.focus_epoch.fetch_add(1, Ordering::AcqRel);
                let _ = ctx
                    .event_tx
                    .push(TapEvent::HoldTimedOut { hold_id: expected });
            }
        }
    }
}

unsafe extern "C" fn tap_callback(
    _proxy: CGEventTapProxy,
    event_type: CGEventType,
    event: CGEventRef,
    user_info: *mut c_void,
) -> CGEventRef {
    if user_info.is_null() {
        return event;
    }
    let ctx = &mut *(user_info as *mut TapContext);
    let cb_flag_ptr: *const AtomicBool = &ctx.shared.tap_in_cb;
    (*cb_flag_ptr).store(true, Ordering::SeqCst);
    let _cb_guard = TapCbGuard(cb_flag_ptr);

    // 1. Handle tap-disabled notifications BEFORE inspecting event fields!
    if event_type == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT
        || event_type == K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT
    {
        let by_timeout = event_type == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT;
        ctx.shared.active_hold_id.store(0, Ordering::Release);
        ctx.shared.closing_hold_id.store(0, Ordering::Release);
        ctx.shared.replaying_active.store(false, Ordering::Release);
        ctx.shared.focus_epoch.fetch_add(1, Ordering::AcqRel);
        ctx.hold_started_at = None;
        ctx.hold_started_id = 0;
        ctx.suppress_up_kc = None;
        ctx.double_shift.reset();
        ctx.last_flags = 0;

        let reenabled = if !ctx.shared.user_paused.load(Ordering::Acquire) && !ctx.port.is_null() {
            CGEventTapEnable(ctx.port, 1);
            CGEventTapIsEnabled(ctx.port) != 0
        } else {
            false
        };
        ctx.shared.tap_enabled.store(reenabled, Ordering::Release);
        let _ = ctx.event_tx.push(TapEvent::TapDisabled {
            by_timeout,
            reenabled,
        });
        return event;
    }

    if event.is_null() {
        return event;
    }

    // 2. Always pass our own synthetic events immediately (zero recursion).
    let user_data = CGEventGetIntegerValueField(event, K_CG_EVENT_SOURCE_USER_DATA);
    if user_data == RASKLAD_MAGIC_USER_DATA {
        return event;
    }

    // 3. Mouse clicks synchronously bump `focus_epoch` so any in-flight replacement aborts immediately!
    if event_type == K_CG_EVENT_LEFT_MOUSE_DOWN
        || event_type == K_CG_EVENT_RIGHT_MOUSE_DOWN
        || event_type == K_CG_EVENT_OTHER_MOUSE_DOWN
    {
        ctx.double_shift.reset();
        ctx.shared.focus_epoch.fetch_add(1, Ordering::AcqRel);
        let _ = ctx.event_tx.push(TapEvent::PointerClick);
        return event;
    }

    // 4. Obvious foreign synthetic events posted by another PID -> bump epoch & pass through.
    let source_pid = CGEventGetIntegerValueField(event, K_CG_EVENT_SOURCE_UNIX_PROCESS_ID);
    if source_pid > 0 && source_pid != ctx.self_pid {
        ctx.shared.focus_epoch.fetch_add(1, Ordering::AcqRel);
        let _ = ctx.event_tx.push(TapEvent::ForeignSyntheticReset);
        return event;
    }

    let flags = CGEventGetFlags(event);
    ctx.shared.live_flags.store(flags, Ordering::Release);
    let keycode = CGEventGetIntegerValueField(event, K_CG_KEYBOARD_EVENT_KEYCODE) as u16;
    let now = Instant::now();

    let (is_down, is_up, is_repeat) = match event_type {
        K_CG_EVENT_KEY_DOWN => {
            let rep = CGEventGetIntegerValueField(event, K_CG_KEYBOARD_EVENT_AUTOREPEAT) != 0;
            (true, false, rep)
        }
        K_CG_EVENT_KEY_UP => (false, true, false),
        K_CG_EVENT_FLAGS_CHANGED => {
            let down = modifier_edge_is_down(keycode, ctx.last_flags, flags);
            ctx.last_flags = flags;
            (down, !down, false)
        }
        _ => return event,
    };

    if event_type != K_CG_EVENT_FLAGS_CHANGED {
        ctx.last_flags = flags;
    }

    // 5. While a hold/replacement is in flight (and not closing), queue subsequent physical keys!
    if ctx.shared.replaying_active.load(Ordering::SeqCst) {
        let cur_hid = ctx.shared.active_hold_id.load(Ordering::SeqCst);
        let closing_hid = ctx.shared.closing_hold_id.load(Ordering::SeqCst);
        let timed_out = ctx
            .hold_started_at
            .is_some_and(|t| now.duration_since(t) >= HOLD_DEADLINE);

        if cur_hid != 0 && cur_hid != closing_hid && !timed_out {
            if is_up && ctx.suppress_up_kc == Some(keycode) {
                ctx.suppress_up_kc = None;
                return std::ptr::null_mut();
            }
            if event_type == K_CG_EVENT_KEY_DOWN || event_type == K_CG_EVENT_KEY_UP {
                if ctx
                    .queue_tx
                    .push(QueuedMacKey {
                        hold_id: cur_hid,
                        focus_epoch: ctx.shared.focus_epoch.load(Ordering::Acquire),
                        keycode,
                        is_up,
                        flags,
                    })
                    .is_ok()
                {
                    return std::ptr::null_mut();
                }
                // Queue full -> invalidate hold & pass key through cleanly!
                let hid = ctx.shared.active_hold_id.swap(0, Ordering::SeqCst);
                ctx.shared.closing_hold_id.store(0, Ordering::SeqCst);
                ctx.shared.replaying_active.store(false, Ordering::SeqCst);
                ctx.shared.focus_epoch.fetch_add(1, Ordering::AcqRel);
                ctx.hold_started_at = None;
                ctx.hold_started_id = 0;
                if hid != 0 {
                    let _ = ctx.event_tx.push(TapEvent::HoldTimedOut { hold_id: hid });
                }
            }
        } else if timed_out {
            let hid = ctx.shared.active_hold_id.swap(0, Ordering::SeqCst);
            ctx.shared.closing_hold_id.store(0, Ordering::SeqCst);
            ctx.shared.replaying_active.store(false, Ordering::SeqCst);
            ctx.shared.focus_epoch.fetch_add(1, Ordering::AcqRel);
            ctx.hold_started_at = None;
            ctx.hold_started_id = 0;
            if hid != 0 {
                let _ = ctx.event_tx.push(TapEvent::HoldTimedOut { hold_id: hid });
            }
        }
    }

    // Consume paired key-up of a trigger key we suppressed on key-down.
    if is_up && ctx.suppress_up_kc == Some(keycode) {
        ctx.suppress_up_kc = None;
        return std::ptr::null_mut();
    }

    let mods = mods_from_cg_flags(flags);
    let secondary_fn = (flags & K_CG_EVENT_FLAG_MASK_SECONDARY_FN) != 0;
    let bits = ctx.shared.policy_bits.load(Ordering::Acquire);
    let epoch = ctx.shared.focus_epoch.load(Ordering::Acquire);

    // Track pure Shift taps for `manual_hotkey = "double_shift"` without ever delaying Shift!
    let double_shift_fired = if event_type == K_CG_EVENT_FLAGS_CHANGED
        && (keycode == KVK_LSHIFT || keycode == KVK_RSHIFT)
    {
        if is_down {
            let other_mask = if keycode == KVK_LSHIFT {
                NX_DEVICE_RSHIFT_MASK
            } else {
                NX_DEVICE_LSHIFT_MASK
            };
            ctx.double_shift
                .on_key_down(keycode, mods, (flags & other_mask) != 0);
            false
        } else {
            ctx.double_shift.on_key_up(keycode, now)
        }
    } else if is_down {
        ctx.double_shift.reset();
        false
    } else {
        false
    };

    if double_shift_fired
        && ctx.watchdog_ok
        && !secondary_fn
        && (bits & POLICY_ACTIVE) != 0
        && (bits & POLICY_HOLD_DOUBLE_SHIFT) != 0
        && !ctx.shared.replaying_active.load(Ordering::SeqCst)
        && ctx.shared.closing_hold_id.load(Ordering::SeqCst) == 0
        && ctx.event_tx.slots() >= 2
    {
        let hold_id = ctx.next_hold_id;
        ctx.next_hold_id = ctx.next_hold_id.wrapping_add(1).max(1);
        ctx.hold_started_at = Some(now);
        ctx.hold_started_id = hold_id;
        ctx.suppress_up_kc = None;
        ctx.shared.closing_hold_id.store(0, Ordering::Release);
        ctx.shared.active_hold_id.store(hold_id, Ordering::Release);
        ctx.shared.replaying_active.store(true, Ordering::Release);
        if ctx
            .event_tx
            .push(TapEvent::Key {
                keycode,
                is_down: false,
                is_repeat: false,
                mods,
                raw_flags: flags,
                secondary_fn,
                hold_id: Some(hold_id),
                focus_epoch: epoch,
                at: now,
            })
            .is_ok()
        {
            // Pass Shift release event through cleanly so Shift never sticks in macOS!
            return event;
        }
        ctx.shared.active_hold_id.store(0, Ordering::Release);
        ctx.shared.replaying_active.store(false, Ordering::Release);
        ctx.hold_started_at = None;
        ctx.hold_started_id = 0;
    }

    // 6. O(1) trigger hold decision (requires live watchdog, no closing hold, and >= 2 free SPSC slots!).
    let should_hold = ctx.watchdog_ok
        && event_type == K_CG_EVENT_KEY_DOWN
        && !is_repeat
        && !secondary_fn
        && (bits & POLICY_ACTIVE) != 0
        && !ctx.shared.replaying_active.load(Ordering::SeqCst)
        && ctx.shared.closing_hold_id.load(Ordering::SeqCst) == 0
        && ctx.event_tx.slots() >= 2
        && (((keycode == KVK_SPACE && (bits & POLICY_HOLD_SPACE) != 0)
            && !mods.ctrl
            && !mods.alt
            && !mods.meta)
            || ((keycode == KVK_RETURN && (bits & POLICY_HOLD_ENTER) != 0)
                && !mods.shift
                && !mods.ctrl
                && !mods.alt
                && !mods.meta)
            || ((keycode == KVK_BACKSPACE && (bits & POLICY_HOLD_BACKSPACE_UNDO) != 0)
                && !mods.shift
                && !mods.ctrl
                && !mods.alt
                && !mods.meta)
            || ((keycode == KVK_SPACE && (bits & POLICY_HOLD_CTRL_SHIFT_SPACE) != 0)
                && mods.ctrl
                && mods.shift
                && !mods.alt
                && !mods.meta)
            || ((keycode == KVK_Z && (bits & POLICY_HOLD_CTRL_SHIFT_Z) != 0)
                && mods.ctrl
                && mods.shift
                && !mods.alt
                && !mods.meta));

    if should_hold {
        let hold_id = ctx.next_hold_id;
        ctx.next_hold_id = ctx.next_hold_id.wrapping_add(1).max(1);
        ctx.hold_started_at = Some(now);
        ctx.hold_started_id = hold_id;
        ctx.suppress_up_kc = Some(keycode);
        ctx.shared.closing_hold_id.store(0, Ordering::Release);
        ctx.shared.active_hold_id.store(hold_id, Ordering::Release);
        ctx.shared.replaying_active.store(true, Ordering::Release);
        if ctx
            .event_tx
            .push(TapEvent::Key {
                keycode,
                is_down: true,
                is_repeat: false,
                mods,
                raw_flags: flags,
                secondary_fn,
                hold_id: Some(hold_id),
                focus_epoch: epoch,
                at: now,
            })
            .is_ok()
        {
            return std::ptr::null_mut();
        }
        ctx.shared.active_hold_id.store(0, Ordering::Release);
        ctx.shared.replaying_active.store(false, Ordering::Release);
        ctx.hold_started_at = None;
        ctx.hold_started_id = 0;
        ctx.suppress_up_kc = None;
    }

    if ctx
        .event_tx
        .push(TapEvent::Key {
            keycode,
            is_down,
            is_repeat,
            mods,
            raw_flags: flags,
            secondary_fn,
            hold_id: None,
            focus_epoch: epoch,
            at: now,
        })
        .is_err()
    {
        // Ring overflowed -> synchronously bump focus_epoch so worker drops stale state.
        ctx.shared.focus_epoch.fetch_add(1, Ordering::AcqRel);
    }
    event
}

fn modifier_edge_is_down(keycode: u16, prev: CGEventFlags, curr: CGEventFlags) -> bool {
    let specific_mask = match keycode {
        KVK_LSHIFT => Some(NX_DEVICE_LSHIFT_MASK),
        KVK_RSHIFT => Some(NX_DEVICE_RSHIFT_MASK),
        KVK_LCTRL => Some(NX_DEVICE_LCTL_MASK),
        KVK_RCTRL => Some(NX_DEVICE_RCTL_MASK),
        KVK_LOPT => Some(NX_DEVICE_LALT_MASK),
        KVK_ROPT => Some(NX_DEVICE_RALT_MASK),
        KVK_LCMD => Some(NX_DEVICE_LCMD_MASK),
        KVK_RCMD => Some(NX_DEVICE_RCMD_MASK),
        _ => None,
    };
    if let Some(m) = specific_mask {
        if ((prev ^ curr) & m) != 0 {
            return (curr & m) != 0;
        }
    }
    let agg_mask = match keycode {
        KVK_LSHIFT | KVK_RSHIFT => K_CG_EVENT_FLAG_MASK_SHIFT,
        KVK_LCTRL | KVK_RCTRL => K_CG_EVENT_FLAG_MASK_CONTROL,
        KVK_LOPT | KVK_ROPT => K_CG_EVENT_FLAG_MASK_ALTERNATE,
        KVK_LCMD | KVK_RCMD => K_CG_EVENT_FLAG_MASK_COMMAND,
        0x39 => K_CG_EVENT_FLAG_MASK_ALPHA_SHIFT,
        _ => return false,
    };
    (curr & agg_mask) != 0
}
