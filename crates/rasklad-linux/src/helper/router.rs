//! Deterministic, testable input-routing state machine for `rasklad-helper`:
//! - Manages per-keyboard physical key tracking (`kb_pressed`) and virtual uinput state (`virt_pressed`)
//! - Tracks pointer clicks across the full lifetime of an `ActiveHold`
//! - Releases both modifiers and conflicting rollover keys before replay so overlapped presses
//!   (`ghbdtn` + Space while `N` is still held) never lose characters or stick keys
//! - Separates replacement output status (`ReplaceOutcome`) from post-trigger queued-tail replay
//! - Never emits held or queued `KEY_ENTER` after a pointer click, session abort, or IPC disconnect

use rasklad_ipc::{AgentCommand, HelperEvent, ReplaceOutcome, ReplayStroke};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

pub(crate) const HOLD_TIMEOUT: Duration = Duration::from_millis(250);
pub(crate) const DOUBLE_SHIFT_WINDOW: Duration = Duration::from_millis(370);
pub(crate) const MAX_QUEUED_EVENTS: usize = 64;
pub(crate) const MAX_REPLACE_LEN: usize = 64;
pub(crate) const UINPUT_PACE_THRESHOLD_EVENTS: usize = 40;

pub(crate) const KEY_ESC: u16 = 1;
pub(crate) const KEY_BACKSPACE: u16 = 14;
pub(crate) const KEY_ENTER: u16 = 28;
pub(crate) const KEY_LEFTCTRL: u16 = 29;
pub(crate) const KEY_LEFTSHIFT: u16 = 42;
pub(crate) const KEY_Z: u16 = 44;
pub(crate) const KEY_RIGHTSHIFT: u16 = 54;
pub(crate) const KEY_LEFTALT: u16 = 56;
pub(crate) const KEY_SPACE: u16 = 57;
pub(crate) const KEY_CAPSLOCK: u16 = 58;
pub(crate) const KEY_RIGHTCTRL: u16 = 97;
pub(crate) const KEY_RIGHTALT: u16 = 100;
pub(crate) const KEY_LEFTMETA: u16 = 125;
pub(crate) const KEY_RIGHTMETA: u16 = 126;

#[derive(Debug, Clone, Default)]
pub(crate) struct HoldPolicy {
    pub active: bool,
    pub hold_space: bool,
    pub hold_enter: bool,
    pub hold_backspace_undo: bool,
    pub manual_key_code: Option<u16>,
    pub hold_ctrl_shift_space: bool,
    pub hold_ctrl_shift_z: bool,
    pub hold_double_shift: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct QueuedKeyEvent {
    pub kb_id: u64,
    pub code: u16,
    pub value: i32,
}

pub(crate) struct ActiveHold {
    pub hold_id: u64,
    pub trigger_code: u16,
    pub started_at: Instant,
    /// Snapshot of modifier keycodes physically held at the EXACT instant the trigger was pressed.
    pub mods_at_start: Vec<u16>,
    pub queued: Vec<QueuedKeyEvent>,
    /// Set to `true` if ANY pointer click occurred while this hold was active.
    pub pointer_clicked: bool,
    /// True for key-up holds (e.g. `double_shift`) whose Shift release was already forwarded to
    /// uinput: `ReleasePass` / timeout / disconnect must NEVER synthesize a phantom key-down.
    pub suppress_trigger_emit: bool,
}

pub(crate) trait RouterIo {
    fn emit_key(&mut self, code: u16, value: i32);
    fn emit_syn(&mut self);
    /// Whether uinput/IPC capture is currently active (true during normal capture or disconnect flush).
    fn should_capture(&self) -> bool;
    /// Called whenever emitted raw input_events reach `UINPUT_PACE_THRESHOLD_EVENTS`.
    /// Returns `(aborted, saw_new_pointer_click)`.
    fn pace_burst(&mut self, check_abort: bool) -> (bool, bool);
    /// Non-blocking (0 ms) check for unread pointer clicks, pending logind session change/lock,
    /// or helper stop signal. Returns `(aborted, saw_new_pointer_click)`.
    fn check_abort_nonblocking(&mut self) -> (bool, bool);
    /// Forward an IPC event to the connected agent (no-op if disconnected).
    fn send_event(&mut self, event: &HelperEvent);
    /// Monotonic clock source (injectable in unit tests).
    fn now(&self) -> Instant;
}

struct ReplaceExecReport {
    outcome: ReplaceOutcome,
    queue_aborted: bool,
    saw_new_click: bool,
    deferred_events: Vec<HelperEvent>,
}

pub(crate) struct InputRouter {
    kb_pressed: HashMap<u64, HashSet<u16>>,
    virt_pressed: HashSet<u16>,
    pub capslock_led: bool,
    pub policy: HoldPolicy,
    active_hold: Option<ActiveHold>,
    next_hold_id: u64,
    uinput_burst_events: usize,
    pub panic_bypass: bool,
    shift_tap_armed: Option<u16>,
    last_shift_tap: Option<(u16, Instant)>,
}

impl InputRouter {
    pub fn new() -> Self {
        Self {
            kb_pressed: HashMap::new(),
            virt_pressed: HashSet::new(),
            capslock_led: false,
            policy: HoldPolicy::default(),
            active_hold: None,
            next_hold_id: 1,
            uinput_burst_events: 0,
            panic_bypass: false,
            shift_tap_armed: None,
            last_shift_tap: None,
        }
    }

    pub fn has_active_hold(&self) -> bool {
        self.active_hold.is_some()
    }

    pub fn register_keyboard(&mut self, kb_id: u64) {
        self.kb_pressed.insert(kb_id, HashSet::new());
    }

    pub fn clear_keyboards(&mut self) {
        self.kb_pressed.clear();
    }

    pub fn unregister_keyboards(&mut self, ids: &[u64], io: &mut impl RouterIo) {
        let mut removed_keys: HashSet<u16> = HashSet::new();
        for id in ids {
            if let Some(pressed) = self.kb_pressed.remove(id) {
                removed_keys.extend(pressed);
            }
        }
        let mut to_release: Vec<u16> = removed_keys
            .into_iter()
            .filter(|&code| !self.is_phys_pressed(code) && self.virt_pressed.contains(&code))
            .collect();
        to_release.sort_unstable();
        for code in &to_release {
            self.emit_key(io, *code, 0);
        }
        if !to_release.is_empty() {
            self.emit_syn(io);
        }
    }

    pub fn reconcile_after_syn_dropped(
        &mut self,
        kb_id: u64,
        kernel_pressed: HashSet<u16>,
        io: &mut impl RouterIo,
    ) {
        self.shift_tap_armed = None;
        self.last_shift_tap = None;
        self.abort_hold_passthrough(io, false, true);
        if let Some(pressed) = self.kb_pressed.get_mut(&kb_id) {
            *pressed = kernel_pressed;
        }
        let union_phys: HashSet<u16> = self
            .kb_pressed
            .values()
            .flat_map(|s| s.iter().copied())
            .collect();
        let mut to_release: Vec<u16> = self
            .virt_pressed
            .iter()
            .copied()
            .filter(|c| !union_phys.contains(c))
            .collect();
        to_release.sort_unstable();
        for c in to_release {
            self.emit_key(io, c, 0);
        }
        self.emit_syn(io);
        io.send_event(&HelperEvent::SynDroppedResync);
    }

    pub fn release_all_virtual_keys(&mut self, io: &mut impl RouterIo) {
        let mut pressed: Vec<u16> = self.virt_pressed.drain().collect();
        pressed.sort_unstable();
        for code in pressed {
            io.emit_key(code, 0);
            self.uinput_burst_events += 1;
        }
        self.emit_syn(io);
    }

