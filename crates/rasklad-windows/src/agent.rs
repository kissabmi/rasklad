//! Windows agent coordinator:
//! - Pre-warms `LanguageModels` before installing hooks
//! - Owns `Engine` exclusively on the worker thread (zero classifier/mutex contention on hook thread!)
//! - Syncs O(1) atomic `HoldPolicyBits` to the hook thread
//! - Re-verifies foreground HWND + live UIA password state right before BOTH `Replace` and `Undo`
//! - Keeps `replaying_active` asserted until BOTH `SendInput` and drained `queued_keys` finish,
//!   and feeds drained queued keys back into `Engine` in chronological order!

use crate::control::spawn_control_pipe_server;
use crate::focus::{current_process_integrity_rid, query_focus, FocusSnapshot, UiaGuard};
use crate::hook::{
    init_hook_bridge, post_quit_to_thread, run_hook_message_loop, HookBridge, HookEvent,
    POLICY_ACTIVE, POLICY_HOLD_BACKSPACE_UNDO, POLICY_HOLD_CTRL_SHIFT_SPACE,
    POLICY_HOLD_CTRL_SHIFT_Z, POLICY_HOLD_DOUBLE_SHIFT, POLICY_HOLD_ENTER, POLICY_HOLD_PAUSE,
    POLICY_HOLD_SPACE, POLICY_UIPI_BLOCKED,
};
use crate::inject::{build_replacement_inputs, send_batch, send_queued_keys, trigger_to_vk};
use crate::layout::{current_layout_for_thread, find_installed_hkls, switch_window_layout};
use crate::selection::convert_selected_text;
use crate::tray::WinTrayHandle;
use rasklad_core::{
    load_undo_once_words, save_undo_once_words, AppProfile, Engine, EngineAction, FieldState,
    LanguageModels, Layout, PhysicalKey, RaskladConfig,
};
use rasklad_ipc::{AgentStatus, ControlRequest};
use std::path::Path;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_LSHIFT, VK_RETURN, VK_RSHIFT, VK_SPACE};

pub struct WinAgentOptions {
    pub no_tray: bool,
}

