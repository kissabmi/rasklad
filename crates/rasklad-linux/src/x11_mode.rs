//! Unprivileged pure-X11 input mode (no `root`, no `rasklad-helper` needed!):
//! - Observes physical keystrokes passively via XInput2 (`XI_RawKeyPress`/`XI_RawKeyRelease`/`XI_RawButtonPress`)
//! - Filters XTEST synthetic input strictly by XTEST `sourceid` (never blindly dropping physical modifiers!)
//! - Uses `AtspiMonitor` for password-field protection (starts in `FieldState::Unknown`, never blindly `EditableNormal`)
//! - Strictly disables `Enter` auto-trigger (`can_hold_enter = false`) because XI2 cannot hold `Enter`.

use crate::atspi::AtspiMonitor;
use crate::backends::x11::X11Backend;
use crate::backends::{DesktopBackend, WindowInfo};
use rasklad_core::{
    load_undo_once_words, save_undo_once_words, Engine, EngineAction, FieldState, Layout,
    ModifierState, PhysicalKey, RaskladConfig,
};
use rasklad_ipc::{AgentStatus, ControlRequest};
use std::collections::HashSet;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xinput::{self, ConnectionExt as _, EventMask, XIEventMask};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

const X11_KEYCODE_OFFSET: u16 = 8;

pub fn run_unprivileged_x11_loop(
    config: RaskladConfig,
    mut backend: X11Backend,
    status_shared: Arc<Mutex<AgentStatus>>,
    ctrl_rx: Receiver<ControlRequest>,
    on_tray_update: impl Fn(bool, Layout, Option<String>),
) -> Result<(), String> {
    let (xi_conn, screen_num) =
        RustConnection::connect(None).map_err(|e| format!("X11 XI2 connect failed: {e}"))?;
    let root = xi_conn.setup().roots[screen_num].root;

    xi_conn
        .xinput_xi_query_version(2, 0)
        .map_err(|e| e.to_string())?
        .reply()
        .map_err(|e| format!("XI2 unsupported: {e}"))?;

    // Discover the XTEST virtual keyboard deviceid so we ignore ONLY synthetic XTEST events,
    // while continuing to track real physical modifier releases without losing Shift/Ctrl!
    let xtest_device_ids = discover_xtest_device_ids(&xi_conn);

    let mask =
        XIEventMask::RAW_KEY_PRESS | XIEventMask::RAW_KEY_RELEASE | XIEventMask::RAW_BUTTON_PRESS;
    xi_conn
        .xinput_xi_select_events(
            root,
            &[EventMask {
                deviceid: xinput::Device::ALL_MASTER.into(),
                mask: vec![mask],
            }],
        )
        .map_err(|e| e.to_string())?;
    xi_conn.flush().map_err(|e| e.to_string())?;

    let initial_layout = backend.current_layout().unwrap_or(Layout::En);
    let atspi = AtspiMonitor::start();
    let config_path = RaskladConfig::default_path();
    let undo_state_path = RaskladConfig::undo_state_path_for(&config_path);
    // CRITICAL: `can_hold_enter = false` in passive XI2 mode!
    let mut engine = Engine::new(config, initial_layout, false);
    if engine.config().auto_learn_on_undo {
        engine.seed_prior_undo_words(load_undo_once_words(&undo_state_path));
    }
    if let Some(win) = backend.active_window() {
        let fs = if atspi.is_available() {
            atspi.current_field_state()
        } else {
            FieldState::Unknown
        };
        engine.set_focus(win.app_id.as_deref(), fs);
    }

    let mut pressed: HashSet<u16> = HashSet::new();
    let mut capslock = false;
    let mut active_app: Option<String> = backend.active_window().and_then(|w| w.app_id);
    let mut last_poll = Instant::now();

    loop {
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
                    }
                }
                ControlRequest::ReloadConfig => {
                    if let Ok(new_cfg) = RaskladConfig::load_or_default(&config_path) {
                        let learn = new_cfg.auto_learn_on_undo;
                        engine.update_config(new_cfg, active_app.as_deref());
                        if learn {
                            engine.seed_prior_undo_words(load_undo_once_words(&undo_state_path));
                        }
                    }
                }
                ControlRequest::ConvertSelection => {
                    let _ = crate::selection::convert_primary_selection_to_clipboard();
                }
                ControlRequest::Shutdown => return Ok(()),
                ControlRequest::GetStatus => {}
            }
        }

        if last_poll.elapsed() >= Duration::from_millis(80) {
            for ev in backend.poll_events() {
                match ev {
                    crate::backends::BackendEvent::LayoutChanged(l) => {
                        engine.set_layout(l, true);
                    }
                    crate::backends::BackendEvent::FocusChanged(WindowInfo {
                        app_id,
                        is_password_hint,
                        ..
                    }) => {
                        active_app = app_id.clone();
                        let fs = match is_password_hint {
                            Some(true) => FieldState::Password,
                            _ if atspi.is_available() => atspi.current_field_state(),
                            _ => FieldState::Unknown,
                        };
                        engine.set_focus(app_id.as_deref(), fs);
                    }
                }
            }
            if atspi.is_available() {
                engine.set_field_state(atspi.current_field_state());
            }
            update_shared_status(&status_shared, &engine, &backend, &active_app);
            on_tray_update(engine.is_paused(), engine.layout(), active_app.clone());
            last_poll = Instant::now();
        }

        while let Ok(Some(ev)) = xi_conn.poll_for_event() {
            let now = Instant::now();
            match ev {
                Event::XinputRawButtonPress(bp) => {
                    if xtest_device_ids.contains(&bp.sourceid) {
                        continue;
                    }
                    engine.on_pointer_or_external_reset();
                    atspi.mark_unknown();
                }
                Event::XinputRawKeyPress(kp) => {
                    if xtest_device_ids.contains(&kp.sourceid) {
                        continue;
                    }
                    let evdev_code = (kp.detail as u16).saturating_sub(X11_KEYCODE_OFFSET);
                    pressed.insert(evdev_code);
                    if evdev_code == 58 {
                        capslock = !capslock;
                    }
                    let mods = mods_from_pressed(&pressed, capslock);
                    let key = PhysicalKey::from_evdev(evdev_code);
                    let layout_before = engine.layout();
                    let action = engine.on_key_down(key, mods, now);
                    handle_x11_action(
                        &mut backend,
                        &mut engine,
                        layout_before,
                        action,
                        &config_path,
                        &undo_state_path,
                    );
                }
                Event::XinputRawKeyRelease(kr) => {
                    if xtest_device_ids.contains(&kr.sourceid) {
                        continue;
                    }
                    let evdev_code = (kr.detail as u16).saturating_sub(X11_KEYCODE_OFFSET);
                    pressed.remove(&evdev_code);
                    let key = PhysicalKey::from_evdev(evdev_code);
                    let layout_before = engine.layout();
                    let action = engine.on_key_up(key, now);
                    handle_x11_action(
                        &mut backend,
                        &mut engine,
                        layout_before,
                        action,
                        &config_path,
                        &undo_state_path,
                    );
                }
                _ => {}
            }
        }

        std::thread::sleep(Duration::from_millis(8));
    }
}