    /// Record a pointer click observed by the main loop: remember it for the full lifetime of any
    /// active hold and forward `HelperEvent::PointerClick` to the agent.
    pub fn on_pointer_click(&mut self, io: &mut impl RouterIo) {
        self.shift_tap_armed = None;
        self.last_shift_tap = None;
        if let Some(ref mut hold) = self.active_hold {
            hold.pointer_clicked = true;
        }
        io.send_event(&HelperEvent::PointerClick);
    }

    /// Safely flush an in-flight hold when the agent disconnects: NEVER emit a held or queued
    /// `KEY_ENTER`, Ctrl-chord hotkey, or post-click trigger!
    pub fn on_client_disconnect(&mut self, io: &mut impl RouterIo) {
        self.shift_tap_armed = None;
        self.last_shift_tap = None;
        let emit_trigger = self.active_hold.as_ref().is_some_and(|h| {
            let is_ctrl_chord = h
                .mods_at_start
                .iter()
                .any(|&c| c == KEY_LEFTCTRL || c == KEY_RIGHTCTRL);
            !h.suppress_trigger_emit
                && h.trigger_code != KEY_ENTER
                && !is_ctrl_chord
                && !h.pointer_clicked
        });
        self.abort_hold_passthrough(io, emit_trigger, true);
        self.policy = HoldPolicy::default();
    }

    pub fn check_hold_timeout(&mut self, io: &mut impl RouterIo) {
        let timed_out = self.active_hold.as_ref().and_then(|hold| {
            if io.now().saturating_duration_since(hold.started_at) >= HOLD_TIMEOUT {
                let is_ctrl_chord = hold
                    .mods_at_start
                    .iter()
                    .any(|&c| c == KEY_LEFTCTRL || c == KEY_RIGHTCTRL);
                let emit_trigger = !hold.suppress_trigger_emit
                    && hold.trigger_code != KEY_ENTER
                    && !is_ctrl_chord
                    && !hold.pointer_clicked;
                let force_drop_enter = hold.trigger_code == KEY_ENTER || hold.pointer_clicked;
                Some((
                    hold.hold_id,
                    hold.trigger_code,
                    emit_trigger,
                    force_drop_enter,
                ))
            } else {
                None
            }
        });
        if let Some((hold_id, trigger_code, emit_trigger, force_drop_enter)) = timed_out {
            tracing::warn!(
                hold_id,
                trigger = trigger_code,
                "agent hold watchdog (250ms) expired; flushing safely"
            );
            self.abort_hold_passthrough(io, emit_trigger, force_drop_enter);
        }
    }

    pub fn abort_hold_passthrough(
        &mut self,
        io: &mut impl RouterIo,
        emit_trigger: bool,
        force_drop_enter: bool,
    ) {
        let Some(hold) = self.active_hold.take() else {
            return;
        };
        self.uinput_burst_events = 0;
        let (ab_nb, clk_nb) = io.check_abort_nonblocking();
        let drop_enter = !emit_trigger || force_drop_enter || hold.pointer_clicked || ab_nb;
        let really_emit = emit_trigger
            && !hold.suppress_trigger_emit
            && !(drop_enter && hold.trigger_code == KEY_ENTER);

        let (_, q_clk, deferred) = if really_emit {
            self.emit_key(io, hold.trigger_code, 1);
            self.emit_syn(io);
            self.replay_queued_events(io, &hold.queued, None, drop_enter)
        } else {
            let skip_up = (!hold.suppress_trigger_emit).then_some(hold.trigger_code);
            self.replay_queued_events(io, &hold.queued, skip_up, true)
        };
        for ev in deferred {
            if !io.should_capture() {
                break;
            }
            io.send_event(&ev);
        }
        if (clk_nb || q_clk) && io.should_capture() {
            io.send_event(&HelperEvent::PointerClick);
        }
    }

    /// Process a physical key event from keyboard `kb_id`.
    /// Returns `true` if the emergency hardware panic chord (`LCtrl+LAlt+LShift+Esc`) fired.
    pub fn handle_physical_key(
        &mut self,
        kb_id: u64,
        code: u16,
        value: i32,
        io: &mut impl RouterIo,
    ) -> bool {
        // Hardware emergency chord: LCtrl + LAlt + LShift + Esc releases ALL grabs immediately,
        // even if a hold transaction is currently in flight!
        if value == 1
            && code == KEY_ESC
            && self.is_phys_pressed_with_hold_queue(KEY_LEFTCTRL)
            && self.is_phys_pressed_with_hold_queue(KEY_LEFTALT)
            && self.is_phys_pressed_with_hold_queue(KEY_LEFTSHIFT)
        {
            tracing::warn!("hardware emergency chord pressed -> releasing all keyboard grabs");
            self.panic_bypass = true;
            self.active_hold = None;
            self.shift_tap_armed = None;
            self.last_shift_tap = None;
            self.release_all_virtual_keys(io);
            io.send_event(&HelperEvent::PanicReleased);
            return true;
        }

        // If a hold transaction is already in flight, queue events WITHOUT mutating physical state
        // prematurely so `replay_queued_events` processes them in exact chronological order!
        let saturated = if let Some(ref mut hold) = self.active_hold {
            if hold.queued.len() < MAX_QUEUED_EVENTS {
                hold.queued.push(QueuedKeyEvent { kb_id, code, value });
                return false;
            }
            let is_ctrl_chord = hold
                .mods_at_start
                .iter()
                .any(|&c| c == KEY_LEFTCTRL || c == KEY_RIGHTCTRL);
            let emit_trig = !hold.suppress_trigger_emit
                && hold.trigger_code != KEY_ENTER
                && !is_ctrl_chord
                && !hold.pointer_clicked;
            let force_drop_enter = hold.trigger_code == KEY_ENTER || hold.pointer_clicked;
            Some((emit_trig, force_drop_enter))
        } else {
            None
        };
        if let Some((emit_trig, force_drop_enter)) = saturated {
            self.abort_hold_passthrough(io, emit_trig, force_drop_enter);
        }

        // Update per-device pressed state.
        let pressed = self.kb_pressed.entry(kb_id).or_default();
        match value {
            1 => {
                pressed.insert(code);
            }
            0 => {
                pressed.remove(&code);
            }
            _ => {}
        }

        let (shift, ctrl, alt, meta) = self.current_mods();

        // Track pure Shift taps for `hold_double_shift` without ever delaying Shift itself.
        if value == 1 {
            if matches!(code, KEY_LEFTSHIFT | KEY_RIGHTSHIFT) && !ctrl && !alt && !meta {
                let other = if code == KEY_LEFTSHIFT {
                    KEY_RIGHTSHIFT
                } else {
                    KEY_LEFTSHIFT
                };
                if !self.is_phys_pressed(other) {
                    self.shift_tap_armed = Some(code);
                } else {
                    self.shift_tap_armed = None;
                    self.last_shift_tap = None;
                }
            } else {
                self.shift_tap_armed = None;
                self.last_shift_tap = None;
            }
        } else if value == 2 {
            self.shift_tap_armed = None;
            self.last_shift_tap = None;
        }

        let ctrl_shift_space = code == KEY_SPACE
            && self.policy.hold_ctrl_shift_space
            && ctrl
            && shift
            && !alt
            && !meta;
        let ctrl_shift_z =
            code == KEY_Z && self.policy.hold_ctrl_shift_z && ctrl && shift && !alt && !meta;
        let should_hold = value == 1
            && self.policy.active
            && (ctrl_shift_space
                || ctrl_shift_z
                || (!ctrl
                    && !alt
                    && !meta
                    && ((code == KEY_SPACE && self.policy.hold_space)
                        || (code == KEY_ENTER && self.policy.hold_enter && !shift)
                        || (code == KEY_BACKSPACE && self.policy.hold_backspace_undo && !shift)
                        || self.policy.manual_key_code == Some(code))));

        if should_hold {
            let hold_id = self.next_hold_id;
            self.next_hold_id = self.next_hold_id.wrapping_add(1).max(1);
            let mods_at_start = self.snapshot_held_modifier_codes();
            self.active_hold = Some(ActiveHold {
                hold_id,
                trigger_code: code,
                started_at: io.now(),
                mods_at_start,
                queued: Vec::with_capacity(8),
                pointer_clicked: false,
                suppress_trigger_emit: false,
            });
            io.send_event(&HelperEvent::KeyEvent {
                code,
                value,
                hold_id: Some(hold_id),
                shift,
                ctrl,
                alt,
                meta,
                capslock: self.capslock_led,
            });
            return false;
        }

        // Normal key: forward press/release immediately (<0.1ms); compositor handles autorepeat.
        if value == 1 {
            self.emit_key(io, code, 1);
            self.emit_syn(io);
        } else if value == 0 && !self.is_phys_pressed(code) && self.virt_pressed.contains(&code) {
            // Only release on virtual keyboard once NO physical keyboard still holds this key
            // AND it is actually pressed virtually (reconciles pre-released rollover keys!).
            self.emit_key(io, code, 0);
            self.emit_syn(io);
        }

        // After forwarding Shift key-up cleanly to uinput, open a single-use hold if a physical
        // double-Shift tap just completed under `hold_double_shift`.
        let mut key_up_hold_id = None;
        if value == 0
            && matches!(code, KEY_LEFTSHIFT | KEY_RIGHTSHIFT)
            && self.shift_tap_armed == Some(code)
        {
            self.shift_tap_armed = None;
            let now = io.now();
            if self.policy.active && self.policy.hold_double_shift {
                if let Some((prev_code, prev_time)) = self.last_shift_tap {
                    if prev_code == code
                        && now.saturating_duration_since(prev_time) <= DOUBLE_SHIFT_WINDOW
                    {
                        self.last_shift_tap = None;
                        let hold_id = self.next_hold_id;
                        self.next_hold_id = self.next_hold_id.wrapping_add(1).max(1);
                        let mods_at_start = self.snapshot_held_modifier_codes();
                        self.active_hold = Some(ActiveHold {
                            hold_id,
                            trigger_code: code,
                            started_at: now,
                            mods_at_start,
                            queued: Vec::with_capacity(8),
                            pointer_clicked: false,
                            suppress_trigger_emit: true,
                        });
                        key_up_hold_id = Some(hold_id);
                    } else {
                        self.last_shift_tap = Some((code, now));
                    }
                } else {
                    self.last_shift_tap = Some((code, now));
                }
            } else {
                self.last_shift_tap = None;
            }
        }

        io.send_event(&HelperEvent::KeyEvent {
            code,
            value,
            hold_id: key_up_hold_id,
            shift,
            ctrl,
            alt,
            meta,
            capslock: self.capslock_led,
        });
        false
    }