pub fn run_agent(opts: WinAgentOptions) -> Result<(), String> {
    // 1. Pre-warm embedded FST & n-gram models BEFORE installing any global hook!
    let _ = LanguageModels::global();

    let config_path = RaskladConfig::default_path();
    let undo_state_path = RaskladConfig::undo_state_path_for(&config_path);
    let config = RaskladConfig::load_or_default(&config_path)
        .map_err(|e| format!("failed to load config {}: {e}", config_path.display()))?;
    let show_tray = config.show_tray && !opts.no_tray;

    let (en_hkl, ru_hkl) = find_installed_hkls();
    let degraded_reason = if en_hkl.is_none() || ru_hkl.is_none() {
        Some("Windows keyboard layouts must include both English (US) and Russian".into())
    } else {
        None
    };

    let self_integrity_rid = current_process_integrity_rid();
    let uia = UiaGuard::start();
    let mut live_focus = query_focus(self_integrity_rid, uia.current());
    let initial_layout = current_layout_for_thread(live_focus.thread_id).unwrap_or(Layout::En);

    // Apply the starting window's profile & FieldState BEFORE installing hooks!
    let mut engine = Engine::new(config.clone(), initial_layout, true);
    if engine.config().auto_learn_on_undo {
        engine.seed_prior_undo_words(load_undo_once_words(&undo_state_path));
    }
    engine.set_focus(live_focus.app_id.as_deref(), live_focus.field_state);

    let (event_tx, event_rx) = mpsc::channel::<HookEvent>();
    let (ctrl_tx, ctrl_rx) = mpsc::channel::<ControlRequest>();

    let status_shared = Arc::new(Mutex::new(AgentStatus {
        running: true,
        paused: !config.enabled,
        layout: initial_layout,
        backend: "win32".into(),
        input_mode: "wh-keyboard-ll".into(),
        profile: engine.profile(),
        field_state: engine.field_state(),
        active_app: live_focus.app_id.clone(),
        can_hold_enter: true,
        total_corrections: 0,
        degraded_reason: degraded_reason.clone(),
        layout_source_id: None,
    }));

    spawn_control_pipe_server(Arc::clone(&status_shared), ctrl_tx.clone())?;

    let tray = if show_tray {
        Some(WinTrayHandle::spawn(ctrl_tx, !config.enabled))
    } else {
        None
    };

    let bridge = Arc::new(HookBridge::new(event_tx));
    let mut undo_armed = false;
    bridge.set_policy_bits(compute_policy_bits(&engine, &live_focus, undo_armed));
    init_hook_bridge(Arc::clone(&bridge));

    let (tid_tx, tid_rx) = mpsc::channel::<u32>();
    let hook_handle = thread::Builder::new()
        .name("rasklad-win-hook".into())
        .spawn(move || {
            let tid = unsafe { GetCurrentThreadId() };
            let _ = tid_tx.send(tid);
            if let Err(e) = run_hook_message_loop() {
                tracing::error!("{e}");
            }
        })
        .map_err(|e| e.to_string())?;
    let hook_tid = tid_rx.recv().unwrap_or(0);

    tracing::info!(
        integrity_rid = format_args!("0x{:x}", self_integrity_rid),
        en_installed = en_hkl.is_some(),
        ru_installed = ru_hkl.is_some(),
        "rasklad Windows agent started"
    );

    let mut last_poll = Instant::now();
    loop {
        // 1. Drain control commands from CLI / Tray (all update live `engine` immediately!).
        while let Ok(req) = ctrl_rx.try_recv() {
            match req {
                ControlRequest::SetPaused { paused } => {
                    engine.set_paused(paused);
                    undo_armed = false;
                }
                ControlRequest::TogglePaused => {
                    engine.set_paused(!engine.is_paused());
                    undo_armed = false;
                }
                ControlRequest::IgnoreWord { word, forever } => {
                    if forever {
                        engine.add_persistent_ignore(&word);
                        let _ = engine.config().save(&RaskladConfig::default_path());
                    } else {
                        engine.add_session_ignore(&word);
                    }
                }
                ControlRequest::IgnoreActiveApp => {
                    if let Some(app) = live_focus.app_id.clone() {
                        let mut cfg = engine.config().clone();
                        if !cfg
                            .disabled_apps
                            .iter()
                            .any(|a| a.eq_ignore_ascii_case(&app))
                        {
                            cfg.disabled_apps.push(app.clone());
                            let _ = cfg.save(&RaskladConfig::default_path());
                        }
                        engine.update_config(cfg, Some(&app));
                        undo_armed = false;
                    }
                }
                ControlRequest::ReloadConfig => {
                    if let Ok(new_cfg) = RaskladConfig::load_or_default(&config_path) {
                        let learn = new_cfg.auto_learn_on_undo;
                        engine.update_config(new_cfg, live_focus.app_id.as_deref());
                        if learn {
                            engine.seed_prior_undo_words(load_undo_once_words(&undo_state_path));
                        }
                        undo_armed = false;
                    }
                }
                ControlRequest::ConvertSelection => {
                    let _ = convert_selected_text();
                }
                ControlRequest::Shutdown => {
                    if let Some(ref t) = tray {
                        t.shutdown();
                    }
                    if hook_tid != 0 {
                        post_quit_to_thread(hook_tid);
                    }
                    let _ = hook_handle.join();
                    return Ok(());
                }
                ControlRequest::GetStatus => {}
            }
            bridge.set_policy_bits(compute_policy_bits(&engine, &live_focus, undo_armed));
        }

        // 2. Drain physical key / pointer events from hook thread in exact order.
        while let Ok(ev) = event_rx.try_recv() {
            match ev {
                HookEvent::PointerClick => {
                    engine.on_pointer_or_external_reset();
                    uia.mark_unknown();
                    undo_armed = false;
                }
                HookEvent::ForeignInjectedReset => {
                    engine.on_pointer_or_external_reset();
                    undo_armed = false;
                }
                HookEvent::Key {
                    vk,
                    scan,
                    extended,
                    is_down,
                    is_repeat,
                    mods,
                    hold_id,
                    at,
                } => {
                    if is_repeat {
                        engine.clear_all_buffers();
                        undo_armed = false;
                        continue;
                    }
                    let key = PhysicalKey::from_win_scan(scan, extended, vk as u32);
                    let layout_before = engine.layout();
                    let action = if is_down {
                        engine.on_key_down(key, mods, at)
                    } else {
                        engine.on_key_up(key, at)
                    };

                    if let Some(hid) = hold_id {
                        handle_held_event(
                            hid,
                            vk,
                            layout_before,
                            action,
                            &mut engine,
                            &live_focus,
                            &bridge,
                            &uia,
                            self_integrity_rid,
                            &mut undo_armed,
                            &config_path,
                            &undo_state_path,
                        );
                    } else {
                        match action {
                            EngineAction::Pass => {}
                            EngineAction::ConvertSelection => {
                                let _ = convert_selected_text();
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
            bridge.set_policy_bits(compute_policy_bits(&engine, &live_focus, undo_armed));
        }

        // 3. Periodically refresh foreground window, layout, UIA field state, status, and tray.
        if last_poll.elapsed() >= Duration::from_millis(50) {
            let next_focus = query_focus(self_integrity_rid, uia.current());
            let live_layout = current_layout_for_thread(next_focus.thread_id);

            if next_focus.hwnd_fg != live_focus.hwnd_fg
                || next_focus.hwnd_focus != live_focus.hwnd_focus
            {
                engine.set_focus(next_focus.app_id.as_deref(), next_focus.field_state);
                undo_armed = false;
            } else {
                engine.set_field_state(next_focus.field_state);
            }
            if let Some(l) = live_layout {
                if !bridge.is_replaying() && engine.layout() != l {
                    engine.set_layout(l, true);
                }
            }
            live_focus = next_focus;
            bridge.set_policy_bits(compute_policy_bits(&engine, &live_focus, undo_armed));

            if let Ok(mut st) = status_shared.lock() {
                st.paused = engine.is_paused();
                st.layout = engine.layout();
                st.profile = engine.profile();
                st.field_state = engine.field_state();
                st.active_app = live_focus.app_id.clone();
                st.total_corrections = engine.total_corrections();
                st.degraded_reason = degraded_reason.clone();
            }
            if let Some(ref t) = tray {
                t.update(
                    engine.is_paused(),
                    engine.layout().code(),
                    live_focus.app_id.clone(),
                );
            }
            last_poll = Instant::now();
        }

        thread::sleep(Duration::from_millis(3));
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_held_event(
    hold_id: u64,
    trigger_vk: u16,
    layout_before: Layout,
    action: EngineAction,
    engine: &mut Engine,
    expected_focus: &FocusSnapshot,
    bridge: &HookBridge,
    uia: &UiaGuard,
    self_integrity_rid: u32,
    undo_armed: &mut bool,
    config_path: &Path,
    undo_state_path: &Path,
) {
    let strict_password_guard = engine.config().strict_password_guard;
    let check_target_still_valid = |check_password: bool| -> Option<FocusSnapshot> {
        let live = query_focus(self_integrity_rid, uia.current());
        if live.uipi_blocked
            || live.hwnd_fg != expected_focus.hwnd_fg
            || live.hwnd_focus != expected_focus.hwnd_focus
        {
            return None;
        }
        if check_password {
            let live_fs = uia.probe_live_now();
            if live_fs == FieldState::Password
                || (strict_password_guard && live_fs == FieldState::Unknown)
            {
                return None;
            }
        }
        Some(live)
    };

    match action {
        EngineAction::Pass => {
            *undo_armed = false;
            let still_same = check_target_still_valid(false).is_some();
            // Never emit delayed Enter into a newly focused window, never re-emit Shift from a
            // key-up double-Shift hold (already passed through), and never emit a stale trigger
            // if the hold already expired on the hook watchdog!
            let is_shift_keyup_hold = trigger_vk == VK_LSHIFT.0 || trigger_vk == VK_RSHIFT.0;
            let drop_enter = !still_same && trigger_vk == VK_RETURN.0;
            if !is_shift_keyup_hold
                && (still_same || !drop_enter)
                && bridge.try_claim_for_replay(hold_id)
            {
                let inputs = build_replacement_inputs(0, "", &[], false, Some(trigger_vk), false);
                if bridge.is_replaying_hold(hold_id) {
                    let _ = send_batch(&inputs);
                }
            }
            drain_and_feed_queued(bridge, engine, drop_enter, hold_id);
        }
        EngineAction::ConvertSelection => {
            *undo_armed = false;
            let _ = convert_selected_text();
            drain_and_feed_queued(bridge, engine, false, hold_id);
        }
        EngineAction::Replace(plan) => {
            let use_scancodes = expected_focus.app_id.as_deref().is_some_and(|app| {
                let norm = app.to_ascii_lowercase();
                engine
                    .config()
                    .windows_scancode_apps
                    .iter()
                    .any(|a| norm == a.to_ascii_lowercase())
            });

            let mut applied = false;
            let mut partial_sent = false;
            let mut switched_hkl = false;
            if let Some(live) = check_target_still_valid(true) {
                let mut hkl_ok = true;
                if plan.switch_layout {
                    hkl_ok = switch_window_layout(
                        HWND(live.hwnd_fg as *mut _),
                        HWND(live.hwnd_focus as *mut _),
                        live.thread_id,
                        plan.target_layout,
                        use_scancodes,
                    )
                    .unwrap_or(false);
                    switched_hkl = hkl_ok;
                }

                // Re-verify target window, password state, AND atomically claim `Replaying`
                // under `HoldQueue` RIGHT BEFORE `SendInput` so an expired hold NEVER sends
                // Backspace over newly typed keys!
                if check_target_still_valid(true).is_some()
                    && (!use_scancodes || hkl_ok)
                    && bridge.try_claim_for_replay(hold_id)
                {
                    let trig_vk = plan.trigger.and_then(trigger_to_vk);
                    let inputs = build_replacement_inputs(
                        plan.backspaces,
                        &plan.replacement_text,
                        &plan.replacement_strokes,
                        use_scancodes,
                        trig_vk,
                        plan.toggle_capslock,
                    );
                    // Re-verify immediately before `send_batch` in case the hard deadline
                    // expired `Replaying(hold_id)` -> `Idle` while preparing the batch!
                    if bridge.is_replaying_hold(hold_id) {
                        let res = send_batch(&inputs);
                        applied = res.complete();
                        partial_sent = res.sent > 0 && !res.complete();
                    }
                }
            }

            if !applied {
                if !partial_sent && switched_hkl {
                    if let Some(live) = check_target_still_valid(false) {
                        let _ = switch_window_layout(
                            HWND(live.hwnd_fg as *mut _),
                            HWND(live.hwnd_focus as *mut _),
                            live.thread_id,
                            layout_before,
                            false,
                        );
                    }
                }
                engine.rollback_unconfirmed_replacement(layout_before);
                *undo_armed = false;
                let still_same = check_target_still_valid(false).is_some();
                let drop_enter = !still_same && trigger_vk == VK_RETURN.0;
                // Only re-emit original suppressed Space if hold is still active (not expired),
                // ZERO SendInput events were sent, and focus is unchanged!
                if !partial_sent
                    && still_same
                    && !plan.is_manual
                    && trigger_vk == VK_SPACE.0
                    && (bridge.is_replaying_hold(hold_id) || bridge.try_claim_for_replay(hold_id))
                {
                    let inputs =
                        build_replacement_inputs(0, "", &[], false, Some(trigger_vk), false);
                    if bridge.is_replaying_hold(hold_id) {
                        let _ = send_batch(&inputs);
                    }
                }
                drain_and_feed_queued(bridge, engine, drop_enter || !still_same, hold_id);
            } else {
                *undo_armed = plan.trigger == Some(PhysicalKey::Space) && !plan.is_manual;
                drain_and_feed_queued(bridge, engine, false, hold_id);
            }
        }
        EngineAction::Undo(plan) => {
            *undo_armed = false;
            let mut applied = false;
            let mut partial_sent = false;
            let mut switched_hkl = false;
            if let Some(live) = check_target_still_valid(true) {
                switched_hkl = switch_window_layout(
                    HWND(live.hwnd_fg as *mut _),
                    HWND(live.hwnd_focus as *mut _),
                    live.thread_id,
                    plan.target_layout,
                    false,
                )
                .unwrap_or(false);
                // Re-verify focus AND atomically claim `Replaying` in `HoldQueue` right before
                // `SendInput` so Undo NEVER sends Backspace after hold expiration or focus change!
                if check_target_still_valid(true).is_some() && bridge.try_claim_for_replay(hold_id)
                {
                    let trig_vk = plan.trigger.and_then(trigger_to_vk);
                    let inputs = build_replacement_inputs(
                        plan.backspaces,
                        &plan.restore_text,
                        &plan.restore_strokes,
                        false,
                        trig_vk,
                        plan.toggle_capslock,
                    );
                    if bridge.is_replaying_hold(hold_id) {
                        let res = send_batch(&inputs);
                        applied = res.complete();
                        partial_sent = res.sent > 0 && !res.complete();
                    }
                }
            }
            if applied {
                if let Some(ref w) = plan.persist_ignore_word {
                    match engine.config().save(config_path) {
                        Ok(()) => {
                            let _ =
                                save_undo_once_words(undo_state_path, &engine.undo_once_words());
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
            } else {
                if !partial_sent && switched_hkl {
                    if let Some(live) = check_target_still_valid(false) {
                        let _ = switch_window_layout(
                            HWND(live.hwnd_fg as *mut _),
                            HWND(live.hwnd_focus as *mut _),
                            live.thread_id,
                            layout_before,
                            false,
                        );
                    }
                }
                engine.rollback_unconfirmed_undo(layout_before, false);
            }
            drain_and_feed_queued(bridge, engine, false, hold_id);
        }
    }
}

/// Keep `replaying_active` asserted UNTIL every queued user key has been replayed via `SendInput`
/// AND fed back into `Engine` with its captured `ModifierState` (rolling back any unheld
/// `Replace`/`Undo` actions), closing the queue and verifying emptiness atomically under the
/// same mutex (`drain_or_finish`)!
fn drain_and_feed_queued(bridge: &HookBridge, engine: &mut Engine, drop_enter: bool, hold_id: u64) {
    while let Some(batch) = bridge.drain_or_finish(hold_id) {
        let _ = send_queued_keys(&batch, drop_enter);
        crate::hold_queue::feed_queued_keys_to_engine(engine, &batch, drop_enter, Instant::now());
    }
}

fn compute_policy_bits(engine: &Engine, focus: &FocusSnapshot, undo_armed: bool) -> u32 {
    if focus.uipi_blocked {
        return POLICY_UIPI_BLOCKED;
    }
    if engine.is_paused()
        || engine.profile() == AppProfile::Disabled
        || engine.field_state() == FieldState::Password
        || (engine.config().strict_password_guard && engine.field_state() == FieldState::Unknown)
    {
        return 0;
    }
    let cfg = engine.config();
    let mut bits = 0u32;
    if cfg.trigger_on_space
        && matches!(
            engine.profile(),
            AppProfile::General | AppProfile::ChatBrowser
        )
    {
        bits |= POLICY_HOLD_SPACE;
    }
    if cfg.trigger_on_enter_in_chats && engine.profile() == AppProfile::ChatBrowser {
        bits |= POLICY_HOLD_ENTER;
    }
    if cfg.undo_on_immediate_backspace && undo_armed {
        bits |= POLICY_HOLD_BACKSPACE_UNDO;
    }
    if cfg.undo_hotkey == "ctrl_shift_z" && undo_armed {
        bits |= POLICY_HOLD_CTRL_SHIFT_Z;
    }
    match cfg.manual_hotkey.as_str() {
        "pause" => bits |= POLICY_HOLD_PAUSE,
        "ctrl_shift_space" => bits |= POLICY_HOLD_CTRL_SHIFT_SPACE,
        "double_shift" => bits |= POLICY_HOLD_DOUBLE_SHIFT,
        _ => {}
    }
    if bits != 0 {
        bits |= POLICY_ACTIVE;
    }
    bits
}

/// Diagnostic summary for `rasklad doctor` on Windows.
pub fn print_windows_diagnostics() {
    let (en, ru) = find_installed_hkls();
    let rid = current_process_integrity_rid();
    let focus = query_focus(rid, FieldState::Unknown);
    let curr = current_layout_for_thread(focus.thread_id)
        .map(|l| l.code())
        .unwrap_or("?");
    println!(
        "platform:  windows | integrity_rid=0x{rid:x} | en_installed={} ru_installed={} | current_layout={curr}",
        en.is_some(),
        ru.is_some()
    );
    println!("pipe:      {}", crate::control::pipe_name());
    println!(
        "autostart: {}",
        if crate::tray::is_autostart_enabled() {
            "enabled (HKCU Run)"
        } else {
            "disabled"
        }
    );
    if en.is_none() || ru.is_none() {
        println!(
            "warning:   install both English (US) and Russian keyboard layouts in Windows Settings"
        );
    }
    if let Ok(rasklad_ipc::ControlResponse::Status(s)) =
        crate::control::send_control_request(&ControlRequest::GetStatus)
    {
        println!(
            "agent:     running | paused={} | layout={} | profile={:?} | corrections={}",
            s.paused,
            s.layout.code(),
            s.profile,
            s.total_corrections
        );
    } else {
        println!("agent:     not running");
    }
}