fn discover_xtest_device_ids(conn: &RustConnection) -> HashSet<u16> {
    let mut ids = HashSet::new();
    let Ok(cookie) = conn.xinput_xi_query_device(xinput::Device::ALL) else {
        return ids;
    };
    let Ok(reply) = cookie.reply() else {
        return ids;
    };
    for info in reply.infos {
        let name = String::from_utf8_lossy(&info.name);
        if name.contains("XTEST") {
            ids.insert(info.deviceid);
        }
    }
    ids
}

fn handle_x11_action(
    backend: &mut X11Backend,
    engine: &mut Engine,
    layout_before: Layout,
    action: EngineAction,
    config_path: &std::path::Path,
    undo_state_path: &std::path::Path,
) {
    match action {
        EngineAction::Pass => {}
        EngineAction::ConvertSelection => {
            let _ = crate::selection::convert_primary_selection_to_clipboard();
        }
        EngineAction::Replace(plan) => {
            if plan.switch_layout
                && !matches!(backend.set_layout(plan.target_layout, None), Ok(true))
            {
                engine.rollback_unconfirmed_replacement(layout_before);
                return;
            }
            let strokes: Vec<(u16, bool)> = plan
                .replacement_strokes
                .iter()
                .filter_map(|s| s.key.to_evdev().map(|c| (c, s.shift)))
                .collect();
            let extra_trigger = usize::from(!plan.is_manual && plan.trigger.is_some());
            let trig_code = plan.trigger.and_then(|k| k.to_evdev());
            if backend
                .xtest_emit_keys(
                    plan.backspaces + extra_trigger,
                    &strokes,
                    trig_code,
                    plan.toggle_capslock,
                )
                .is_err()
            {
                engine.rollback_unconfirmed_replacement(layout_before);
            }
        }
        EngineAction::Undo(plan) => {
            if !matches!(backend.set_layout(plan.target_layout, None), Ok(true)) {
                engine.rollback_unconfirmed_undo(layout_before, false);
                return;
            }
            let strokes: Vec<(u16, bool)> = plan
                .restore_strokes
                .iter()
                .filter_map(|s| s.key.to_evdev().map(|c| (c, s.shift)))
                .collect();
            let bs = plan.backspaces.saturating_sub(1);
            let trig_code = plan.trigger.and_then(|k| k.to_evdev());
            if backend
                .xtest_emit_keys(bs, &strokes, trig_code, plan.toggle_capslock)
                .is_err()
            {
                engine.rollback_unconfirmed_undo(layout_before, false);
                return;
            }
            if let Some(ref w) = plan.persist_ignore_word {
                match engine.config().save(config_path) {
                    Ok(()) => {
                        let _ = save_undo_once_words(undo_state_path, &engine.undo_once_words());
                        tracing::info!(
                            word_len = w.len(),
                            "persisted ignore word after repeated Undo"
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
            } else if engine.config().auto_learn_on_undo {
                let _ = save_undo_once_words(undo_state_path, &engine.undo_once_words());
            }
        }
    }
}

fn mods_from_pressed(pressed: &HashSet<u16>, capslock: bool) -> ModifierState {
    ModifierState {
        shift: pressed.contains(&42) || pressed.contains(&54),
        ctrl: pressed.contains(&29) || pressed.contains(&97),
        alt: pressed.contains(&56) || pressed.contains(&100),
        meta: pressed.contains(&125) || pressed.contains(&126),
        capslock,
    }
}

fn update_shared_status(
    shared: &Arc<Mutex<AgentStatus>>,
    engine: &Engine,
    backend: &X11Backend,
    active_app: &Option<String>,
) {
    if let Ok(mut s) = shared.lock() {
        let caps = backend.capabilities();
        s.running = true;
        s.paused = engine.is_paused();
        s.layout = engine.layout();
        s.backend = backend.name().into();
        s.input_mode = "x11-unprivileged".into();
        s.profile = engine.profile();
        s.field_state = engine.field_state();
        s.active_app = active_app.clone();
        s.can_hold_enter = false;
        s.total_corrections = engine.total_corrections();
        s.degraded_reason = caps.degraded_reason;
    }
}