    /// Process a batch of agent commands read together with socket EOF/error status (`closed`).
    /// When `closed == true`, NEVER execute commands (such as `ReleasePass`) that could emit a
    /// held Enter from a disconnected/crashed agent — disconnect and drop Enter immediately!
    pub fn handle_client_batch(
        &mut self,
        cmds: Vec<AgentCommand>,
        closed: bool,
        io: &mut impl RouterIo,
    ) {
        if closed {
            self.on_client_disconnect(io);
            return;
        }
        for cmd in cmds {
            if !io.should_capture() {
                break;
            }
            self.handle_agent_command(cmd, io);
        }
    }

    pub fn handle_agent_command(&mut self, cmd: AgentCommand, io: &mut impl RouterIo) {
        match cmd {
            AgentCommand::SetHoldPolicy {
                active,
                hold_space,
                hold_enter,
                hold_backspace_undo,
                manual_key_code,
                hold_ctrl_shift_space,
                hold_ctrl_shift_z,
                hold_double_shift,
            } => {
                self.policy = HoldPolicy {
                    active,
                    hold_space,
                    hold_enter,
                    hold_backspace_undo,
                    manual_key_code,
                    hold_ctrl_shift_space,
                    hold_ctrl_shift_z,
                    hold_double_shift,
                };
            }
            AgentCommand::ReleasePass {
                hold_id,
                emit_trigger,
            } => {
                if self
                    .active_hold
                    .as_ref()
                    .is_some_and(|h| h.hold_id == hold_id)
                {
                    let hold = self.active_hold.take().unwrap();
                    self.uinput_burst_events = 0;
                    // Check BOTH remembered hold clicks AND unread pointer/session events BEFORE
                    // emitting any delayed Enter or queued Enter!
                    let (ab_nb, clk_nb) = io.check_abort_nonblocking();
                    let drop_enter = hold.pointer_clicked || ab_nb;
                    let really_emit = emit_trigger
                        && !hold.suppress_trigger_emit
                        && !(drop_enter && hold.trigger_code == KEY_ENTER);

                    let (_, q_clk, deferred) = if really_emit {
                        self.emit_key(io, hold.trigger_code, 1);
                        self.emit_syn(io);
                        self.replay_queued_events(io, &hold.queued, None, drop_enter)
                    } else {
                        let skip_up = (!hold.suppress_trigger_emit).then_some(hold.trigger_code);
                        self.replay_queued_events(io, &hold.queued, skip_up, drop_enter)
                    };
                    for ev in deferred {
                        if !io.should_capture() {
                            break;
                        }
                        io.send_event(&ev);
                    }
                    if (clk_nb || q_clk) && io.should_capture() {
                        io.send_event(&HelperEvent::PointerClick);
                    }
                }
            }
            AgentCommand::AbortDropTrigger { hold_id } => {
                if self
                    .active_hold
                    .as_ref()
                    .is_some_and(|h| h.hold_id == hold_id)
                {
                    let hold = self.active_hold.take().unwrap();
                    self.uinput_burst_events = 0;
                    // NEVER emit dropped Enter into a new window; drop any queued Enter presses too!
                    let skip_up = (!hold.suppress_trigger_emit).then_some(hold.trigger_code);
                    let (_, q_clk, deferred) =
                        self.replay_queued_events(io, &hold.queued, skip_up, true);
                    for ev in deferred {
                        if !io.should_capture() {
                            break;
                        }
                        io.send_event(&ev);
                    }
                    if q_clk && io.should_capture() {
                        io.send_event(&HelperEvent::PointerClick);
                    }
                }
            }
            AgentCommand::ExecuteReplace {
                hold_id,
                backspaces,
                replay,
                trigger_code,
                toggle_capslock,
            } => {
                if !io.should_capture() {
                    self.abort_hold_passthrough(io, false, true);
                    io.send_event(&HelperEvent::ReplaceResult {
                        hold_id,
                        applied: false,
                        outcome: Some(ReplaceOutcome::AbortedBeforeOutput),
                        queue_aborted: false,
                    });
                    return;
                }
                let now = io.now();
                let valid = self.active_hold.as_ref().is_some_and(|h| {
                    h.hold_id == hold_id
                        && now.saturating_duration_since(h.started_at) <= HOLD_TIMEOUT
                });
                if !valid
                    || backspaces > MAX_REPLACE_LEN
                    || replay.len() > MAX_REPLACE_LEN
                    || replay.iter().any(|s| s.evdev_code == KEY_ENTER)
                {
                    io.send_event(&HelperEvent::ReplaceResult {
                        hold_id,
                        applied: false,
                        outcome: Some(ReplaceOutcome::AbortedBeforeOutput),
                        queue_aborted: false,
                    });
                    return;
                }
                let hold = self.active_hold.take().unwrap();
                let report = self.execute_replace(
                    io,
                    backspaces,
                    &replay,
                    trigger_code,
                    toggle_capslock,
                    hold,
                );
                // Emit ReplaceResult FIRST (strictly chronological), then replayed post-trigger
                // keys, then any newly observed PointerClick so PointerClick is never overridden.
                if io.should_capture() {
                    io.send_event(&HelperEvent::ReplaceResult {
                        hold_id,
                        applied: report.outcome == ReplaceOutcome::Completed,
                        outcome: Some(report.outcome),
                        queue_aborted: report.queue_aborted,
                    });
                }
                for ev in report.deferred_events {
                    if !io.should_capture() {
                        break;
                    }
                    io.send_event(&ev);
                }
                if report.saw_new_click && io.should_capture() {
                    io.send_event(&HelperEvent::PointerClick);
                }
            }
            AgentCommand::RequestStatus | AgentCommand::Ping => {}
        }
    }

