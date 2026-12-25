//! Unprivileged Linux user agent (`rasklad agent`):
//! - Bridges `rasklad-core::Engine`, active `DesktopBackend`, `rasklad-helper` socket (or unprivileged X11),
//!   AT-SPI2 password field guard, `ksni` tray, and the private local CLI/Waybar control socket.

use crate::atspi::AtspiMonitor;
use crate::backends::x11::X11Backend;
use crate::backends::{detect_backend, BackendEvent, DesktopBackend, WindowInfo};
use crate::tray::{TrayHandle, TrayState};
use rasklad_core::{
    load_undo_once_words, save_undo_once_words, AppProfile, Engine, EngineAction, FieldState,
    Layout, ModifierState, PhysicalKey, RaskladConfig, UndoLearnOutcome,
};
use rasklad_ipc::{
    agent_control_socket_path, read_frame, write_frame, AgentCommand, AgentStatus, ControlRequest,
    ControlResponse, FrameReader, HelperEvent, HelperStatus, ReadFramesStatus, ReplaceOutcome,
    ReplayStroke, DEFAULT_HELPER_SOCKET,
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum PendingHelperOp {
    Replace {
        hold_id: u64,
        layout_before: Layout,
        switched_layout: bool,
        expected_window_id: Option<String>,
        should_arm_undo: bool,
    },
    Undo {
        hold_id: u64,
        layout_before: Layout,
        switched_layout: bool,
        expected_window_id: Option<String>,
        learn_word: Option<String>,
    },
}

impl PendingHelperOp {
    fn hold_id(&self) -> u64 {
        match *self {
            Self::Replace { hold_id, .. } | Self::Undo { hold_id, .. } => hold_id,
        }
    }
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
    let config_path = RaskladConfig::default_path();
    let undo_state_path = RaskladConfig::undo_state_path_for(&config_path);
    let mut engine = Engine::new(config, initial_layout, can_auto);
    engine.set_defer_undo_learning(true);
    if engine.config().auto_learn_on_undo {
        engine.seed_prior_undo_words(load_undo_once_words(&undo_state_path));
    }
    let atspi = AtspiMonitor::start();

    let mut active_app: Option<String> = None;
    let mut active_window_id: Option<String> = None;
    let mut window_password_hint = false;
    let mut proxy_name: Option<String> = None;
    let mut helper_stream: Option<UnixStream> = None;
    let mut helper_reader = FrameReader::new();
    let mut last_reconnect = Instant::now() - Duration::from_secs(10);
    let mut last_backend_poll = Instant::now() - Duration::from_secs(1);
    let mut last_policy_sent = DesiredHoldPolicy::default();
    let mut undo_armed = false;
    let mut pending_op: Option<PendingHelperOp> = None;

    if let Some(win) = backend.active_window() {
        apply_window_focus(
            &mut engine,
            &win,
            &atspi,
            &mut active_app,
            &mut active_window_id,
            &mut window_password_hint,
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
                    last_policy_sent = DesiredHoldPolicy::default();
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
                    if let Ok(new_cfg) = RaskladConfig::load_or_default(&config_path) {
                        let learn = new_cfg.auto_learn_on_undo;
                        engine.update_config(new_cfg, active_app.as_deref());
                        if learn {
                            engine.seed_prior_undo_words(load_undo_once_words(&undo_state_path));
                        }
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
                            &mut window_password_hint,
                        );
                        undo_armed = false;
                    }
                }
            }
            if window_password_hint || atspi.is_available() {
                let next_fs = resolve_linux_field_state(
                    window_password_hint,
                    atspi.is_available().then(|| atspi.current_field_state()),
                );
                engine.set_field_state(next_fs);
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
        let mut disconnect = false;
        let can_hold_enter_now = can_auto && active_window_id.is_some();
        let desired_policy = compute_hold_policy(&engine, can_auto, can_hold_enter_now, undo_armed);
        if desired_policy != last_policy_sent {
            if let Some(ref mut stream) = helper_stream {
                let cmd = desired_policy.to_command();
                if send_helper_cmd(stream, &cmd).is_ok() {
                    last_policy_sent = desired_policy;
                } else {
                    // Do NOT drop `helper_stream` yet: Step 5 below drains any already-buffered
                    // `ReplaceResult::Completed` before finalizing disconnect!
                    disconnect = true;
                }
            }
        }

        // 5. Read complete frames from helper via stateful FrameReader (never tears across WouldBlock!).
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
            // Detach the closed socket immediately so events processed below cannot write to it,
            // but process ALL already-decoded frames (e.g. `ReplaceResult::Completed`) BEFORE
            // rolling back any remaining unconfirmed `pending_op` on disconnect!
            helper_stream = None;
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
                HelperEvent::ReplaceResult {
                    hold_id,
                    applied,
                    outcome,
                    queue_aborted,
                } => {
                    dispatch_replace_result(
                        &mut pending_op,
                        hold_id,
                        applied,
                        outcome,
                        queue_aborted,
                        &mut engine,
                        backend,
                        proxy_name.as_deref(),
                        &mut undo_armed,
                        &config_path,
                        &undo_state_path,
                    );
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
                        let mut sent_ok = false;
                        if let Some(ref mut stream) = helper_stream {
                            if send_helper_cmd(stream, &cmd).is_ok() {
                                sent_ok = true;
                            } else {
                                disconnect = true;
                            }
                        }
                        if disconnect {
                            // Drain any already-buffered `ReplaceResult` from the closing socket
                            // before detaching `helper_stream`!
                            if let Some(mut dead_stream) = helper_stream.take() {
                                drain_buffered_replace_results(
                                    &mut dead_stream,
                                    &mut helper_reader,
                                    &mut pending_op,
                                    &mut engine,
                                    backend,
                                    proxy_name.as_deref(),
                                    &mut undo_armed,
                                    &config_path,
                                    &undo_state_path,
                                );
                            }
                        }
                        if sent_ok {
                            pending_op = next_pending;
                        } else if let Some(op) = next_pending {
                            apply_replace_result(
                                op,
                                ReplaceOutcome::AbortedBeforeOutput,
                                false,
                                &mut engine,
                                backend,
                                proxy_name.as_deref(),
                                &mut undo_armed,
                                &config_path,
                                &undo_state_path,
                            );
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

        if disconnect {
            finalize_helper_disconnect(&mut pending_op, &mut engine, &mut undo_armed);
        }

        // 5b. Immediately push any HoldPolicy change triggered by events above (e.g. `ReplaceResult`
        // arming `hold_backspace_undo`) BEFORE sleeping in `poll()` so immediate Backspace never races!
        let can_hold_enter_after = can_auto && active_window_id.is_some();
        let policy_after = compute_hold_policy(&engine, can_auto, can_hold_enter_after, undo_armed);
        if policy_after != last_policy_sent {
            if let Some(ref mut stream) = helper_stream {
                let cmd = policy_after.to_command();
                if send_helper_cmd(stream, &cmd).is_ok() {
                    last_policy_sent = policy_after;
                } else if let Some(mut dead_stream) = helper_stream.take() {
                    drain_buffered_replace_results(
                        &mut dead_stream,
                        &mut helper_reader,
                        &mut pending_op,
                        &mut engine,
                        backend,
                        proxy_name.as_deref(),
                        &mut undo_armed,
                        &config_path,
                        &undo_state_path,
                    );
                    finalize_helper_disconnect(&mut pending_op, &mut engine, &mut undo_armed);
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
fn dispatch_replace_result(
    pending_op: &mut Option<PendingHelperOp>,
    hold_id: u64,
    applied: bool,
    outcome: Option<ReplaceOutcome>,
    queue_aborted: bool,
    engine: &mut Engine,
    backend: &mut dyn DesktopBackend,
    proxy_name: Option<&str>,
    undo_armed: &mut bool,
    config_path: &Path,
    undo_state_path: &Path,
) {
    let eff_outcome = ReplaceOutcome::from_wire(applied, outcome);
    if let Some(op) = pending_op.take() {
        if op.hold_id() == hold_id {
            apply_replace_result(
                op,
                eff_outcome,
                queue_aborted,
                engine,
                backend,
                proxy_name,
                undo_armed,
                config_path,
                undo_state_path,
            );
        } else {
            *pending_op = Some(op);
        }
    }
}

/// Drain any remaining `HelperEvent::ReplaceResult` frames already buffered in `stream`
/// (e.g. after a write failed because helper sent `ReplaceResult::Completed` and closed the
/// socket) BEFORE calling `finalize_helper_disconnect`.
#[allow(clippy::too_many_arguments)]
fn drain_buffered_replace_results(
    stream: &mut UnixStream,
    reader: &mut FrameReader,
    pending_op: &mut Option<PendingHelperOp>,
    engine: &mut Engine,
    backend: &mut dyn DesktopBackend,
    proxy_name: Option<&str>,
    undo_armed: &mut bool,
    config_path: &Path,
    undo_state_path: &Path,
) {
    let _ = stream.set_nonblocking(true);
    let mut buffered = Vec::new();
    let _ = reader.read_available::<_, HelperEvent>(stream, &mut buffered);
    for ev in buffered {
        if let HelperEvent::ReplaceResult {
            hold_id,
            applied,
            outcome,
            queue_aborted,
        } = ev
        {
            dispatch_replace_result(
                pending_op,
                hold_id,
                applied,
                outcome,
                queue_aborted,
                engine,
                backend,
                proxy_name,
                undo_armed,
                config_path,
                undo_state_path,
            );
        }
    }
}

/// Finalize helper disconnect strictly AFTER all already-read `HelperEvent`s from the same read
/// batch have been dispatched: only rolls back a `pending_op` that truly never received a
/// `ReplaceResult`.
fn finalize_helper_disconnect(
    pending_op: &mut Option<PendingHelperOp>,
    engine: &mut Engine,
    undo_armed: &mut bool,
) {
    if let Some(op) = pending_op.take() {
        match op {
            PendingHelperOp::Replace { layout_before, .. } => {
                engine.rollback_unconfirmed_replacement(layout_before);
            }
            PendingHelperOp::Undo { layout_before, .. } => {
                engine.rollback_unconfirmed_undo(layout_before, false);
            }
        }
    }
    engine.clear_all_buffers();
    *undo_armed = false;
}

#[allow(clippy::too_many_arguments)]
fn apply_replace_result(
    op: PendingHelperOp,
    outcome: ReplaceOutcome,
    queue_aborted: bool,
    engine: &mut Engine,
    backend: &mut dyn DesktopBackend,
    proxy_name: Option<&str>,
    undo_armed: &mut bool,
    config_path: &Path,
    undo_state_path: &Path,
) {
    let focus_matches = |backend: &mut dyn DesktopBackend, expected: &Option<String>| -> bool {
        let Some(exp) = expected.as_ref() else {
            return true;
        };
        backend.active_window().and_then(|w| w.window_id).as_ref() == Some(exp)
    };

    match op {
        PendingHelperOp::Replace {
            layout_before,
            switched_layout,
            expected_window_id,
            should_arm_undo,
            ..
        } => match outcome {
            ReplaceOutcome::Completed => {
                // Word and trigger were emitted! Even if post-trigger queued-tail replay saw a
                // pointer click / abort (`queue_aborted == true`), NEVER roll back layout or
                // replacement count; simply avoid arming Undo when the tail aborted.
                *undo_armed = should_arm_undo && !queue_aborted;
            }
            ReplaceOutcome::AbortedBeforeOutput => {
                if switched_layout && focus_matches(backend, &expected_window_id) {
                    let _ = backend.set_layout(layout_before, proxy_name);
                }
                engine.rollback_unconfirmed_replacement(layout_before);
                if let Some(real_layout) = backend.current_layout() {
                    engine.set_layout(real_layout, false);
                }
                *undo_armed = false;
            }
            ReplaceOutcome::PartialOutput => {
                // At least one Backspace/stroke was emitted: never arm Undo, keep OS layout
                // synchronized rather than blindly rolling back to `layout_before`.
                let actual_layout = backend.current_layout().unwrap_or_else(|| engine.layout());
                engine.abort_partial_replacement(actual_layout);
                *undo_armed = false;
            }
        },
        PendingHelperOp::Undo {
            layout_before,
            switched_layout,
            expected_window_id,
            learn_word,
            ..
        } => {
            *undo_armed = false;
            match outcome {
                ReplaceOutcome::Completed => match engine
                    .confirm_undo_learning(learn_word.as_deref())
                {
                    UndoLearnOutcome::None => {}
                    UndoLearnOutcome::SessionIgnored(_) => {
                        let _ = save_undo_once_words(undo_state_path, &engine.undo_once_words());
                    }
                    UndoLearnOutcome::PromotedToPersistent(ref w) => {
                        match engine.config().save(config_path) {
                            Ok(()) => {
                                let _ = save_undo_once_words(
                                    undo_state_path,
                                    &engine.undo_once_words(),
                                );
                                tracing::info!(
                                    word_len = w.len(),
                                    "persisted ignore word after repeated confirmed Undo"
                                );
                            }
                            Err(e) => {
                                engine.keep_word_in_undo_once(w);
                                tracing::warn!(
                                    path = %config_path.display(),
                                    err = %e,
                                    "failed to save config.toml after repeated Undo; keeping word in undo_state.toml"
                                );
                            }
                        }
                    }
                },
                ReplaceOutcome::AbortedBeforeOutput => {
                    if switched_layout && focus_matches(backend, &expected_window_id) {
                        let _ = backend.set_layout(layout_before, proxy_name);
                    }
                    engine.rollback_unconfirmed_undo(layout_before, false);
                    if let Some(real_layout) = backend.current_layout() {
                        engine.set_layout(real_layout, false);
                    }
                }
                ReplaceOutcome::PartialOutput => {
                    let actual_layout = backend.current_layout().unwrap_or_else(|| engine.layout());
                    engine.rollback_unconfirmed_undo(actual_layout, false);
                }
            }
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
) -> (AgentCommand, Option<PendingHelperOp>, bool) {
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
                    emit_trigger: !matches!(
                        trigger_key,
                        PhysicalKey::LeftShift | PhysicalKey::RightShift
                    ),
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

            // Do NOT arm Undo until helper confirms `ReplaceResult { hold_id, outcome: Completed }`!
            let should_arm_undo = plan.trigger == Some(PhysicalKey::Space) && !plan.is_manual;
            let pending = PendingHelperOp::Replace {
                hold_id,
                layout_before,
                switched_layout: plan.switch_layout,
                expected_window_id: expected_window_id.clone(),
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
            // Do NOT apply `auto_learn_on_undo` or write config/state files until helper confirms
            // `ReplaceResult { hold_id, outcome: Completed }`!
            let pending = PendingHelperOp::Undo {
                hold_id,
                layout_before,
                switched_layout: plan.target_layout != layout_before,
                expected_window_id: expected_window_id.clone(),
                learn_word: plan.undo_word,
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
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct DesiredHoldPolicy {
    active: bool,
    hold_space: bool,
    hold_enter: bool,
    hold_backspace_undo: bool,
    manual_key_code: Option<u16>,
    hold_ctrl_shift_space: bool,
    hold_ctrl_shift_z: bool,
    hold_double_shift: bool,
}

impl DesiredHoldPolicy {
    fn to_command(self) -> AgentCommand {
        AgentCommand::SetHoldPolicy {
            active: self.active,
            hold_space: self.hold_space,
            hold_enter: self.hold_enter,
            hold_backspace_undo: self.hold_backspace_undo,
            manual_key_code: self.manual_key_code,
            hold_ctrl_shift_space: self.hold_ctrl_shift_space,
            hold_ctrl_shift_z: self.hold_ctrl_shift_z,
            hold_double_shift: self.hold_double_shift,
        }
    }
}

fn compute_hold_policy(
    engine: &Engine,
    can_auto: bool,
    can_hold_enter: bool,
    undo_armed: bool,
) -> DesiredHoldPolicy {
    if engine.is_paused()
        || engine.profile() == AppProfile::Disabled
        || engine.field_state() == FieldState::Password
        || (engine.config().strict_password_guard && engine.field_state() == FieldState::Unknown)
    {
        return DesiredHoldPolicy::default();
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
    let hold_ctrl_shift_z = cfg.undo_hotkey == "ctrl_shift_z" && undo_armed;
    let manual_key_code = match cfg.manual_hotkey.as_str() {
        "pause" => Some(119),
        _ => None,
    };
    let hold_ctrl_shift_space = cfg.manual_hotkey == "ctrl_shift_space";
    let hold_double_shift = cfg.manual_hotkey == "double_shift";
    let active = hold_space
        || hold_enter
        || hold_backspace_undo
        || hold_ctrl_shift_z
        || manual_key_code.is_some()
        || hold_ctrl_shift_space
        || hold_double_shift;
    DesiredHoldPolicy {
        active,
        hold_space,
        hold_enter,
        hold_backspace_undo,
        manual_key_code,
        hold_ctrl_shift_space,
        hold_ctrl_shift_z,
        hold_double_shift,
    }
}

/// Resolve the effective `FieldState` from a compositor-level window password hint
/// (e.g. GNOME Shell modal/password dialog) and the latest AT-SPI2 focus state.
/// When `window_password_hint` is `false`, AT-SPI2 transitions out of `FieldState::Password`
/// (`Password -> EditableNormal` or `Password -> Unknown`) take effect immediately inside the
/// same window; when `window_password_hint` is `true`, `Password` is strictly preserved.
fn resolve_linux_field_state(
    window_password_hint: bool,
    atspi_state: Option<FieldState>,
) -> FieldState {
    if window_password_hint {
        FieldState::Password
    } else {
        atspi_state.unwrap_or(FieldState::Unknown)
    }
}

fn apply_window_focus(
    engine: &mut Engine,
    win: &WindowInfo,
    atspi: &AtspiMonitor,
    active_app: &mut Option<String>,
    active_window_id: &mut Option<String>,
    window_password_hint: &mut bool,
) {
    *active_app = win.app_id.clone();
    *active_window_id = win.window_id.clone();
    *window_password_hint = win.is_password_hint == Some(true);
    let field = resolve_linux_field_state(
        *window_password_hint,
        atspi.is_available().then(|| atspi.current_field_state()),
    );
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backends::{BackendCaps, BackendEvent};
    use rasklad_core::encode_text_as_strokes;

    struct MockBackend {
        layout: Layout,
        window_id: Option<String>,
        app_id: Option<String>,
    }

    impl MockBackend {
        fn new(layout: Layout) -> Self {
            Self {
                layout,
                window_id: Some("win-1".into()),
                app_id: Some("firefox".into()),
            }
        }
    }

    impl DesktopBackend for MockBackend {
        fn name(&self) -> &'static str {
            "mock"
        }

        fn capabilities(&self) -> BackendCaps {
            BackendCaps {
                can_read_layout: true,
                can_set_layout: true,
                can_watch_focus: true,
                verified_live: true,
                degraded_reason: None,
            }
        }

        fn current_layout(&mut self) -> Option<Layout> {
            Some(self.layout)
        }

        fn set_layout(
            &mut self,
            target: Layout,
            _proxy_device: Option<&str>,
        ) -> Result<bool, String> {
            self.layout = target;
            Ok(true)
        }

        fn active_window(&mut self) -> Option<WindowInfo> {
            Some(WindowInfo {
                app_id: self.app_id.clone(),
                window_id: self.window_id.clone(),
                is_password_hint: None,
            })
        }

        fn poll_events(&mut self) -> Vec<BackendEvent> {
            Vec::new()
        }
    }

    fn unique_test_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rasklad-agent-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn type_ghbdtn_and_space(engine: &mut Engine) -> (Layout, EngineAction) {
        let now = Instant::now();
        let mods = ModifierState::default();
        for s in encode_text_as_strokes("ghbdtn", Layout::En) {
            assert_eq!(engine.on_key_down(s.key, mods, now), EngineAction::Pass);
        }
        let layout_before = engine.layout();
        let act = engine.on_key_down(PhysicalKey::Space, mods, now);
        (layout_before, act)
    }

    #[test]
    fn completed_replace_with_queue_aborted_keeps_layout_and_counter() {
        let dir = unique_test_dir("qabort");
        let cfg_path = dir.join("config.toml");
        let undo_path = RaskladConfig::undo_state_path_for(&cfg_path);

        let mut backend = MockBackend::new(Layout::En);
        let mut engine = Engine::new(RaskladConfig::default(), Layout::En, true);
        engine.set_defer_undo_learning(true);
        engine.set_focus(Some("firefox"), FieldState::EditableNormal);
        let mut undo_armed = false;

        let (layout_before, action) = type_ghbdtn_and_space(&mut engine);
        let (cmd, pending, _) = execute_held_action(
            1,
            PhysicalKey::Space,
            layout_before,
            action,
            &mut backend,
            &mut engine,
            None,
            &Some("win-1".into()),
            &mut undo_armed,
        );
        assert!(matches!(
            cmd,
            AgentCommand::ExecuteReplace { hold_id: 1, .. }
        ));
        let op = pending.expect("expected PendingHelperOp::Replace");

        // Helper reports Completed replacement + queue_aborted=true (click happened in queued tail).
        apply_replace_result(
            op,
            ReplaceOutcome::Completed,
            true,
            &mut engine,
            &mut backend,
            None,
            &mut undo_armed,
            &cfg_path,
            &undo_path,
        );

        assert_eq!(engine.layout(), Layout::Ru);
        assert_eq!(engine.total_corrections(), 1);
        assert!(
            !undo_armed,
            "Undo should not arm when queued tail aborted due to pointer click"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn aborted_before_output_vs_partial_output_are_handled_distinctly() {
        let dir = unique_test_dir("partial");
        let cfg_path = dir.join("config.toml");
        let undo_path = RaskladConfig::undo_state_path_for(&cfg_path);

        // Case A: AbortedBeforeOutput rolls back layout & counter.
        let mut backend = MockBackend::new(Layout::En);
        let mut engine = Engine::new(RaskladConfig::default(), Layout::En, true);
        engine.set_focus(Some("firefox"), FieldState::EditableNormal);
        let mut undo_armed = false;

        let (layout_before, action) = type_ghbdtn_and_space(&mut engine);
        let (_, pending, _) = execute_held_action(
            10,
            PhysicalKey::Space,
            layout_before,
            action,
            &mut backend,
            &mut engine,
            None,
            &Some("win-1".into()),
            &mut undo_armed,
        );
        apply_replace_result(
            pending.unwrap(),
            ReplaceOutcome::AbortedBeforeOutput,
            false,
            &mut engine,
            &mut backend,
            None,
            &mut undo_armed,
            &cfg_path,
            &undo_path,
        );
        assert_eq!(engine.layout(), Layout::En);
        assert_eq!(backend.layout, Layout::En);
        assert_eq!(engine.total_corrections(), 0);
        assert!(!undo_armed);

        // Case B: PartialOutput keeps real OS layout (Ru) instead of blindly reverting to En.
        let (layout_before, action) = type_ghbdtn_and_space(&mut engine);
        let (_, pending, _) = execute_held_action(
            11,
            PhysicalKey::Space,
            layout_before,
            action,
            &mut backend,
            &mut engine,
            None,
            &Some("win-1".into()),
            &mut undo_armed,
        );
        apply_replace_result(
            pending.unwrap(),
            ReplaceOutcome::PartialOutput,
            false,
            &mut engine,
            &mut backend,
            None,
            &mut undo_armed,
            &cfg_path,
            &undo_path,
        );
        assert_eq!(backend.layout, Layout::Ru);
        assert_eq!(engine.layout(), Layout::Ru);
        assert_eq!(engine.total_corrections(), 0);
        assert!(!undo_armed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deferred_undo_learning_ignores_rejected_undo_and_persists_across_restarts_on_confirm() {
        let dir = unique_test_dir("undo-confirm");
        let cfg_path = dir.join("config.toml");
        let undo_path = RaskladConfig::undo_state_path_for(&cfg_path);

        let cfg = RaskladConfig {
            auto_learn_on_undo: true,
            ..Default::default()
        };
        let mut backend = MockBackend::new(Layout::En);
        let mut engine = Engine::new(cfg.clone(), Layout::En, true);
        engine.set_defer_undo_learning(true);
        engine.set_focus(Some("firefox"), FieldState::EditableNormal);
        let mut undo_armed = false;

        // 1. Complete replacement `ghbdtn` -> `привет`.
        let (lb, act) = type_ghbdtn_and_space(&mut engine);
        let (_, pending, _) = execute_held_action(
            1,
            PhysicalKey::Space,
            lb,
            act,
            &mut backend,
            &mut engine,
            None,
            &Some("win-1".into()),
            &mut undo_armed,
        );
        apply_replace_result(
            pending.unwrap(),
            ReplaceOutcome::Completed,
            false,
            &mut engine,
            &mut backend,
            None,
            &mut undo_armed,
            &cfg_path,
            &undo_path,
        );
        assert!(undo_armed);

        // 2. Trigger Undo, but helper REJECTS it (`AbortedBeforeOutput`)!
        let lb_undo = engine.layout();
        let undo_act = engine.on_key_down(
            PhysicalKey::Backspace,
            ModifierState::default(),
            Instant::now(),
        );
        assert!(matches!(undo_act, EngineAction::Undo(_)));
        // Before helper responds, word MUST NOT yet be learned!
        assert!(!engine.is_session_ignored("ghbdtn"));
        assert!(engine.undo_once_words().is_empty());

        let (_, pending_undo, _) = execute_held_action(
            2,
            PhysicalKey::Backspace,
            lb_undo,
            undo_act,
            &mut backend,
            &mut engine,
            None,
            &Some("win-1".into()),
            &mut undo_armed,
        );
        apply_replace_result(
            pending_undo.unwrap(),
            ReplaceOutcome::AbortedBeforeOutput,
            false,
            &mut engine,
            &mut backend,
            None,
            &mut undo_armed,
            &cfg_path,
            &undo_path,
        );
        assert!(!engine.is_session_ignored("ghbdtn"));
        assert!(engine.undo_once_words().is_empty());
        assert!(!undo_path.exists());
        assert_eq!(engine.layout(), Layout::Ru);

        // 3. Reset to EN, do replacement again, and this time helper CONFIRMS Undo (`Completed`)!
        backend.layout = Layout::En;
        engine.set_layout(Layout::En, false);
        let (lb, act) = type_ghbdtn_and_space(&mut engine);
        let (_, pending, _) = execute_held_action(
            3,
            PhysicalKey::Space,
            lb,
            act,
            &mut backend,
            &mut engine,
            None,
            &Some("win-1".into()),
            &mut undo_armed,
        );
        apply_replace_result(
            pending.unwrap(),
            ReplaceOutcome::Completed,
            false,
            &mut engine,
            &mut backend,
            None,
            &mut undo_armed,
            &cfg_path,
            &undo_path,
        );

        let lb_undo2 = engine.layout();
        let undo_act2 = engine.on_key_down(
            PhysicalKey::Backspace,
            ModifierState::default(),
            Instant::now(),
        );
        let (_, pending_undo2, _) = execute_held_action(
            4,
            PhysicalKey::Backspace,
            lb_undo2,
            undo_act2,
            &mut backend,
            &mut engine,
            None,
            &Some("win-1".into()),
            &mut undo_armed,
        );
        apply_replace_result(
            pending_undo2.unwrap(),
            ReplaceOutcome::Completed,
            false,
            &mut engine,
            &mut backend,
            None,
            &mut undo_armed,
            &cfg_path,
            &undo_path,
        );
        assert!(engine.is_session_ignored("ghbdtn"));
        assert_eq!(load_undo_once_words(&undo_path), vec!["ghbdtn".to_string()]);

        // 4. Simulate agent RESTART: new Engine seeds prior undo_once_words from disk.
        let mut backend2 = MockBackend::new(Layout::En);
        let mut engine2 = Engine::new(cfg, Layout::En, true);
        engine2.set_defer_undo_learning(true);
        engine2.seed_prior_undo_words(load_undo_once_words(&undo_path));
        engine2.set_focus(Some("firefox"), FieldState::EditableNormal);
        let mut undo_armed2 = false;

        let (lb, act) = type_ghbdtn_and_space(&mut engine2);
        let (_, pending, _) = execute_held_action(
            1,
            PhysicalKey::Space,
            lb,
            act,
            &mut backend2,
            &mut engine2,
            None,
            &Some("win-1".into()),
            &mut undo_armed2,
        );
        apply_replace_result(
            pending.unwrap(),
            ReplaceOutcome::Completed,
            false,
            &mut engine2,
            &mut backend2,
            None,
            &mut undo_armed2,
            &cfg_path,
            &undo_path,
        );

        let lb_undo3 = engine2.layout();
        let undo_act3 = engine2.on_key_down(
            PhysicalKey::Backspace,
            ModifierState::default(),
            Instant::now(),
        );
        let (_, pending_undo3, _) = execute_held_action(
            2,
            PhysicalKey::Backspace,
            lb_undo3,
            undo_act3,
            &mut backend2,
            &mut engine2,
            None,
            &Some("win-1".into()),
            &mut undo_armed2,
        );
        apply_replace_result(
            pending_undo3.unwrap(),
            ReplaceOutcome::Completed,
            false,
            &mut engine2,
            &mut backend2,
            None,
            &mut undo_armed2,
            &cfg_path,
            &undo_path,
        );

        // Second confirmed Undo across restart promoted `ghbdtn` to persistent ignore_words!
        let saved_cfg = RaskladConfig::load_or_default(&cfg_path).unwrap();
        assert!(saved_cfg.ignore_words.iter().any(|w| w == "ghbdtn"));
        assert!(load_undo_once_words(&undo_path).is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replace_result_completed_plus_eof_in_same_read_is_processed_before_disconnect() {
        use std::io::Cursor;

        let dir = unique_test_dir("eof-same-read");
        let cfg_path = dir.join("config.toml");
        let undo_path = RaskladConfig::undo_state_path_for(&cfg_path);

        let cfg = RaskladConfig {
            auto_learn_on_undo: true,
            ..Default::default()
        };
        let mut backend = MockBackend::new(Layout::En);
        let mut engine = Engine::new(cfg, Layout::En, true);
        engine.set_defer_undo_learning(true);
        engine.set_focus(Some("firefox"), FieldState::EditableNormal);
        let mut undo_armed = false;

        // 1. Send Replace, then receive ReplaceResult::Completed + EOF in the SAME FrameReader read!
        let (lb, act) = type_ghbdtn_and_space(&mut engine);
        let (_, mut pending_op, _) = execute_held_action(
            7,
            PhysicalKey::Space,
            lb,
            act,
            &mut backend,
            &mut engine,
            None,
            &Some("win-1".into()),
            &mut undo_armed,
        );
        let mut wire = Vec::new();
        write_frame(
            &mut wire,
            &HelperEvent::ReplaceResult {
                hold_id: 7,
                applied: true,
                outcome: Some(ReplaceOutcome::Completed),
                queue_aborted: false,
            },
        )
        .unwrap();
        let mut reader = FrameReader::new();
        let mut evs = Vec::new();
        let st = reader
            .read_available::<_, HelperEvent>(&mut Cursor::new(wire), &mut evs)
            .unwrap();
        assert!(matches!(st, ReadFramesStatus::Closed));
        for ev in evs {
            if let HelperEvent::ReplaceResult {
                hold_id,
                applied,
                outcome,
                queue_aborted,
            } = ev
            {
                dispatch_replace_result(
                    &mut pending_op,
                    hold_id,
                    applied,
                    outcome,
                    queue_aborted,
                    &mut engine,
                    &mut backend,
                    None,
                    &mut undo_armed,
                    &cfg_path,
                    &undo_path,
                );
            }
        }
        finalize_helper_disconnect(&mut pending_op, &mut engine, &mut undo_armed);

        // Completed replacement MUST NOT be rolled back by the trailing EOF!
        assert_eq!(engine.layout(), Layout::Ru);
        assert_eq!(engine.total_corrections(), 1);
        assert!(pending_op.is_none());

        // 2. Now test Undo + ReplaceResult::Completed + EOF in the same read: learning MUST persist!
        backend.layout = Layout::En;
        engine.set_layout(Layout::En, false);
        let (lb, act) = type_ghbdtn_and_space(&mut engine);
        let (_, pending_rep, _) = execute_held_action(
            8,
            PhysicalKey::Space,
            lb,
            act,
            &mut backend,
            &mut engine,
            None,
            &Some("win-1".into()),
            &mut undo_armed,
        );
        apply_replace_result(
            pending_rep.unwrap(),
            ReplaceOutcome::Completed,
            false,
            &mut engine,
            &mut backend,
            None,
            &mut undo_armed,
            &cfg_path,
            &undo_path,
        );

        let lb_undo = engine.layout();
        let undo_act = engine.on_key_down(
            PhysicalKey::Backspace,
            ModifierState::default(),
            Instant::now(),
        );
        let (_, mut pending_undo, _) = execute_held_action(
            9,
            PhysicalKey::Backspace,
            lb_undo,
            undo_act,
            &mut backend,
            &mut engine,
            None,
            &Some("win-1".into()),
            &mut undo_armed,
        );
        let mut wire2 = Vec::new();
        write_frame(
            &mut wire2,
            &HelperEvent::ReplaceResult {
                hold_id: 9,
                applied: true,
                outcome: Some(ReplaceOutcome::Completed),
                queue_aborted: false,
            },
        )
        .unwrap();
        let mut reader2 = FrameReader::new();
        let mut evs2 = Vec::new();
        let st2 = reader2
            .read_available::<_, HelperEvent>(&mut Cursor::new(wire2), &mut evs2)
            .unwrap();
        assert!(matches!(st2, ReadFramesStatus::Closed));
        for ev in evs2 {
            if let HelperEvent::ReplaceResult {
                hold_id,
                applied,
                outcome,
                queue_aborted,
            } = ev
            {
                dispatch_replace_result(
                    &mut pending_undo,
                    hold_id,
                    applied,
                    outcome,
                    queue_aborted,
                    &mut engine,
                    &mut backend,
                    None,
                    &mut undo_armed,
                    &cfg_path,
                    &undo_path,
                );
            }
        }
        finalize_helper_disconnect(&mut pending_undo, &mut engine, &mut undo_armed);

        assert!(engine.is_session_ignored("ghbdtn"));
        assert_eq!(load_undo_once_words(&undo_path), vec!["ghbdtn".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_save_failure_on_second_undo_keeps_word_in_undo_state() {
        let dir = unique_test_dir("cfg-save-fail");
        // Point config_path at an existing directory so `RaskladConfig::save` fails with EISDIR!
        let unwritable_cfg_path = dir.join("config_is_a_dir");
        std::fs::create_dir_all(&unwritable_cfg_path).unwrap();
        let undo_path = dir.join("undo_state.toml");
        save_undo_once_words(&undo_path, &["ghbdtn".to_string()]).unwrap();

        let cfg = RaskladConfig {
            auto_learn_on_undo: true,
            ..Default::default()
        };
        let mut backend = MockBackend::new(Layout::En);
        let mut engine = Engine::new(cfg, Layout::En, true);
        engine.set_defer_undo_learning(true);
        engine.seed_prior_undo_words(load_undo_once_words(&undo_path));
        engine.set_focus(Some("firefox"), FieldState::EditableNormal);
        let mut undo_armed = false;

        let (lb, act) = type_ghbdtn_and_space(&mut engine);
        let (_, pending_rep, _) = execute_held_action(
            1,
            PhysicalKey::Space,
            lb,
            act,
            &mut backend,
            &mut engine,
            None,
            &Some("win-1".into()),
            &mut undo_armed,
        );
        apply_replace_result(
            pending_rep.unwrap(),
            ReplaceOutcome::Completed,
            false,
            &mut engine,
            &mut backend,
            None,
            &mut undo_armed,
            &unwritable_cfg_path,
            &undo_path,
        );

        let lb_undo = engine.layout();
        let undo_act = engine.on_key_down(
            PhysicalKey::Backspace,
            ModifierState::default(),
            Instant::now(),
        );
        let (_, pending_undo, _) = execute_held_action(
            2,
            PhysicalKey::Backspace,
            lb_undo,
            undo_act,
            &mut backend,
            &mut engine,
            None,
            &Some("win-1".into()),
            &mut undo_armed,
        );
        apply_replace_result(
            pending_undo.unwrap(),
            ReplaceOutcome::Completed,
            false,
            &mut engine,
            &mut backend,
            None,
            &mut undo_armed,
            &unwritable_cfg_path,
            &undo_path,
        );

        // Because config.toml failed to save, `ghbdtn` MUST NOT be removed from undo_state.toml
        // or from engine.undo_once_words()!
        assert_eq!(load_undo_once_words(&undo_path), vec!["ghbdtn".to_string()]);
        assert_eq!(engine.undo_once_words(), vec!["ghbdtn".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_error_drains_buffered_replace_result_before_disconnect() {
        let dir = unique_test_dir("write-err-drain");
        let cfg_path = dir.join("config.toml");
        let undo_path = RaskladConfig::undo_state_path_for(&cfg_path);

        let cfg = RaskladConfig {
            auto_learn_on_undo: true,
            ..Default::default()
        };
        let mut backend = MockBackend::new(Layout::En);
        let mut engine = Engine::new(cfg, Layout::En, true);
        engine.set_defer_undo_learning(true);
        engine.set_focus(Some("firefox"), FieldState::EditableNormal);
        let mut undo_armed = false;

        let (lb, act) = type_ghbdtn_and_space(&mut engine);
        let (_, mut pending_op, _) = execute_held_action(
            15,
            PhysicalKey::Space,
            lb,
            act,
            &mut backend,
            &mut engine,
            None,
            &Some("win-1".into()),
            &mut undo_armed,
        );

        // Simulate helper writing ReplaceResult::Completed and immediately closing its socket!
        let (mut helper_end, mut agent_end) = UnixStream::pair().unwrap();
        write_frame(
            &mut helper_end,
            &HelperEvent::ReplaceResult {
                hold_id: 15,
                applied: true,
                outcome: Some(ReplaceOutcome::Completed),
                queue_aborted: false,
            },
        )
        .unwrap();
        drop(helper_end);

        // Agent attempts to write `SetHoldPolicy` -> fails with EPIPE / broken pipe!
        assert!(send_helper_cmd(&mut agent_end, &AgentCommand::Ping).is_err());

        // Draining buffered frames before disconnect MUST still apply ReplaceResult::Completed!
        let mut reader = FrameReader::new();
        drain_buffered_replace_results(
            &mut agent_end,
            &mut reader,
            &mut pending_op,
            &mut engine,
            &mut backend,
            None,
            &mut undo_armed,
            &cfg_path,
            &undo_path,
        );
        finalize_helper_disconnect(&mut pending_op, &mut engine, &mut undo_armed);

        assert_eq!(engine.layout(), Layout::Ru);
        assert_eq!(engine.total_corrections(), 1);
        assert!(pending_op.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn atspi_can_exit_password_within_same_window_unless_window_hint_locks_it() {
        let mut engine = Engine::new(RaskladConfig::default(), Layout::En, true);
        engine.set_focus(Some("firefox"), FieldState::EditableNormal);

        // User focuses a web password input inside Firefox (window_password_hint = false).
        let window_password_hint = false;
        engine.set_field_state(resolve_linux_field_state(
            window_password_hint,
            Some(FieldState::Password),
        ));
        assert_eq!(engine.field_state(), FieldState::Password);

        // User tabs into a normal text input in the SAME window -> Password MUST clear!
        engine.set_field_state(resolve_linux_field_state(
            window_password_hint,
            Some(FieldState::EditableNormal),
        ));
        assert_eq!(engine.field_state(), FieldState::EditableNormal);

        // User focuses password again, then blurs into Unknown -> Password clears to Unknown.
        engine.set_field_state(resolve_linux_field_state(
            window_password_hint,
            Some(FieldState::Password),
        ));
        engine.set_field_state(resolve_linux_field_state(
            window_password_hint,
            Some(FieldState::Unknown),
        ));
        assert_eq!(engine.field_state(), FieldState::Unknown);

        // Compositor-level password hint (e.g. GNOME Shell modal) overrides AT-SPI2 EditableNormal!
        engine.set_field_state(resolve_linux_field_state(
            true,
            Some(FieldState::EditableNormal),
        ));
        assert_eq!(engine.field_state(), FieldState::Password);
        engine.set_field_state(resolve_linux_field_state(true, Some(FieldState::Unknown)));
        assert_eq!(engine.field_state(), FieldState::Password);
    }

    #[test]
    fn compute_hold_policy_enables_ctrl_shift_z_and_double_shift() {
        let cfg = RaskladConfig {
            manual_hotkey: "double_shift".into(),
            ..Default::default()
        };
        let mut engine = Engine::new(cfg, Layout::En, true);
        engine.set_focus(Some("firefox"), FieldState::EditableNormal);

        let before_undo = compute_hold_policy(&engine, true, true, false);
        assert!(before_undo.active);
        assert!(before_undo.hold_double_shift);
        assert!(!before_undo.hold_ctrl_shift_z);

        let armed_undo = compute_hold_policy(&engine, true, true, true);
        assert!(armed_undo.hold_ctrl_shift_z);
        assert!(armed_undo.hold_backspace_undo);
        assert!(armed_undo.hold_double_shift);

        // Password field still disables ALL holds including ctrl_shift_z and double_shift.
        engine.set_field_state(FieldState::Password);
        let in_pwd = compute_hold_policy(&engine, true, true, true);
        assert_eq!(in_pwd, DesiredHoldPolicy::default());
    }

    #[test]
    fn ctrl_shift_z_and_double_shift_execute_cleanly_through_held_action() {
        let dir = unique_test_dir("hotkeys-held");
        let cfg_path = dir.join("config.toml");
        let undo_path = RaskladConfig::undo_state_path_for(&cfg_path);

        let cfg = RaskladConfig {
            manual_hotkey: "double_shift".into(),
            ..Default::default()
        };
        let mut backend = MockBackend::new(Layout::En);
        let mut engine = Engine::new(cfg, Layout::En, true);
        engine.set_defer_undo_learning(true);
        engine.set_focus(Some("firefox"), FieldState::EditableNormal);
        let mut undo_armed = false;

        // 1. Auto-replace `ghbdtn` + Space -> arm Undo.
        let (lb, act) = type_ghbdtn_and_space(&mut engine);
        let (_, pending, _) = execute_held_action(
            1,
            PhysicalKey::Space,
            lb,
            act,
            &mut backend,
            &mut engine,
            None,
            &Some("win-1".into()),
            &mut undo_armed,
        );
        apply_replace_result(
            pending.unwrap(),
            ReplaceOutcome::Completed,
            false,
            &mut engine,
            &mut backend,
            None,
            &mut undo_armed,
            &cfg_path,
            &undo_path,
        );
        assert!(undo_armed);

        // 2. Trigger Undo via Ctrl+Shift+Z (held by helper) -> emits ExecuteReplace!
        let lb_undo = engine.layout();
        let ctrl_shift = ModifierState {
            ctrl: true,
            shift: true,
            ..Default::default()
        };
        let undo_act = engine.on_key_down(PhysicalKey::Z, ctrl_shift, Instant::now());
        assert!(matches!(undo_act, EngineAction::Undo(_)));
        let (cmd, pending_undo, _) = execute_held_action(
            2,
            PhysicalKey::Z,
            lb_undo,
            undo_act,
            &mut backend,
            &mut engine,
            None,
            &Some("win-1".into()),
            &mut undo_armed,
        );
        assert!(matches!(
            cmd,
            AgentCommand::ExecuteReplace {
                hold_id: 2,
                backspaces: 7,
                ..
            }
        ));
        apply_replace_result(
            pending_undo.unwrap(),
            ReplaceOutcome::Completed,
            false,
            &mut engine,
            &mut backend,
            None,
            &mut undo_armed,
            &cfg_path,
            &undo_path,
        );
        assert_eq!(engine.layout(), Layout::En);

        // 3. Manual Double-Shift converts buffered word through held action!
        let t0 = Instant::now();
        let plain = ModifierState::default();
        for s in encode_text_as_strokes("ghbdtn", Layout::En) {
            assert_eq!(engine.on_key_down(s.key, plain, t0), EngineAction::Pass);
        }
        assert_eq!(
            engine.on_key_down(
                PhysicalKey::LeftShift,
                plain,
                t0 + Duration::from_millis(10)
            ),
            EngineAction::Pass
        );
        assert_eq!(
            engine.on_key_up(PhysicalKey::LeftShift, t0 + Duration::from_millis(20)),
            EngineAction::Pass
        );
        assert_eq!(
            engine.on_key_down(
                PhysicalKey::LeftShift,
                plain,
                t0 + Duration::from_millis(80)
            ),
            EngineAction::Pass
        );
        let lb_manual = engine.layout();
        let manual_act = engine.on_key_up(PhysicalKey::LeftShift, t0 + Duration::from_millis(100));
        assert!(matches!(manual_act, EngineAction::Replace(_)));
        let (manual_cmd, pending_manual, _) = execute_held_action(
            3,
            PhysicalKey::LeftShift,
            lb_manual,
            manual_act,
            &mut backend,
            &mut engine,
            None,
            &Some("win-1".into()),
            &mut undo_armed,
        );
        assert!(matches!(
            manual_cmd,
            AgentCommand::ExecuteReplace {
                hold_id: 3,
                backspaces: 6,
                ..
            }
        ));
        apply_replace_result(
            pending_manual.unwrap(),
            ReplaceOutcome::Completed,
            false,
            &mut engine,
            &mut backend,
            None,
            &mut undo_armed,
            &cfg_path,
            &undo_path,
        );
        assert_eq!(engine.layout(), Layout::Ru);

        // Double-Shift Pass releases without re-emitting Shift!
        let (pass_cmd, _, _) = execute_held_action(
            4,
            PhysicalKey::LeftShift,
            engine.layout(),
            EngineAction::Pass,
            &mut backend,
            &mut engine,
            None,
            &Some("win-1".into()),
            &mut undo_armed,
        );
        assert_eq!(
            pass_cmd,
            AgentCommand::ReleasePass {
                hold_id: 4,
                emit_trigger: false,
            }
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
