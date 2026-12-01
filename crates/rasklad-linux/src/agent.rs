//! Unprivileged Linux user agent (`rasklad agent`):
//! - Bridges `rasklad-core::Engine`, active `DesktopBackend`, `rasklad-helper` socket (or unprivileged X11),
//!   AT-SPI2 password field guard, `ksni` tray, and the private local CLI/Waybar control socket.

use crate::atspi::AtspiMonitor;
use crate::backends::x11::X11Backend;
use crate::backends::{detect_backend, BackendEvent, DesktopBackend, WindowInfo};
use crate::tray::{TrayHandle, TrayState};
use rasklad_core::{
    AppProfile, Engine, EngineAction, FieldState, Layout, ModifierState, PhysicalKey, RaskladConfig,
};
use rasklad_ipc::{
    agent_control_socket_path, read_frame, write_frame, AgentCommand, AgentStatus, ControlRequest,
    ControlResponse, FrameReader, HelperEvent, HelperStatus, ReadFramesStatus, ReplayStroke,
    DEFAULT_HELPER_SOCKET,
};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

static SELECTION_BUSY: AtomicBool = AtomicBool::new(false);

fn spawn_convert_selection_async() {
    if SELECTION_BUSY
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    if thread::Builder::new()
        .name("rasklad-sel".into())
        .spawn(|| {
            let _ = crate::selection::convert_primary_selection_to_clipboard();
            SELECTION_BUSY.store(false, Ordering::Release);
        })
        .is_err()
    {
        SELECTION_BUSY.store(false, Ordering::Release);
    }
}

struct AgentWakePipe {
    read_fd: RawFd,
    write_fd: RawFd,
}

impl AgentWakePipe {
    fn new() -> Result<Self, String> {
        let mut fds = [0 as libc::c_int; 2];
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
        if rc != 0 {
            return Err(format!("pipe2 failed: {}", std::io::Error::last_os_error()));
        }
        Ok(Self {
            read_fd: fds[0],
            write_fd: fds[1],
        })
    }

    fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            let n = unsafe { libc::read(self.read_fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }
}

impl Drop for AgentWakePipe {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.read_fd);
            libc::close(self.write_fd);
        }
    }
}

pub struct AgentOptions {
    pub no_tray: bool,
    pub helper_socket: Option<String>,
}

struct PendingReplace {
    hold_id: u64,
    layout_before: Layout,
    should_arm_undo: bool,
}

pub fn run_agent(opts: AgentOptions) -> Result<(), String> {
    let config_path = RaskladConfig::default_path();
    let config = RaskladConfig::load_or_default(&config_path)
        .map_err(|e| format!("failed to load config {}: {e}", config_path.display()))?;
    let show_tray = config.show_tray && !opts.no_tray;

    let mut backend = detect_backend();
    let caps = backend.capabilities();
    let initial_layout = backend.current_layout().unwrap_or(Layout::En);

    let helper_sock = opts
        .helper_socket
        .unwrap_or_else(|| DEFAULT_HELPER_SOCKET.to_string());

    let (ctrl_tx, ctrl_rx) = mpsc::channel::<ControlRequest>();
    let status_shared = Arc::new(Mutex::new(AgentStatus {
        running: true,
        paused: !config.enabled,
        layout: initial_layout,
        backend: backend.name().into(),
        input_mode: "initializing".into(),
        profile: AppProfile::General,
        field_state: FieldState::Unknown,
        active_app: None,
        can_hold_enter: false,
        total_corrections: 0,
        degraded_reason: caps.degraded_reason.clone(),
        layout_source_id: None,
    }));

    let wake_pipe = Arc::new(AgentWakePipe::new()?);

    // Bind private control socket (refusing to clobber an already running agent!).
    spawn_control_server(
        Arc::clone(&status_shared),
        ctrl_tx.clone(),
        Arc::clone(&wake_pipe),
    )?;

    let tray = if show_tray {
        Some(TrayHandle::spawn(
            TrayState {
                paused: !config.enabled,
                layout: initial_layout,
                backend: backend.name().into(),
                active_app: None,
            },
            ctrl_tx,
        ))
    } else {
        None
    };

    if !Path::new(&helper_sock).exists() && backend.name() == "x11" {
        tracing::info!("helper socket absent on X11; starting unprivileged native X11 mode");
        let x11 = X11Backend::connect()?;
        return crate::x11_mode::run_unprivileged_x11_loop(
            config,
            x11,
            status_shared,
            ctrl_rx,
            |paused, layout, app| {
                if let Some(ref t) = tray {
                    t.update(paused, layout, app);
                }
            },
        );
    }

    run_helper_backed_loop(
        config,
        backend.as_mut(),
        &helper_sock,
        status_shared,
        ctrl_rx,
        &wake_pipe,
        tray.as_ref(),
    )
}