    fn execute_replace(
        &mut self,
        io: &mut impl RouterIo,
        backspaces: usize,
        replay: &[ReplayStroke],
        trigger_code: Option<u16>,
        toggle_capslock: bool,
        hold: ActiveHold,
    ) -> ReplaceExecReport {
        self.uinput_burst_events = 0;
        let mut saw_new_click = false;

        // 0. Check BOTH remembered hold clicks AND unread pointer/session events BEFORE emitting
        // the very first Backspace — catches short words (< 40 events, e.g. `rfr` -> `как`) too!
        let (ab_pre, clk_pre) = io.check_abort_nonblocking();
        saw_new_click |= clk_pre;
        if hold.pointer_clicked || ab_pre {
            let skip_up = (!hold.suppress_trigger_emit).then_some(hold.trigger_code);
            let (q_ab, q_clk, deferred_events) =
                self.replay_queued_events(io, &hold.queued, skip_up, true);
            saw_new_click |= q_clk;
            return ReplaceExecReport {
                outcome: ReplaceOutcome::AbortedBeforeOutput,
                queue_aborted: q_ab,
                saw_new_click,
                deferred_events,
            };
        }

        // 1. Temporarily release held virtual modifiers AND any conflicting virtual non-modifier
        // keys (e.g. `N` still physically held during fast rollover `ghbdtn` + Space) so the
        // kernel never ignores a duplicate `EV_KEY(code, 1)` during replay!
        let mut virt_mods: Vec<u16> = self
            .virt_pressed
            .iter()
            .copied()
            .filter(|&c| is_modifier_code(c))
            .collect();
        virt_mods.sort_unstable();

        let mut conflicting_keys: Vec<u16> = self
            .virt_pressed
            .iter()
            .copied()
            .filter(|&c| {
                !is_modifier_code(c)
                    && ((backspaces > 0 && c == KEY_BACKSPACE)
                        || (toggle_capslock && c == KEY_CAPSLOCK)
                        || trigger_code == Some(c)
                        || replay.iter().any(|s| s.evdev_code == c))
            })
            .collect();
        conflicting_keys.sort_unstable();

        for &m in &virt_mods {
            self.emit_key(io, m, 0);
        }
        for &c in &conflicting_keys {
            self.emit_key(io, c, 0);
        }
        if !virt_mods.is_empty() || !conflicting_keys.is_empty() {
            self.emit_syn(io);
        }

        let mut replace_aborted = false;
        let mut emitted_any_output = false;

        // 2. Emit N Backspaces (pacing at 40 raw events, and running 0-ms abort/click checks
        // before EVERY Backspace — including the first one right after releasing modifiers /
        // conflicting keys — so even short words like `rfr` -> `как` abort immediately!).
        for _ in 0..backspaces {
            let (ab, clk) = self.check_or_pace_abort(io);
            saw_new_click |= clk;
            if ab {
                replace_aborted = true;
                break;
            }
            self.emit_key(io, KEY_BACKSPACE, 1);
            self.emit_syn(io);
            self.emit_key(io, KEY_BACKSPACE, 0);
            self.emit_syn(io);
            emitted_any_output = true;
        }

        // 3. Toggle CapsLock OFF before replaying letters if requested.
        if !replace_aborted && toggle_capslock {
            let (ab, clk) = self.check_or_pace_abort(io);
            saw_new_click |= clk;
            if ab {
                replace_aborted = true;
            } else {
                self.emit_key(io, KEY_CAPSLOCK, 1);
                self.emit_syn(io);
                self.emit_key(io, KEY_CAPSLOCK, 0);
                self.emit_syn(io);
                self.capslock_led = !self.capslock_led;
                emitted_any_output = true;
            }
        }

        // 4. Replay replacement physical strokes with exact Shift transitions.
        let mut synth_shift = false;
        if !replace_aborted {
            for stroke in replay {
                let (ab, clk) = self.check_or_pace_abort(io);
                saw_new_click |= clk;
                if ab {
                    replace_aborted = true;
                    break;
                }
                if stroke.shift != synth_shift {
                    self.emit_key(io, KEY_LEFTSHIFT, i32::from(stroke.shift));
                    self.emit_syn(io);
                    synth_shift = stroke.shift;
                }
                self.emit_key(io, stroke.evdev_code, 1);
                self.emit_syn(io);
                self.emit_key(io, stroke.evdev_code, 0);
                self.emit_syn(io);
                emitted_any_output = true;
            }
        }
        if synth_shift {
            self.emit_key(io, KEY_LEFTSHIFT, 0);
            self.emit_syn(io);
        }

        // 5. Emit trigger (Space / Enter) if requested — ALWAYS check for abort/click right before
        // emitting the trigger, regardless of word length (< 40 events included)!
        if !replace_aborted {
            if let Some(trig) = trigger_code {
                let (ab, clk) = self.check_or_pace_abort(io);
                saw_new_click |= clk;
                if ab {
                    replace_aborted = true;
                } else {
                    self.emit_key(io, trig, 1);
                    self.emit_syn(io);
                    self.emit_key(io, trig, 0);
                    self.emit_syn(io);
                    emitted_any_output = true;
                }
            }
        }

        // Freeze replacement phase outcome BEFORE restoring modifiers or replaying queued tail!
        // A click during post-trigger queued-tail replay MUST NOT turn a Completed replacement
        // into `applied = false`!
        let outcome = if !replace_aborted {
            ReplaceOutcome::Completed
        } else if emitted_any_output {
            ReplaceOutcome::PartialOutput
        } else {
            ReplaceOutcome::AbortedBeforeOutput
        };

        // 6. Restore modifiers from the EXACT snapshot at hold start (BEFORE queued events!)
        // so queued `<letter> then <Shift up>` replays the letter WITH Shift still held!
        // Non-modifier rollover keys are deliberately NOT re-pressed (they would emit duplicates).
        let mut tail_drop_enter = replace_aborted;
        let mut restore_saw_click = false;
        if !hold.mods_at_start.is_empty() {
            let (_, clk) = self.pace_uinput_if_needed(io, false);
            if clk {
                saw_new_click = true;
                tail_drop_enter = true;
                restore_saw_click = true;
            }
            for &m in &hold.mods_at_start {
                self.emit_key(io, m, 1);
            }
            self.emit_syn(io);
        }

        // 7. Replay queued events in exact order (paced by raw event count, aborting queued Enter
        // presses if a click/session-change/stop arrives before or during tail replay!).
        let skip_up = (!hold.suppress_trigger_emit).then_some(hold.trigger_code);
        let (q_aborted, q_clicked, deferred_events) =
            self.replay_queued_events(io, &hold.queued, skip_up, tail_drop_enter);
        saw_new_click |= q_clicked;

        ReplaceExecReport {
            outcome,
            queue_aborted: q_aborted || restore_saw_click,
            saw_new_click,
            deferred_events,
        }
    }