fn run_helper_backed_loop(
    config: RaskladConfig,
    backend: &mut dyn DesktopBackend,
    helper_sock: &str,
    status_shared: Arc<Mutex<AgentStatus>>,
    ctrl_rx: Receiver<ControlRequest>,
    wake_pipe: &AgentWakePipe,
    tray: Option<&TrayHandle>,
) -> Result<(), String> {
    let caps = backend.capabilities();
    let initial_layout = backend.current_layout().unwrap_or(Layout::En);
    let can_auto = caps.can_read_layout && caps.can_set_layout;
    let mut engine = Engine::new(config, initial_layout, can_auto);
    let atspi = AtspiMonitor::start();

    let mut active_app: Option<String> = None;
    let mut active_window_id: Option<String> = None;
    let mut proxy_name: Option<String> = None;
    let mut helper_stream: Option<UnixStream> = None;
    let mut helper_reader = FrameReader::new();
    let mut last_reconnect = Instant::now() - Duration::from_secs(10);
    let mut last_backend_poll = Instant::now() - Duration::from_secs(1);
    let mut last_policy_sent = (false, false, false, false, None::<u16>, false);
    let mut undo_armed = false;
    let mut pending_replace: Option<PendingReplace> = None;

    if let Some(win) = backend.active_window() {
        apply_window_focus(
            &mut engine,
            &win,
            &atspi,
            &mut active_app,
            &mut active_window_id,
        );
    }

    tracing::info!(
        backend = backend.name(),
        can_auto = can_auto,
        atspi = atspi.is_available(),
        helper = helper_sock,
        "rasklad agent loop started"
    );

    loop {
        // 1. Reconnect to rasklad-helper when needed.
        if helper_stream.is_none() && last_reconnect.elapsed() >= Duration::from_secs(1) {
            last_reconnect = Instant::now();
            match UnixStream::connect(helper_sock) {
                Ok(mut s) => {
                    let _ = s.set_nonblocking(true);
                    tracing::info!(socket = helper_sock, "connected to rasklad-helper");
                    let _ = send_helper_cmd(&mut s, &AgentCommand::RequestStatus);
                    helper_stream = Some(s);
                    helper_reader = FrameReader::new();
                    last_policy_sent = (false, false, false, false, None, false);
                }
                Err(e) => {
                    tracing::debug!(socket = helper_sock, err = %e, "waiting for rasklad-helper");
                }
            }
        }

        // 2. Process CLI / Tray control commands.
        while let Ok(req) = ctrl_rx.try_recv() {
            match req {
                ControlRequest::SetPaused { paused } => engine.set_paused(paused),
                ControlRequest::TogglePaused => engine.set_paused(!engine.is_paused()),
                ControlRequest::IgnoreWord { word, forever } => {
                    if forever {
                        engine.add_persistent_ignore(&word);
                        let _ = engine.config().save(&RaskladConfig::default_path());
                    } else {
                        engine.add_session_ignore(&word);
                    }
                }
                ControlRequest::IgnoreActiveApp => {
                    if let Some(ref app) = active_app {
                        let mut cfg = engine.config().clone();
                        if !cfg
                            .disabled_apps
                            .iter()
                            .any(|a| a.eq_ignore_ascii_case(app))
                        {
                            cfg.disabled_apps.push(app.clone());
                            let _ = cfg.save(&RaskladConfig::default_path());
                        }
                        engine.update_config(cfg, Some(app));
                        undo_armed = false;
                    }
                }
                ControlRequest::ReloadConfig => {
                    if let Ok(new_cfg) =
                        RaskladConfig::load_or_default(&RaskladConfig::default_path())
                    {
                        engine.update_config(new_cfg, active_app.as_deref());
                        undo_armed = false;
                    }
                }
                ControlRequest::ConvertSelection => {
                    spawn_convert_selection_async();
                }
                ControlRequest::Shutdown => return Ok(()),
                ControlRequest::GetStatus => {}
            }
        }

        // 3. Drain compositor layout/focus events immediately when signaled (or every 25 ms
        // for polling-only backends) and sync AT-SPI2 field state / async tray / status.
        let backend_has_fd = backend.event_fd().is_some();
        if backend_has_fd || last_backend_poll.elapsed() >= Duration::from_millis(25) {
            for ev in backend.poll_events() {
                match ev {
                    BackendEvent::LayoutChanged(l) => engine.set_layout(l, true),
                    BackendEvent::FocusChanged(win) => {
                        apply_window_focus(
                            &mut engine,
                            &win,
                            &atspi,
                            &mut active_app,
                            &mut active_window_id,
                        );
                        undo_armed = false;
                    }
                }
            }
            if atspi.is_available() {
                let fs = atspi.current_field_state();
                if fs == FieldState::Password {
                    engine.set_field_state(FieldState::Password);
                } else if fs == FieldState::EditableNormal
                    && engine.field_state() != FieldState::Password
                {
                    engine.set_field_state(FieldState::EditableNormal);
                } else if fs == FieldState::Unknown && engine.field_state() != FieldState::Password
                {
                    engine.set_field_state(FieldState::Unknown);
                }
            }
            update_status(
                &status_shared,
                &engine,
                backend,
                helper_stream.is_some(),
                &active_app,
                active_window_id.is_some(),
            );
            if let Some(t) = tray {
                t.update(engine.is_paused(), engine.layout(), active_app.clone());
            }
            last_backend_poll = Instant::now();
        }

        // 4. Sync helper hold policy (only hold Enter when focus window_id is reliably verifiable!).
        let can_hold_enter_now = can_auto && active_window_id.is_some();
        let desired_policy = compute_hold_policy(&engine, can_auto, can_hold_enter_now, undo_armed);
        if desired_policy != last_policy_sent {
            if let Some(ref mut stream) = helper_stream {
                let cmd = AgentCommand::SetHoldPolicy {
                    active: desired_policy.0,
                    hold_space: desired_policy.1,
                    hold_enter: desired_policy.2,
                    hold_backspace_undo: desired_policy.3,
                    manual_key_code: desired_policy.4,
                    hold_ctrl_shift_space: desired_policy.5,
                };
                if send_helper_cmd(stream, &cmd).is_ok() {
                    last_policy_sent = desired_policy;
                } else {
                    helper_stream = None;
                }
            }
        }

        // 5. Read complete frames from helper via stateful FrameReader (never tears across WouldBlock!).
        let mut disconnect = false;
        let mut pending_events = Vec::new();
        if let Some(ref mut stream) = helper_stream {
            match helper_reader.read_available::<_, HelperEvent>(stream, &mut pending_events) {
                Ok(ReadFramesStatus::Open) => {}
                Ok(ReadFramesStatus::Closed) => disconnect = true,
                Err(e) => {
                    tracing::warn!("helper IPC framing error: {e}");
                    disconnect = true;
                }
            }
        }
        if disconnect {
            helper_stream = None;
            engine.clear_all_buffers();
            undo_armed = false;
            pending_replace = None;
        }

        for ev in pending_events {
            match ev {
                HelperEvent::Status(HelperStatus { proxy_name: pn, .. }) => {
                    proxy_name = Some(pn);
                    // Sync Engine layout directly against our newly registered proxy keyboard!
                    if let Some(l) = backend.current_layout() {
                        engine.set_layout(l, false);
                    }
                }
                HelperEvent::ReplaceResult { hold_id, applied } => {
                    if let Some(pr) = pending_replace.take() {
                        if pr.hold_id == hold_id {
                            if applied {
                                undo_armed = pr.should_arm_undo;
                            } else {
                                // Helper rejected an expired/aborted hold -> roll back Engine state so Undo NEVER fires!
                                engine.rollback_unconfirmed_replacement(pr.layout_before);
                                undo_armed = false;
                            }
                        }
                    }
                }
                HelperEvent::PointerClick => {
                    engine.on_pointer_or_external_reset();
                    atspi.mark_unknown();
                    undo_armed = false;
                }
                HelperEvent::SynDroppedResync => {
                    engine.clear_all_buffers();
                    undo_armed = false;
                }
                HelperEvent::SessionState { active, locked } => {
                    if !active || locked {
                        engine.clear_all_buffers();
                        undo_armed = false;
                    }
                }
                HelperEvent::PanicReleased => {
                    tracing::warn!("helper panic chord triggered; pausing agent");
                    engine.set_paused(true);
                    undo_armed = false;
                }
                HelperEvent::Pong => {}
                HelperEvent::KeyEvent {
                    code,
                    value,
                    hold_id,
                    shift,
                    ctrl,
                    alt,
                    meta,
                    capslock,
                } => {
                    if value == 2 {
                        // Do NOT mutate buffer on key-repeat `value == 2`: compositor repeat rate
                        // may diverge from physical evdev repeat rate, risking off-by-N Backspace!
                        engine.clear_all_buffers();
                        undo_armed = false;
                        continue;
                    }
                    let now = Instant::now();
                    let key = PhysicalKey::from_evdev(code);
                    let mods = ModifierState {
                        shift,
                        ctrl,
                        alt,
                        meta,
                        capslock,
                    };
                    let layout_before = engine.layout();
                    let action = if value == 1 {
                        engine.on_key_down(key, mods, now)
                    } else {
                        engine.on_key_up(key, now)
                    };

                    if let Some(hid) = hold_id {
                        let (cmd, next_pending, run_convert_sel) = execute_held_action(
                            hid,
                            key,
                            layout_before,
                            action,
                            backend,
                            &mut engine,
                            proxy_name.as_deref(),
                            &active_window_id,
                            &mut undo_armed,
                        );
                        pending_replace = next_pending;
                        let mut sent_ok = false;
                        if let Some(ref mut stream) = helper_stream {
                            if send_helper_cmd(stream, &cmd).is_ok() {
                                sent_ok = true;
                            } else {
                                helper_stream = None;
                            }
                        }
                        // Run clipboard selection conversion ONLY after helper accepted ReleasePass,
                        // and off the main loop so subsequent hotkeys never hit the 250 ms watchdog!
                        if run_convert_sel && sent_ok {
                            spawn_convert_selection_async();
                        }
                    } else {
                        match action {
                            EngineAction::Pass => {}
                            EngineAction::ConvertSelection => {
                                spawn_convert_selection_async();
                            }
                            EngineAction::Replace(_) => {
                                engine.rollback_unconfirmed_replacement(layout_before);
                                undo_armed = false;
                            }
                            EngineAction::Undo(_) => {
                                engine.rollback_unconfirmed_undo(layout_before, false);
                                undo_armed = false;
                            }
                        }
                    }
                }
            }
        }

        // 5b. Immediately push any HoldPolicy change triggered by events above (e.g. `ReplaceResult`
        // arming `hold_backspace_undo`) BEFORE sleeping in `poll()` so immediate Backspace never races!
        let can_hold_enter_after = can_auto && active_window_id.is_some();
        let policy_after = compute_hold_policy(&engine, can_auto, can_hold_enter_after, undo_armed);
        if policy_after != last_policy_sent {
            if let Some(ref mut stream) = helper_stream {
                let cmd = AgentCommand::SetHoldPolicy {
                    active: policy_after.0,
                    hold_space: policy_after.1,
                    hold_enter: policy_after.2,
                    hold_backspace_undo: policy_after.3,
                    manual_key_code: policy_after.4,
                    hold_ctrl_shift_space: policy_after.5,
                };
                if send_helper_cmd(stream, &cmd).is_ok() {
                    last_policy_sent = policy_after;
                } else {
                    helper_stream = None;
                }
            }
        }

        // Event-driven `poll()` wakeup (<0.1 ms latency on keystrokes, Hyprland events, and CLI!)
        let mut pfds = [libc::pollfd {
            fd: -1,
            events: 0,
            revents: 0,
        }; 3];
        let mut nfds = 0usize;
        pfds[nfds] = libc::pollfd {
            fd: wake_pipe.read_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let wake_idx = nfds;
        nfds += 1;
        if let Some(ref stream) = helper_stream {
            pfds[nfds] = libc::pollfd {
                fd: stream.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            nfds += 1;
        }
        if let Some(ev_fd) = backend.event_fd() {
            pfds[nfds] = libc::pollfd {
                fd: ev_fd,
                events: libc::POLLIN,
                revents: 0,
            };
            nfds += 1;
        }
        let poll_timeout_ms = if helper_stream.is_some() && backend.event_fd().is_some() {
            50
        } else {
            25
        };
        let _ = unsafe { libc::poll(pfds.as_mut_ptr(), nfds as libc::nfds_t, poll_timeout_ms) };
        if (pfds[wake_idx].revents & libc::POLLIN) != 0 {
            wake_pipe.drain();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_held_action(
    hold_id: u64,
    trigger_key: PhysicalKey,
    layout_before: Layout,
    action: EngineAction,
    backend: &mut dyn DesktopBackend,
    engine: &mut Engine,
    proxy_name: Option<&str>,
    expected_window_id: &Option<String>,
    undo_armed: &mut bool,
) -> (AgentCommand, Option<PendingReplace>, bool) {
    // Helper closure: verify window focus has NOT changed since trigger!
    let focus_still_matches = |backend: &mut dyn DesktopBackend| -> bool {
        let Some(expected) = expected_window_id.as_ref() else {
            return trigger_key != PhysicalKey::Enter;
        };
        backend.active_window().and_then(|w| w.window_id).as_ref() == Some(expected)
    };

    match action {
        EngineAction::Pass => {
            *undo_armed = false;
            // Even on Pass: if focus already changed while Enter was held, NEVER emit delayed Enter into new window!
            if trigger_key == PhysicalKey::Enter && !focus_still_matches(backend) {
                return (AgentCommand::AbortDropTrigger { hold_id }, None, false);
            }
            (
                AgentCommand::ReleasePass {
                    hold_id,
                    emit_trigger: true,
                },
                None,
                false,
            )
        }
        EngineAction::ConvertSelection => {
            *undo_armed = false;
            (
                AgentCommand::ReleasePass {
                    hold_id,
                    emit_trigger: false,
                },
                None,
                true,
            )
        }
        EngineAction::Replace(plan) => {
            let caps = backend.capabilities();
            if plan.switch_layout {
                if !caps.can_set_layout {
                    engine.rollback_unconfirmed_replacement(layout_before);
                    *undo_armed = false;
                    return (
                        AgentCommand::ReleasePass {
                            hold_id,
                            emit_trigger: !plan.is_manual && trigger_key != PhysicalKey::Enter,
                        },
                        None,
                        false,
                    );
                }
                match backend.set_layout(plan.target_layout, proxy_name) {
                    Ok(true) => {}
                    _ => {
                        engine.rollback_unconfirmed_replacement(layout_before);
                        *undo_armed = false;
                        if trigger_key == PhysicalKey::Enter && !focus_still_matches(backend) {
                            return (AgentCommand::AbortDropTrigger { hold_id }, None, false);
                        }
                        return (
                            AgentCommand::ReleasePass {
                                hold_id,
                                emit_trigger: !plan.is_manual,
                            },
                            None,
                            false,
                        );
                    }
                }
            }

            // Re-verify focus BEFORE emitting first Backspace or delayed Enter!
            if !focus_still_matches(backend) {
                if plan.switch_layout {
                    let _ = backend.set_layout(layout_before, proxy_name);
                }
                engine.rollback_unconfirmed_replacement(layout_before);
                *undo_armed = false;
                return (AgentCommand::AbortDropTrigger { hold_id }, None, false);
            }

            let replay: Vec<ReplayStroke> = plan
                .replacement_strokes
                .iter()
                .filter_map(|s| {
                    s.key.to_evdev().map(|evdev_code| ReplayStroke {
                        evdev_code,
                        shift: s.shift,
                    })
                })
                .collect();

            // Do NOT arm Undo until helper confirms `ReplaceResult { hold_id, applied: true }`!
            let should_arm_undo = plan.trigger == Some(PhysicalKey::Space) && !plan.is_manual;
            let pending = PendingReplace {
                hold_id,
                layout_before,
                should_arm_undo,
            };
            (
                AgentCommand::ExecuteReplace {
                    hold_id,
                    backspaces: plan.backspaces,
                    replay,
                    trigger_code: plan.trigger.and_then(|k| k.to_evdev()),
                    toggle_capslock: plan.toggle_capslock,
                },
                Some(pending),
                false,
            )
        }
        EngineAction::Undo(plan) => {
            *undo_armed = false;
            if !focus_still_matches(backend) {
                engine.rollback_unconfirmed_undo(layout_before, false);
                return (AgentCommand::AbortDropTrigger { hold_id }, None, false);
            }
            if !matches!(backend.set_layout(plan.target_layout, proxy_name), Ok(true)) {
                engine.rollback_unconfirmed_undo(layout_before, false);
                return (AgentCommand::AbortDropTrigger { hold_id }, None, false);
            }
            // Re-verify focus AFTER `set_layout` before sending any Backspace into the window!
            if !focus_still_matches(backend) {
                let _ = backend.set_layout(layout_before, proxy_name);
                engine.rollback_unconfirmed_undo(layout_before, false);
                return (AgentCommand::AbortDropTrigger { hold_id }, None, false);
            }
            let replay: Vec<ReplayStroke> = plan
                .restore_strokes
                .iter()
                .filter_map(|s| {
                    s.key.to_evdev().map(|evdev_code| ReplayStroke {
                        evdev_code,
                        shift: s.shift,
                    })
                })
                .collect();
            if let Some(ref w) = plan.persist_ignore_word {
                let _ = engine.config().save(&RaskladConfig::default_path());
                tracing::info!(
                    word_len = w.len(),
                    "persisted ignore word after repeated Undo"
                );
            }
            (
                AgentCommand::ExecuteReplace {
                    hold_id,
                    backspaces: plan.backspaces,
                    replay,
                    trigger_code: plan.trigger.and_then(|k| k.to_evdev()),
                    toggle_capslock: plan.toggle_capslock,
                },
                None,
                false,
            )
        }
    }
}

fn compute_hold_policy(
    engine: &Engine,
    can_auto: bool,
    can_hold_enter: bool,
    undo_armed: bool,
) -> (bool, bool, bool, bool, Option<u16>, bool) {
    if engine.is_paused()
        || engine.profile() == AppProfile::Disabled
        || engine.field_state() == FieldState::Password
        || (engine.config().strict_password_guard && engine.field_state() == FieldState::Unknown)
    {
        return (false, false, false, false, None, false);
    }
    let cfg = engine.config();
    let hold_space = can_auto
        && cfg.trigger_on_space
        && matches!(
            engine.profile(),
            AppProfile::General | AppProfile::ChatBrowser
        );
    let hold_enter = can_hold_enter
        && cfg.trigger_on_enter_in_chats
        && engine.profile() == AppProfile::ChatBrowser;
    let hold_backspace_undo = cfg.undo_on_immediate_backspace && undo_armed;
    let manual_key = match cfg.manual_hotkey.as_str() {
        "pause" => Some(119),
        _ => None,
    };
    let hold_ctrl_shift_space = cfg.manual_hotkey == "ctrl_shift_space";
    (
        hold_space
            || hold_enter
            || hold_backspace_undo
            || manual_key.is_some()
            || hold_ctrl_shift_space,
        hold_space,
        hold_enter,
        hold_backspace_undo,
        manual_key,
        hold_ctrl_shift_space,
    )
}

fn apply_window_focus(
    engine: &mut Engine,
    win: &WindowInfo,
    atspi: &AtspiMonitor,
    active_app: &mut Option<String>,
    active_window_id: &mut Option<String>,
) {
    *active_app = win.app_id.clone();
    *active_window_id = win.window_id.clone();
    let field = match win.is_password_hint {
        Some(true) => FieldState::Password,
        _ => {
            if atspi.is_available() {
                atspi.current_field_state()
            } else {
                FieldState::Unknown
            }
        }
    };
    engine.set_focus(win.app_id.as_deref(), field);
}

fn send_helper_cmd(
    stream: &mut UnixStream,
    cmd: &AgentCommand,
) -> Result<(), rasklad_ipc::IpcError> {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_write_timeout(Some(Duration::from_millis(50)));
    let res = write_frame(stream, cmd);
    let _ = stream.set_nonblocking(true);
    res
}

fn update_status(
    shared: &Arc<Mutex<AgentStatus>>,
    engine: &Engine,
    backend: &dyn DesktopBackend,
    helper_connected: bool,
    active_app: &Option<String>,
    has_window_id: bool,
) {
    if let Ok(mut s) = shared.lock() {
        let caps = backend.capabilities();
        s.running = true;
        s.paused = engine.is_paused();
        s.layout = engine.layout();
        s.backend = backend.name().into();
        s.input_mode = if helper_connected {
            "evdev-helper".into()
        } else {
            "disconnected-from-helper".into()
        };
        s.profile = engine.profile();
        s.field_state = engine.field_state();
        s.active_app = active_app.clone();
        s.can_hold_enter = helper_connected && caps.can_set_layout && has_window_id;
        s.total_corrections = engine.total_corrections();
        s.degraded_reason = if !helper_connected {
            Some("rasklad-helper.service is not running or socket unavailable".into())
        } else {
            caps.degraded_reason
        };
    }
}

fn spawn_control_server(
    status: Arc<Mutex<AgentStatus>>,
    tx: Sender<ControlRequest>,
    wake_pipe: Arc<AgentWakePipe>,
) -> Result<(), String> {
    let sock_path = agent_control_socket_path();
    let my_uid = unsafe { libc::geteuid() };

    if let Some(parent) = sock_path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        let meta = fs::metadata(parent).map_err(|e| e.to_string())?;
        if meta.uid() != my_uid {
            return Err(format!(
                "refusing to use control socket dir {} owned by uid {} (expected {my_uid})",
                parent.display(),
                meta.uid()
            ));
        }
    }

    // Refuse to clobber a LIVE running rasklad agent! Only unlink a confirmed stale socket.
    if sock_path.exists() {
        if UnixStream::connect(&sock_path).is_ok() {
            return Err(format!(
                "another rasklad agent is already running on {}",
                sock_path.display()
            ));
        }
        let _ = fs::remove_file(&sock_path);
    }

    let listener = UnixListener::bind(&sock_path).map_err(|e| {
        format!(
            "failed to bind agent control socket {}: {e}",
            sock_path.display()
        )
    })?;
    let _ = fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600));

    thread::Builder::new()
        .name("rasklad-ctl".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                // Verify peer UID matches our own user.
                if crate::helper::auth::peer_credentials(&stream)
                    .map(|c| c.uid != my_uid)
                    .unwrap_or(true)
                {
                    continue;
                }
                let mut stream = stream;
                let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
                if let Ok(Some(req)) = read_frame::<_, ControlRequest>(&mut stream) {
                    let resp = match req {
                        ControlRequest::GetStatus => {
                            let snap = status.lock().unwrap().clone();
                            ControlResponse::Status(snap)
                        }
                        other => {
                            let msg = format!("queued {other:?}");
                            let _ = tx.send(other);
                            let b: u8 = 1;
                            unsafe {
                                let _ =
                                    libc::write(wake_pipe.write_fd, (&b as *const u8).cast(), 1);
                            }
                            ControlResponse::Ok { message: msg }
                        }
                    };
                    let _ = write_frame(&mut stream, &resp);
                }
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Send one control request from CLI/Waybar to the running `rasklad agent`, verifying socket owner UID.
pub fn send_control_request(req: &ControlRequest) -> Result<ControlResponse, String> {
    let sock_path = agent_control_socket_path();
    let my_uid = unsafe { libc::geteuid() };
    let meta = fs::metadata(&sock_path).map_err(|e| {
        format!(
            "cannot access running rasklad agent ({}): {e}",
            sock_path.display()
        )
    })?;
    if meta.uid() != my_uid {
        return Err(format!(
            "refusing to connect to {} owned by uid {} (expected {my_uid})",
            sock_path.display(),
            meta.uid()
        ));
    }

    let mut stream = UnixStream::connect(&sock_path).map_err(|e| {
        format!(
            "cannot connect to running rasklad agent ({}): {e}",
            sock_path.display()
        )
    })?;
    stream
        .set_read_timeout(Some(Duration::from_millis(500)))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(Duration::from_millis(500)))
        .map_err(|e| e.to_string())?;
    write_frame(&mut stream, req).map_err(|e| e.to_string())?;
    read_frame::<_, ControlResponse>(&mut stream)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "empty response from rasklad agent".into())
}