    fn replay_queued_events(
        &mut self,
        io: &mut impl RouterIo,
        queued: &[QueuedKeyEvent],
        skip_first_up_for: Option<u16>,
        initial_drop_enter: bool,
    ) -> (bool, bool, Vec<HelperEvent>) {
        let mut skipped_up = false;
        let mut drop_enter = initial_drop_enter;
        let mut aborted_during_replay = false;
        let mut saw_pointer_click = false;
        let mut deferred_events: Vec<HelperEvent> = Vec::with_capacity(queued.len());

        for &ev in queued {
            if !io.should_capture() {
                break;
            }
            // Update per-device physical tracking in exact chronological order as we replay!
            if let Some(pressed) = self.kb_pressed.get_mut(&ev.kb_id) {
                match ev.value {
                    1 => {
                        pressed.insert(ev.code);
                    }
                    0 => {
                        pressed.remove(&ev.code);
                    }
                    _ => {}
                }
            }
            if let Some(trig) = skip_first_up_for {
                if !skipped_up
                    && ev.code == trig
                    && ev.value == 0
                    && !self.virt_pressed.contains(&trig)
                {
                    skipped_up = true;
                    continue;
                }
            }
            // Never drop `KEY_ENTER` release (`value == 0`) if Enter was already virtually pressed
            // before the hold started, or it would remain stuck virtually down!
            if drop_enter && ev.code == KEY_ENTER && ev.value != 0 {
                continue;
            }
            if ev.value == 1 {
                let (ab, clk) = self.pace_uinput_if_needed(io, !drop_enter);
                saw_pointer_click |= clk;
                if ab {
                    drop_enter = true;
                    aborted_during_replay = true;
                }
                if !drop_enter && ev.code == KEY_ENTER {
                    let (ab2, clk2) = io.check_abort_nonblocking();
                    saw_pointer_click |= clk2;
                    if ab2 {
                        drop_enter = true;
                        aborted_during_replay = true;
                    }
                }
                if drop_enter && ev.code == KEY_ENTER {
                    continue;
                }
                self.emit_key(io, ev.code, 1);
                self.emit_syn(io);
            } else if ev.value == 0
                && !self.is_phys_pressed(ev.code)
                && self.virt_pressed.contains(&ev.code)
            {
                let (ab, clk) = self.pace_uinput_if_needed(io, !drop_enter);
                saw_pointer_click |= clk;
                if ab {
                    drop_enter = true;
                    aborted_during_replay = true;
                }
                self.emit_key(io, ev.code, 0);
                self.emit_syn(io);
            }
            let (shift, ctrl, alt, meta) = self.current_mods();
            deferred_events.push(HelperEvent::KeyEvent {
                code: ev.code,
                value: ev.value,
                hold_id: None,
                shift,
                ctrl,
                alt,
                meta,
                capslock: self.capslock_led,
            });
        }
        (aborted_during_replay, saw_pointer_click, deferred_events)
    }

    fn check_or_pace_abort(&mut self, io: &mut impl RouterIo) -> (bool, bool) {
        if self.uinput_burst_events >= UINPUT_PACE_THRESHOLD_EVENTS {
            self.uinput_burst_events = 0;
            io.pace_burst(true)
        } else {
            io.check_abort_nonblocking()
        }
    }

    fn pace_uinput_if_needed(&mut self, io: &mut impl RouterIo, check_abort: bool) -> (bool, bool) {
        if self.uinput_burst_events < UINPUT_PACE_THRESHOLD_EVENTS {
            return (false, false);
        }
        self.uinput_burst_events = 0;
        io.pace_burst(check_abort)
    }

    fn emit_key(&mut self, io: &mut impl RouterIo, code: u16, value: i32) {
        match value {
            1 => {
                self.virt_pressed.insert(code);
            }
            0 => {
                self.virt_pressed.remove(&code);
            }
            _ => {}
        }
        io.emit_key(code, value);
        self.uinput_burst_events += 1;
    }

    fn emit_syn(&mut self, io: &mut impl RouterIo) {
        io.emit_syn();
        self.uinput_burst_events += 1;
    }

    fn is_phys_pressed(&self, code: u16) -> bool {
        self.kb_pressed.values().any(|s| s.contains(&code))
    }

    fn current_mods(&self) -> (bool, bool, bool, bool) {
        let shift = self.is_phys_pressed(KEY_LEFTSHIFT) || self.is_phys_pressed(KEY_RIGHTSHIFT);
        let ctrl = self.is_phys_pressed(KEY_LEFTCTRL) || self.is_phys_pressed(KEY_RIGHTCTRL);
        let alt = self.is_phys_pressed(KEY_LEFTALT) || self.is_phys_pressed(KEY_RIGHTALT);
        let meta = self.is_phys_pressed(KEY_LEFTMETA) || self.is_phys_pressed(KEY_RIGHTMETA);
        (shift, ctrl, alt, meta)
    }

    fn snapshot_held_modifier_codes(&self) -> Vec<u16> {
        [
            KEY_LEFTSHIFT,
            KEY_RIGHTSHIFT,
            KEY_LEFTCTRL,
            KEY_RIGHTCTRL,
            KEY_LEFTALT,
            KEY_RIGHTALT,
            KEY_LEFTMETA,
            KEY_RIGHTMETA,
        ]
        .into_iter()
        .filter(|&c| self.is_phys_pressed(c))
        .collect()
    }

    fn is_phys_pressed_with_hold_queue(&self, target_code: u16) -> bool {
        let mut pressed = self.is_phys_pressed(target_code);
        if let Some(ref hold) = self.active_hold {
            for q in &hold.queued {
                if q.code == target_code {
                    match q.value {
                        1 => pressed = true,
                        0 => pressed = false,
                        _ => {}
                    }
                }
            }
        }
        pressed
    }
}

pub(crate) fn is_modifier_code(code: u16) -> bool {
    matches!(
        code,
        KEY_LEFTSHIFT
            | KEY_RIGHTSHIFT
            | KEY_LEFTCTRL
            | KEY_RIGHTCTRL
            | KEY_LEFTALT
            | KEY_RIGHTALT
            | KEY_LEFTMETA
            | KEY_RIGHTMETA
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    const KEY_R: u16 = 19;
    const KEY_T: u16 = 20;
    const KEY_D: u16 = 32;
    const KEY_F: u16 = 33;
    const KEY_G: u16 = 34;
    const KEY_H: u16 = 35;
    const KEY_B: u16 = 48;
    const KEY_N: u16 = 49;
    const KEY_A: u16 = 30;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Emitted {
        Key(u16, i32),
        Syn,
    }

    struct MockIo {
        now: Instant,
        capturing: bool,
        emitted: Vec<Emitted>,
        sent_events: Vec<HelperEvent>,
        nonblocking_aborts: VecDeque<(bool, bool)>,
        pace_aborts: VecDeque<(bool, bool)>,
    }

    impl MockIo {
        fn new() -> Self {
            Self {
                now: Instant::now(),
                capturing: true,
                emitted: Vec::new(),
                sent_events: Vec::new(),
                nonblocking_aborts: VecDeque::new(),
                pace_aborts: VecDeque::new(),
            }
        }

        fn emitted_keys(&self) -> Vec<(u16, i32)> {
            self.emitted
                .iter()
                .filter_map(|e| match *e {
                    Emitted::Key(c, v) => Some((c, v)),
                    Emitted::Syn => None,
                })
                .collect()
        }
    }

    impl RouterIo for MockIo {
        fn emit_key(&mut self, code: u16, value: i32) {
            self.emitted.push(Emitted::Key(code, value));
        }

        fn emit_syn(&mut self) {
            self.emitted.push(Emitted::Syn);
        }

        fn should_capture(&self) -> bool {
            self.capturing
        }

        fn pace_burst(&mut self, check_abort: bool) -> (bool, bool) {
            if let Some((ab, clk)) = self.pace_aborts.pop_front() {
                (check_abort && ab, clk)
            } else {
                (false, false)
            }
        }

        fn check_abort_nonblocking(&mut self) -> (bool, bool) {
            self.nonblocking_aborts
                .pop_front()
                .unwrap_or((false, false))
        }

        fn send_event(&mut self, event: &HelperEvent) {
            self.sent_events.push(event.clone());
        }

        fn now(&self) -> Instant {
            self.now
        }
    }

    fn setup_router_with_policy(hold_enter: bool) -> (InputRouter, MockIo) {
        let mut router = InputRouter::new();
        let mut io = MockIo::new();
        router.register_keyboard(1);
        router.handle_agent_command(
            AgentCommand::SetHoldPolicy {
                active: true,
                hold_space: true,
                hold_enter,
                hold_backspace_undo: true,
                manual_key_code: None,
                hold_ctrl_shift_space: false,
                hold_ctrl_shift_z: false,
                hold_double_shift: false,
            },
            &mut io,
        );
        (router, io)
    }

    #[test]
    fn pointer_click_during_hold_blocks_release_pass_enter() {
        let (mut router, mut io) = setup_router_with_policy(true);
        router.handle_physical_key(1, KEY_ENTER, 1, &mut io);
        assert!(router.has_active_hold());
        // Click into another chat window while Enter is held.
        router.on_pointer_click(&mut io);
        // Also queue a second Enter and a regular letter `a`.
        router.handle_physical_key(1, KEY_ENTER, 0, &mut io);
        router.handle_physical_key(1, KEY_A, 1, &mut io);
        router.handle_physical_key(1, KEY_A, 0, &mut io);
        router.handle_physical_key(1, KEY_ENTER, 1, &mut io);
        router.handle_physical_key(1, KEY_ENTER, 0, &mut io);

        io.emitted.clear();
        router.handle_agent_command(
            AgentCommand::ReleasePass {
                hold_id: 1,
                emit_trigger: true,
            },
            &mut io,
        );

        let keys = io.emitted_keys();
        assert!(
            !keys.iter().any(|&(c, v)| c == KEY_ENTER && v == 1),
            "delayed or queued Enter MUST NOT be emitted after pointer click, got: {keys:?}"
        );
        assert_eq!(keys, vec![(KEY_A, 1), (KEY_A, 0)]);
        assert!(router.virt_pressed.is_empty());
    }

    #[test]
    fn unread_pointer_click_blocks_release_pass_enter_and_notifies_agent() {
        let (mut router, mut io) = setup_router_with_policy(true);
        router.handle_physical_key(1, KEY_ENTER, 1, &mut io);
        io.nonblocking_aborts.push_back((true, true));
        io.emitted.clear();
        io.sent_events.clear();

        router.handle_agent_command(
            AgentCommand::ReleasePass {
                hold_id: 1,
                emit_trigger: true,
            },
            &mut io,
        );

        assert!(io.emitted_keys().is_empty());
        assert!(io.sent_events.contains(&HelperEvent::PointerClick));
    }

    #[test]
    fn short_replacement_below_40_events_aborts_before_first_backspace_on_click() {
        // `rfr` -> `как` + Space is only 28 raw uinput events (< 40 pace threshold!).
        let (mut router, mut io) = setup_router_with_policy(false);
        for code in [KEY_R, KEY_F, KEY_R] {
            router.handle_physical_key(1, code, 1, &mut io);
            router.handle_physical_key(1, code, 0, &mut io);
        }
        router.handle_physical_key(1, KEY_SPACE, 1, &mut io);
        router.on_pointer_click(&mut io);

        io.emitted.clear();
        io.sent_events.clear();
        router.handle_agent_command(
            AgentCommand::ExecuteReplace {
                hold_id: 1,
                backspaces: 3,
                replay: vec![
                    ReplayStroke {
                        evdev_code: KEY_R,
                        shift: false,
                    },
                    ReplayStroke {
                        evdev_code: KEY_F,
                        shift: false,
                    },
                    ReplayStroke {
                        evdev_code: KEY_R,
                        shift: false,
                    },
                ],
                trigger_code: Some(KEY_SPACE),
                toggle_capslock: false,
            },
            &mut io,
        );

        assert!(
            io.emitted_keys().is_empty(),
            "short replacement must emit ZERO Backspaces/letters/Space after pointer click"
        );
        assert_eq!(
            io.sent_events,
            vec![HelperEvent::ReplaceResult {
                hold_id: 1,
                applied: false,
                outcome: Some(ReplaceOutcome::AbortedBeforeOutput),
                queue_aborted: false,
            }]
        );
    }

    #[test]
    fn disconnect_client_drops_held_and_queued_enter() {
        let (mut router, mut io) = setup_router_with_policy(true);
        router.handle_physical_key(1, KEY_ENTER, 1, &mut io);
        router.handle_physical_key(1, KEY_ENTER, 0, &mut io);
        router.handle_physical_key(1, KEY_ENTER, 1, &mut io);
        router.handle_physical_key(1, KEY_ENTER, 0, &mut io);

        io.emitted.clear();
        router.on_client_disconnect(&mut io);
        assert!(!router.has_active_hold());
        assert!(
            !io.emitted_keys()
                .iter()
                .any(|&(c, v)| c == KEY_ENTER && v == 1),
            "IPC disconnect must NEVER emit held or queued Enter"
        );
    }

    #[test]
    fn click_during_queued_tail_replay_keeps_completed_replace_applied_true() {
        let (mut router, mut io) = setup_router_with_policy(true);
        router.handle_physical_key(1, KEY_SPACE, 1, &mut io);
        router.handle_physical_key(1, KEY_SPACE, 0, &mut io);
        // User hits Enter in the queued tail after Space.
        router.handle_physical_key(1, KEY_ENTER, 1, &mut io);
        router.handle_physical_key(1, KEY_ENTER, 0, &mut io);

        // 8 non-blocking checks during `rfr` -> `как` + Space (Step 0 + 3 bs + 3 replay + Space)
        // all pass; the 9th check right before queued `KEY_ENTER` observes a pointer click!
        for _ in 0..8 {
            io.nonblocking_aborts.push_back((false, false));
        }
        io.nonblocking_aborts.push_back((true, true)); // right before queued KEY_ENTER
        io.emitted.clear();
        io.sent_events.clear();

        router.handle_agent_command(
            AgentCommand::ExecuteReplace {
                hold_id: 1,
                backspaces: 3,
                replay: vec![
                    ReplayStroke {
                        evdev_code: KEY_R,
                        shift: false,
                    },
                    ReplayStroke {
                        evdev_code: KEY_F,
                        shift: false,
                    },
                    ReplayStroke {
                        evdev_code: KEY_R,
                        shift: false,
                    },
                ],
                trigger_code: Some(KEY_SPACE),
                toggle_capslock: false,
            },
            &mut io,
        );

        // Word + Space were fully emitted, queued Enter was dropped.
        let keys = io.emitted_keys();
        assert!(keys.contains(&(KEY_SPACE, 1)));
        assert!(!keys.iter().any(|&(c, v)| c == KEY_ENTER && v == 1));

        // ReplaceResult MUST report Completed / applied=true, with queue_aborted=true!
        assert_eq!(
            io.sent_events.first(),
            Some(&HelperEvent::ReplaceResult {
                hold_id: 1,
                applied: true,
                outcome: Some(ReplaceOutcome::Completed),
                queue_aborted: true,
            })
        );
        assert_eq!(io.sent_events.last(), Some(&HelperEvent::PointerClick));
    }

    #[test]
    fn abort_mid_backspace_burst_reports_partial_output() {
        let (mut router, mut io) = setup_router_with_policy(false);
        router.handle_physical_key(1, KEY_SPACE, 1, &mut io);

        // 12 backspaces = 48 raw events -> pace_burst fires after 10 backspaces (40 events).
        io.pace_aborts.push_back((true, true));
        io.emitted.clear();
        io.sent_events.clear();

        router.handle_agent_command(
            AgentCommand::ExecuteReplace {
                hold_id: 1,
                backspaces: 12,
                replay: vec![ReplayStroke {
                    evdev_code: KEY_R,
                    shift: false,
                }],
                trigger_code: Some(KEY_SPACE),
                toggle_capslock: false,
            },
            &mut io,
        );

        let bs_downs = io
            .emitted_keys()
            .iter()
            .filter(|&&(c, v)| c == KEY_BACKSPACE && v == 1)
            .count();
        assert_eq!(bs_downs, 10);
        assert!(!io.emitted_keys().iter().any(|&(c, _)| c == KEY_R));
        assert_eq!(
            io.sent_events.first(),
            Some(&HelperEvent::ReplaceResult {
                hold_id: 1,
                applied: false,
                outcome: Some(ReplaceOutcome::PartialOutput),
                queue_aborted: false,
            })
        );
    }

    #[test]
    fn rollover_ghbdtn_plus_space_while_n_still_held_releases_n_before_replay() {
        let (mut router, mut io) = setup_router_with_policy(false);
        // Type g, h, b, d, t cleanly, then hold N down while pressing Space!
        for code in [KEY_G, KEY_H, KEY_B, KEY_D, KEY_T] {
            router.handle_physical_key(1, code, 1, &mut io);
            router.handle_physical_key(1, code, 0, &mut io);
        }
        router.handle_physical_key(1, KEY_N, 1, &mut io);
        assert!(router.virt_pressed.contains(&KEY_N));

        // Space pressed BEFORE N is released!
        router.handle_physical_key(1, KEY_SPACE, 1, &mut io);
        // N is released while Space is still held (queued in ActiveHold).
        router.handle_physical_key(1, KEY_N, 0, &mut io);
        router.handle_physical_key(1, KEY_SPACE, 0, &mut io);

        io.emitted.clear();
        router.handle_agent_command(
            AgentCommand::ExecuteReplace {
                hold_id: 1,
                backspaces: 6,
                replay: [KEY_G, KEY_H, KEY_B, KEY_D, KEY_T, KEY_N]
                    .into_iter()
                    .map(|evdev_code| ReplayStroke {
                        evdev_code,
                        shift: false,
                    })
                    .collect(),
                trigger_code: Some(KEY_SPACE),
                toggle_capslock: false,
            },
            &mut io,
        );

        let keys = io.emitted_keys();
        // First emitted event MUST release the held virtual KEY_N!
        assert_eq!(keys[0], (KEY_N, 0));

        // Verify the entire emitted key stream has ZERO duplicate down while already down
        // and ZERO duplicate up while already up!
        let mut simulated_kernel_pressed = HashSet::from([KEY_N]);
        let mut n_downs = 0usize;
        for (code, val) in keys {
            if val == 1 {
                assert!(
                    simulated_kernel_pressed.insert(code),
                    "kernel would drop duplicate key-down for code {code}!"
                );
                if code == KEY_N {
                    n_downs += 1;
                }
            } else if val == 0 {
                assert!(
                    simulated_kernel_pressed.remove(&code),
                    "spurious key-up emitted for non-pressed code {code}!"
                );
            }
        }
        assert_eq!(n_downs, 1, "replayed KEY_N down must be delivered cleanly");
        assert!(simulated_kernel_pressed.is_empty());
        assert!(router.virt_pressed.is_empty());
        assert!(!router.is_phys_pressed(KEY_N));
        assert!(!router.is_phys_pressed(KEY_SPACE));
    }

    #[test]
    fn rollover_n_released_after_execute_replace_emits_no_stray_up_and_leaves_clean_state() {
        let (mut router, mut io) = setup_router_with_policy(false);
        router.handle_physical_key(1, KEY_N, 1, &mut io);
        router.handle_physical_key(1, KEY_SPACE, 1, &mut io);

        // ExecuteReplace runs BEFORE user lifts fingers off N or Space!
        io.emitted.clear();
        router.handle_agent_command(
            AgentCommand::ExecuteReplace {
                hold_id: 1,
                backspaces: 1,
                replay: vec![ReplayStroke {
                    evdev_code: KEY_N,
                    shift: false,
                }],
                trigger_code: Some(KEY_SPACE),
                toggle_capslock: false,
            },
            &mut io,
        );
        assert_eq!(
            io.emitted_keys(),
            vec![
                (KEY_N, 0),
                (KEY_BACKSPACE, 1),
                (KEY_BACKSPACE, 0),
                (KEY_N, 1),
                (KEY_N, 0),
                (KEY_SPACE, 1),
                (KEY_SPACE, 0),
            ]
        );
        assert!(router.virt_pressed.is_empty());

        // Later physical releases of N and Space arrive -> must NOT emit stray up events!
        io.emitted.clear();
        router.handle_physical_key(1, KEY_N, 0, &mut io);
        router.handle_physical_key(1, KEY_SPACE, 0, &mut io);
        assert!(io.emitted_keys().is_empty());
        assert!(router.virt_pressed.is_empty());
        assert!(!router.is_phys_pressed(KEY_N));
        assert!(!router.is_phys_pressed(KEY_SPACE));
    }

    #[test]
    fn command_plus_eof_in_same_read_drops_held_enter_via_disconnect() {
        use rasklad_ipc::{write_frame, FrameReader, ReadFramesStatus};
        use std::io::Cursor;

        let (mut router, mut io) = setup_router_with_policy(true);
        router.handle_physical_key(1, KEY_ENTER, 1, &mut io);
        assert!(router.has_active_hold());

        // Encode `ReleasePass { emit_trigger: true }` followed immediately by EOF in one read!
        let mut wire = Vec::new();
        write_frame(
            &mut wire,
            &AgentCommand::ReleasePass {
                hold_id: 1,
                emit_trigger: true,
            },
        )
        .unwrap();
        let mut reader = FrameReader::new();
        let mut cmds = Vec::new();
        let status = reader
            .read_available::<_, AgentCommand>(&mut Cursor::new(wire), &mut cmds)
            .unwrap();
        assert!(matches!(status, ReadFramesStatus::Closed));
        assert_eq!(cmds.len(), 1);

        io.emitted.clear();
        router.handle_client_batch(cmds, true, &mut io);

        assert!(!router.has_active_hold());
        assert!(
            !io.emitted_keys()
                .iter()
                .any(|&(c, v)| c == KEY_ENTER && v == 1),
            "ReleasePass + EOF in same read MUST NOT emit held Enter!"
        );
    }

    #[test]
    fn short_replacement_rfr_aborts_on_click_after_first_backspace() {
        // `rfr` -> `как` + Space is only 28 raw uinput events (< 40 pace threshold!).
        // Simulate pointer click landing RIGHT AFTER Backspace #1!
        let (mut router, mut io) = setup_router_with_policy(false);
        for code in [KEY_R, KEY_F, KEY_R] {
            router.handle_physical_key(1, code, 1, &mut io);
            router.handle_physical_key(1, code, 0, &mut io);
        }
        router.handle_physical_key(1, KEY_SPACE, 1, &mut io);

        // Step 0 pre-output check & Backspace #1 check pass -> Backspace #1 emitted ->
        // check before Backspace #2 sees pointer click!
        io.nonblocking_aborts.push_back((false, false));
        io.nonblocking_aborts.push_back((false, false));
        io.nonblocking_aborts.push_back((true, true));
        io.emitted.clear();
        io.sent_events.clear();

        router.handle_agent_command(
            AgentCommand::ExecuteReplace {
                hold_id: 1,
                backspaces: 3,
                replay: vec![
                    ReplayStroke {
                        evdev_code: KEY_R,
                        shift: false,
                    },
                    ReplayStroke {
                        evdev_code: KEY_F,
                        shift: false,
                    },
                    ReplayStroke {
                        evdev_code: KEY_R,
                        shift: false,
                    },
                ],
                trigger_code: Some(KEY_SPACE),
                toggle_capslock: false,
            },
            &mut io,
        );

        let keys = io.emitted_keys();
        let bs_downs = keys
            .iter()
            .filter(|&&(c, v)| c == KEY_BACKSPACE && v == 1)
            .count();
        assert_eq!(
            bs_downs, 1,
            "must stop immediately after 1st Backspace on mid-word click"
        );
        assert!(
            !keys
                .iter()
                .any(|&(c, _)| c == KEY_R || c == KEY_F || c == KEY_SPACE),
            "must NOT emit replay letters or Space after mid-word click, got: {keys:?}"
        );
        assert_eq!(
            io.sent_events,
            vec![
                HelperEvent::ReplaceResult {
                    hold_id: 1,
                    applied: false,
                    outcome: Some(ReplaceOutcome::PartialOutput),
                    queue_aborted: false,
                },
                HelperEvent::PointerClick,
            ]
        );
    }

    #[test]
    fn hold_ctrl_shift_z_suppresses_z_and_executes_undo_cleanly() {
        let mut router = InputRouter::new();
        let mut io = MockIo::new();
        router.register_keyboard(1);
        router.handle_agent_command(
            AgentCommand::SetHoldPolicy {
                active: true,
                hold_space: true,
                hold_enter: false,
                hold_backspace_undo: true,
                manual_key_code: None,
                hold_ctrl_shift_space: false,
                hold_ctrl_shift_z: true,
                hold_double_shift: false,
            },
            &mut io,
        );

        router.handle_physical_key(1, KEY_LEFTCTRL, 1, &mut io);
        router.handle_physical_key(1, KEY_LEFTSHIFT, 1, &mut io);
        io.emitted.clear();
        io.sent_events.clear();

        router.handle_physical_key(1, KEY_Z, 1, &mut io);
        assert!(router.has_active_hold());
        assert!(
            io.emitted_keys().is_empty(),
            "Ctrl+Shift+Z must be held instead of leaking Redo into the application"
        );
        assert!(matches!(
            io.sent_events.as_slice(),
            [HelperEvent::KeyEvent {
                code: KEY_Z,
                value: 1,
                hold_id: Some(1),
                ctrl: true,
                shift: true,
                ..
            }]
        ));

        // Agent executes Undo replacement; router releases Ctrl+Shift, emits Backspaces + replay,
        // then restores Ctrl+Shift cleanly.
        io.sent_events.clear();
        router.handle_agent_command(
            AgentCommand::ExecuteReplace {
                hold_id: 1,
                backspaces: 2,
                replay: vec![ReplayStroke {
                    evdev_code: KEY_G,
                    shift: false,
                }],
                trigger_code: Some(KEY_SPACE),
                toggle_capslock: true,
            },
            &mut io,
        );

        let keys = io.emitted_keys();
        assert_eq!(keys[0], (KEY_LEFTCTRL, 0));
        assert_eq!(keys[1], (KEY_LEFTSHIFT, 0));
        assert!(keys.contains(&(KEY_CAPSLOCK, 1)));
        assert!(keys.contains(&(KEY_CAPSLOCK, 0)));
        assert!(router.capslock_led);
        assert_eq!(
            io.sent_events,
            vec![HelperEvent::ReplaceResult {
                hold_id: 1,
                applied: true,
                outcome: Some(ReplaceOutcome::Completed),
                queue_aborted: false,
            }]
        );
    }

    #[test]
    fn hold_double_shift_opens_hold_on_second_shift_up_without_sticking_or_spurious_down() {
        let mut router = InputRouter::new();
        let mut io = MockIo::new();
        router.register_keyboard(1);
        router.handle_agent_command(
            AgentCommand::SetHoldPolicy {
                active: true,
                hold_space: true,
                hold_enter: false,
                hold_backspace_undo: false,
                manual_key_code: None,
                hold_ctrl_shift_space: false,
                hold_ctrl_shift_z: false,
                hold_double_shift: true,
            },
            &mut io,
        );

        // Shift -> letter -> Shift MUST NOT arm double-shift.
        router.handle_physical_key(1, KEY_LEFTSHIFT, 1, &mut io);
        router.handle_physical_key(1, KEY_A, 1, &mut io);
        router.handle_physical_key(1, KEY_A, 0, &mut io);
        router.handle_physical_key(1, KEY_LEFTSHIFT, 0, &mut io);
        assert!(!router.has_active_hold());

        // First pure Shift tap.
        io.now += Duration::from_millis(50);
        router.handle_physical_key(1, KEY_LEFTSHIFT, 1, &mut io);
        router.handle_physical_key(1, KEY_LEFTSHIFT, 0, &mut io);
        assert!(!router.has_active_hold());
        assert!(router.virt_pressed.is_empty());

        // Second pure Shift tap within window -> Shift release forwarded immediately AND hold opens!
        io.now += Duration::from_millis(120);
        io.sent_events.clear();
        router.handle_physical_key(1, KEY_LEFTSHIFT, 1, &mut io);
        io.emitted.clear();
        io.sent_events.clear();
        router.handle_physical_key(1, KEY_LEFTSHIFT, 0, &mut io);

        assert_eq!(io.emitted_keys(), vec![(KEY_LEFTSHIFT, 0)]);
        assert!(router.virt_pressed.is_empty());
        assert!(router.has_active_hold());
        assert!(matches!(
            io.sent_events.as_slice(),
            [HelperEvent::KeyEvent {
                code: KEY_LEFTSHIFT,
                value: 0,
                hold_id: Some(1),
                ..
            }]
        ));

        // ReleasePass on a double-shift hold MUST NOT emit a phantom Shift key-down!
        io.emitted.clear();
        router.handle_agent_command(
            AgentCommand::ReleasePass {
                hold_id: 1,
                emit_trigger: true,
            },
            &mut io,
        );
        assert!(
            io.emitted_keys().is_empty(),
            "double-shift ReleasePass must not re-press Shift"
        );
        assert!(!router.has_active_hold());
    }
}
