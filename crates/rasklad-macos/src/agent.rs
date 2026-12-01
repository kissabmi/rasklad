//! macOS agent coordinator (3-executor architecture):
//! 1. Main thread: `NSApplication` (`Accessory`), `NSStatusBar` menu, Carbon TIS, `NSWorkspace`, `NSPasteboard`.
//! 2. Tap thread: 0-ms lock-free `CGEventTap` + 30 ms `CFRunLoopTimer` watchdog.
//! 3. Worker thread: owns `Engine` exclusively, consumes lock-free `rtrb` ring buffers,
//!    probes live Secure Input + AX focus, coordinates TIS layout switch + `CGEvent` injection,
//!    and rolls back unconfirmed replacements cleanly.

use crate::control::{send_control_request, spawn_control_server};
use crate::ffi::{
    CGPreflightListenEventAccess, CGPreflightPostEventAccess, K_CG_EVENT_FLAG_MASK_ALTERNATE,
    K_CG_EVENT_FLAG_MASK_COMMAND, K_CG_EVENT_FLAG_MASK_CONTROL,
};
use crate::focus::{is_ax_trusted, is_secure_input_enabled, probe_focus_ax, MacFocusSnapshot};
use crate::inject::{
    send_queued_keys, send_replacement, trigger_to_macos_keycode, wait_for_modifiers_clear,
    QueuedMacKey,
};
use crate::layout::{
    current_input_source_main, list_supported_sources_main, select_layout_main, ActiveLayoutSource,
};
use crate::selection::convert_selected_text;
use crate::tap::{
    create_tap_channels, run_tap_thread, TapConsumers, TapEvent, TapShared, POLICY_ACTIVE,
    POLICY_HOLD_BACKSPACE_UNDO, POLICY_HOLD_CTRL_SHIFT_SPACE, POLICY_HOLD_CTRL_SHIFT_Z,
    POLICY_HOLD_SPACE,
};
use crate::tray::{query_frontmost_app_main, run_main_app_loop, update_menu_bar, MainThreadBroker};
use rasklad_core::{
    AppProfile, Engine, EngineAction, FieldState, LanguageModels, Layout, ModifierState,
    PhysicalKey, RaskladConfig, RuVariant,
};
use rasklad_ipc::{agent_control_socket_path, AgentStatus, ControlRequest, ControlResponse};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const KVK_RETURN: u16 = 0x24;
const KVK_SPACE: u16 = 0x31;

pub struct MacAgentOptions {
    pub no_tray: bool,
}

pub fn run_agent(opts: MacAgentOptions) -> Result<(), String> {
    // 1. Pre-warm embedded FST & 2-/3-gram models BEFORE installing CGEventTap!
    let _ = LanguageModels::global();

    let config_path = RaskladConfig::default_path();
    let config = RaskladConfig::load_or_default(&config_path)
        .map_err(|e| format!("failed to load config {}: {e}", config_path.display()))?;
    let show_tray = config.show_tray && !opts.no_tray;

    // 2. Inspect initial TIS input sources & frontmost app right here on the main thread.
    let installed = list_supported_sources_main();
    let active_src = current_input_source_main();
    let (initial_layout, initial_ru_variant, initial_source_id) = match &active_src {
        ActiveLayoutSource::Supported {
            layout,
            ru_variant,
            source_id,
        } => (*layout, *ru_variant, Some(source_id.clone())),
        ActiveLayoutSource::Unsupported { source_id } => {
            (Layout::En, RuVariant::RussianPc, Some(source_id.clone()))
        }
        ActiveLayoutSource::Unknown => (Layout::En, RuVariant::RussianPc, Some("unknown".into())),
    };

    let (init_pid, init_bundle) = query_frontmost_app_main();
    let initial_focus = probe_focus_ax(init_pid, init_bundle);

    // Hold Enter stays disabled (`can_hold_enter = false`) on macOS until live Mac chat verification.
    let mut engine = Engine::new(config.clone(), initial_layout, false);
    engine.set_ru_variant(initial_ru_variant);
    engine.set_focus(
        initial_focus.bundle_id.as_deref(),
        initial_focus.field_state,
    );

    let degraded_reason = compute_degraded_reason(&installed, true, &active_src);

    let (ctrl_tx, ctrl_rx) = mpsc::channel::<ControlRequest>();
    let status_shared = Arc::new(Mutex::new(AgentStatus {
        running: true,
        paused: !config.enabled,
        layout: initial_layout,
        backend: "macos".into(),
        input_mode: "cgeventtap".into(),
        profile: engine.profile(),
        field_state: engine.field_state(),
        active_app: initial_focus.bundle_id.clone(),
        can_hold_enter: false,
        total_corrections: 0,
        degraded_reason,
        layout_source_id: initial_source_id,
    }));

    // 3. Acquire exclusive single-instance flock & private control Unix socket.
    let _lock_guard = spawn_control_server(Arc::clone(&status_shared), ctrl_tx.clone())?;

    let broker = MainThreadBroker::new();
    let tap_shared = Arc::new(TapShared::new());
    tap_shared
        .user_paused
        .store(!config.enabled, Ordering::Release);

    let (producers, consumers) = create_tap_channels();

    let worker_broker = broker.clone();
    let worker_shared = Arc::clone(&tap_shared);
    let worker_status = Arc::clone(&status_shared);

    let tap_shared_for_thread = Arc::clone(&tap_shared);
    let mut worker_handle: Option<thread::JoinHandle<()>> = None;
    let mut tap_handle: Option<thread::JoinHandle<()>> = None;

    let mut producers_opt = Some(producers);
    let mut consumers_opt = Some(consumers);
    let mut engine_opt = Some(engine);
    let mut ctrl_rx_opt = Some(ctrl_rx);
    let mut init_focus_opt = Some(initial_focus);
    let mut active_src_opt = Some(active_src);

    run_main_app_loop(&broker, show_tray, ctrl_tx, || {
        // Spawn dedicated CGEventTap thread once main run loop is ready.
        let prod = producers_opt.take().unwrap();
        let tap_sh = Arc::clone(&tap_shared_for_thread);
        tap_handle = thread::Builder::new()
            .name("rasklad-mac-tap".into())
            .spawn(move || {
                if let Err(e) = run_tap_thread(tap_sh, prod) {
                    tracing::error!("{e}");
                }
            })
            .ok();

        // Spawn Engine worker thread.
        let cons = consumers_opt.take().unwrap();
        let eng = engine_opt.take().unwrap();
        let crx = ctrl_rx_opt.take().unwrap();
        let focus0 = init_focus_opt.take().unwrap();
        let src0 = active_src_opt.take().unwrap();
        worker_handle = thread::Builder::new()
            .name("rasklad-mac-worker".into())
            .spawn(move || {
                run_worker_loop(
                    eng,
                    focus0,
                    src0,
                    installed,
                    cons,
                    crx,
                    worker_shared,
                    worker_broker,
                    worker_status,
                );
            })
            .ok();
    })?;

    // Main run loop returned cleanly -> stop tap loop and join threads.
    tap_shared.stop_tap_loop();
    if let Some(h) = worker_handle {
        let _ = h.join();
    }
    if let Some(h) = tap_handle {
        let _ = h.join();
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_worker_loop(
    mut engine: Engine,
    mut live_focus: MacFocusSnapshot,
    mut active_src: ActiveLayoutSource,
    mut installed: crate::layout::InstalledSources,
    mut consumers: TapConsumers,
    ctrl_rx: Receiver<ControlRequest>,
    tap_shared: Arc<TapShared>,
    broker: MainThreadBroker,
    status_shared: Arc<Mutex<AgentStatus>>,
) {
    let mut preferred_en_id: Option<String> = installed.en_ids.first().cloned();
    let mut preferred_ru_id: Option<String> = installed.ru_ids.first().cloned();
    if let ActiveLayoutSource::Supported {
        layout,
        ref source_id,
        ..
    } = active_src
    {
        match layout {
            Layout::En => preferred_en_id = Some(source_id.clone()),
            Layout::Ru => preferred_ru_id = Some(source_id.clone()),
        }
    }

    let mut undo_armed = false;
    let mut last_poll = Instant::now();
    let mut last_tray_key: (String, bool, Option<String>) = (String::new(), false, None);

    let layout_supported = matches!(active_src, ActiveLayoutSource::Supported { .. });
    tap_shared.set_policy_bits(compute_policy_bits(
        &engine,
        &live_focus,
        layout_supported,
        undo_armed,
    ));

    loop {
        // 1. Drain CLI / menu bar control requests.
        while let Ok(req) = ctrl_rx.try_recv() {
            match req {
                ControlRequest::SetPaused { paused } => {
                    engine.set_paused(paused);
                    tap_shared.user_paused.store(paused, Ordering::Release);
                    undo_armed = false;
                }
                ControlRequest::TogglePaused => {
                    let next = !engine.is_paused();
                    engine.set_paused(next);
                    tap_shared.user_paused.store(next, Ordering::Release);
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
                    if let Some(app) = live_focus.bundle_id.clone() {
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
                    if let Ok(new_cfg) =
                        RaskladConfig::load_or_default(&RaskladConfig::default_path())
                    {
                        engine.update_config(new_cfg, live_focus.bundle_id.as_deref());
                        undo_armed = false;
                    }
                }
                ControlRequest::ConvertSelection => {
                    let _ = convert_selected_text(&broker, engine.ru_variant());
                }
                ControlRequest::Shutdown => {
                    tap_shared.stop_tap_loop();
                    broker.request_stop_app();
                    return;
                }
                ControlRequest::GetStatus => {}
            }
            let supported = matches!(active_src, ActiveLayoutSource::Supported { .. });
            tap_shared.set_policy_bits(compute_policy_bits(
                &engine,
                &live_focus,
                supported,
                undo_armed,
            ));
        }

        // 2. Drain lock-free SPSC events from tap thread in exact chronological order.
        while let Ok(ev) = consumers.event_rx.pop() {
            match ev {
                TapEvent::PointerClick | TapEvent::ForeignSyntheticReset => {
                    engine.on_pointer_or_external_reset();
                    undo_armed = false;
                }
                TapEvent::TapDisabled {
                    by_timeout,
                    reenabled,
                } => {
                    tracing::warn!(
                        by_timeout,
                        reenabled,
                        "CGEventTap disabled notification received"
                    );
                    engine.clear_all_buffers();
                    undo_armed = false;
                    drain_queued_discard(&mut consumers);
                }
                TapEvent::HoldTimedOut { .. } => {
                    engine.clear_all_buffers();
                    undo_armed = false;
                    drain_queued_and_replay(&mut consumers, &mut engine, true);
                }
                TapEvent::Key {
                    keycode,
                    is_down,
                    is_repeat,
                    mods,
                    secondary_fn,
                    hold_id,
                    focus_epoch,
                    at,
                } => {
                    if is_repeat || secondary_fn {
                        engine.clear_all_buffers();
                        undo_armed = false;
                        continue;
                    }

                    let supported = matches!(active_src, ActiveLayoutSource::Supported { .. });
                    if !supported {
                        // Unsupported layout/IME -> pass-through; if a stale hold somehow arrived, release it.
                        if let Some(hid) = hold_id {
                            release_hold_pass(
                                hid,
                                keycode,
                                &tap_shared,
                                &mut consumers,
                                &mut engine,
                                true,
                            );
                        }
                        continue;
                    }

                    let key = PhysicalKey::from_macos_keycode(keycode);
                    let layout_before = engine.layout();
                    let action = if is_down {
                        engine.on_key_down(key, mods, at)
                    } else {
                        engine.on_key_up(key, at)
                    };

                    if let Some(hid) = hold_id {
                        handle_held_action(
                            hid,
                            focus_epoch,
                            keycode,
                            layout_before,
                            action,
                            &mut engine,
                            &live_focus,
                            &tap_shared,
                            &mut consumers,
                            &broker,
                            preferred_en_id.as_deref(),
                            preferred_ru_id.as_deref(),
                            &mut undo_armed,
                        );
                    } else if matches!(action, EngineAction::ConvertSelection) {
                        let _ = convert_selected_text(&broker, engine.ru_variant());
                    }
                }
            }
            let supported = matches!(active_src, ActiveLayoutSource::Supported { .. });
            tap_shared.set_policy_bits(compute_policy_bits(
                &engine,
                &live_focus,
                supported,
                undo_armed,
            ));
        }

        // 3. Periodically refresh Secure Input, AX focus, TIS input source, status, and menu bar.
        if last_poll.elapsed() >= Duration::from_millis(60) {
            if let Ok((pid, bundle)) = broker.frontmost_app() {
                let next_focus = probe_focus_ax(pid, bundle);
                if !next_focus.same_target(&live_focus) {
                    engine.set_focus(next_focus.bundle_id.as_deref(), next_focus.field_state);
                    tap_shared.focus_epoch.fetch_add(1, Ordering::AcqRel);
                    undo_armed = false;
                } else {
                    engine.set_field_state(next_focus.field_state);
                }
                live_focus = next_focus;
            }

            if !tap_shared.replaying_active.load(Ordering::Acquire) {
                if let Ok((src, inst)) =
                    broker.run_sync(|| (current_input_source_main(), list_supported_sources_main()))
                {
                    installed = inst;
                    if src != active_src {
                        match &src {
                            ActiveLayoutSource::Supported {
                                layout,
                                ru_variant,
                                source_id,
                            } => {
                                match layout {
                                    Layout::En => preferred_en_id = Some(source_id.clone()),
                                    Layout::Ru => preferred_ru_id = Some(source_id.clone()),
                                }
                                if *layout == Layout::Ru {
                                    engine.set_ru_variant(*ru_variant);
                                }
                                if engine.layout() != *layout {
                                    engine.set_layout(*layout, true);
                                }
                            }
                            ActiveLayoutSource::Unsupported { .. }
                            | ActiveLayoutSource::Unknown => {
                                engine.clear_all_buffers();
                                undo_armed = false;
                            }
                        }
                        active_src = src;
                    }
                }
            }

            let supported = matches!(active_src, ActiveLayoutSource::Supported { .. });
            tap_shared.set_policy_bits(compute_policy_bits(
                &engine,
                &live_focus,
                supported,
                undo_armed,
            ));

            let tap_ok = tap_shared.tap_enabled.load(Ordering::Acquire);
            let degraded = compute_degraded_reason(&installed, tap_ok, &active_src);
            let src_id_str = match &active_src {
                ActiveLayoutSource::Supported { source_id, .. }
                | ActiveLayoutSource::Unsupported { source_id } => Some(source_id.clone()),
                ActiveLayoutSource::Unknown => Some("unknown".into()),
            };

            if let Ok(mut st) = status_shared.lock() {
                st.paused = engine.is_paused();
                st.layout = engine.layout();
                st.profile = engine.profile();
                st.field_state = engine.field_state();
                st.active_app = live_focus.bundle_id.clone();
                st.total_corrections = engine.total_corrections();
                st.degraded_reason = degraded.clone();
                st.layout_source_id = src_id_str;
            }

            let title = if engine.is_paused() {
                format!("{} ⏸", engine.layout().code())
            } else if degraded.is_some() {
                format!("{} !", engine.layout().code())
            } else {
                engine.layout().code().to_string()
            };
            let tray_key = (
                title.clone(),
                engine.is_paused(),
                live_focus.bundle_id.clone(),
            );
            if tray_key != last_tray_key {
                update_menu_bar(
                    &broker,
                    title,
                    engine.is_paused(),
                    live_focus.bundle_id.clone(),
                );
                last_tray_key = tray_key;
            }
            last_poll = Instant::now();
        }

        thread::sleep(Duration::from_millis(3));
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_held_action(
    hold_id: u64,
    hold_epoch: u64,
    trigger_kc: u16,
    layout_before: Layout,
    action: EngineAction,
    engine: &mut Engine,
    expected_focus: &MacFocusSnapshot,
    tap_shared: &TapShared,
    consumers: &mut TapConsumers,
    broker: &MainThreadBroker,
    preferred_en_id: Option<&str>,
    preferred_ru_id: Option<&str>,
    undo_armed: &mut bool,
) {
    let hold_still_active = || -> bool {
        tap_shared.active_hold_id.load(Ordering::Acquire) == hold_id
            && tap_shared.focus_epoch.load(Ordering::Acquire) == hold_epoch
    };

    let strict_pwd = engine.config().strict_password_guard;
    let verify_target_live = |check_password: bool| -> bool {
        if !hold_still_active() || is_secure_input_enabled() {
            return false;
        }
        let Ok((pid, bundle)) = broker.frontmost_app() else {
            return false;
        };
        let live = probe_focus_ax(pid, bundle);
        if !expected_focus.same_target(&live) {
            return false;
        }
        if check_password
            && (live.field_state == FieldState::Password
                || (strict_pwd && live.field_state == FieldState::Unknown))
        {
            return false;
        }
        true
    };

    match action {
        EngineAction::Pass => {
            *undo_armed = false;
            let same = verify_target_live(false);
            let drop_enter = !same && trigger_kc == KVK_RETURN;
            if same || !drop_enter {
                let _ = send_replacement(0, "", Some(trigger_kc));
            }
            drain_queued_and_replay(consumers, engine, drop_enter || !same);
            tap_shared.finish_replay(hold_id);
        }
        EngineAction::ConvertSelection => {
            *undo_armed = false;
            let _ = convert_selected_text(broker, engine.ru_variant());
            drain_queued_and_replay(consumers, engine, false);
            tap_shared.finish_replay(hold_id);
        }
        EngineAction::Replace(plan) => {
            // Safe v0.2.0 policy: skip plans that require hardware CapsLock toggling until
            // IOHIDSetModifierLockState is live-verified on physical Apple hardware.
            let blocking_mods = K_CG_EVENT_FLAG_MASK_CONTROL
                | K_CG_EVENT_FLAG_MASK_ALTERNATE
                | K_CG_EVENT_FLAG_MASK_COMMAND;
            let mut applied = false;

            if !plan.toggle_capslock
                && verify_target_live(true)
                && wait_for_modifiers_clear(
                    &tap_shared.live_flags,
                    blocking_mods,
                    Duration::from_millis(40),
                )
            {
                let mut layout_ok = true;
                if plan.switch_layout {
                    let pref = match plan.target_layout {
                        Layout::En => preferred_en_id.map(String::from),
                        Layout::Ru => preferred_ru_id.map(String::from),
                    };
                    let target = plan.target_layout;
                    layout_ok = broker
                        .run_sync(move || select_layout_main(target, pref.as_deref()))
                        .ok()
                        .and_then(|r| r.ok())
                        .flatten()
                        .is_some();
                }

                // Re-verify target app, window, AX field, and hold epoch RIGHT BEFORE posting Backspace!
                if layout_ok && verify_target_live(true) {
                    let trig_kc = plan.trigger.and_then(trigger_to_macos_keycode);
                    applied = send_replacement(plan.backspaces, &plan.replacement_text, trig_kc);
                }
            }

            if !applied {
                engine.rollback_unconfirmed_replacement(layout_before);
                *undo_armed = false;
                let same = verify_target_live(false);
                if same && !plan.is_manual && trigger_kc == KVK_SPACE {
                    let _ = send_replacement(0, "", Some(KVK_SPACE));
                }
                drain_queued_and_replay(consumers, engine, !same || trigger_kc == KVK_RETURN);
            } else {
                *undo_armed = plan.trigger == Some(PhysicalKey::Space) && !plan.is_manual;
                drain_queued_and_replay(consumers, engine, false);
            }
            tap_shared.finish_replay(hold_id);
        }
        EngineAction::Undo(plan) => {
            *undo_armed = false;
            let blocking_mods = K_CG_EVENT_FLAG_MASK_CONTROL
                | K_CG_EVENT_FLAG_MASK_ALTERNATE
                | K_CG_EVENT_FLAG_MASK_COMMAND;

            if !plan.toggle_capslock
                && verify_target_live(true)
                && wait_for_modifiers_clear(
                    &tap_shared.live_flags,
                    blocking_mods,
                    Duration::from_millis(40),
                )
            {
                let pref = match plan.target_layout {
                    Layout::En => preferred_en_id.map(String::from),
                    Layout::Ru => preferred_ru_id.map(String::from),
                };
                let target = plan.target_layout;
                let _ = broker.run_sync(move || select_layout_main(target, pref.as_deref()));

                if verify_target_live(true) {
                    let trig_kc = plan.trigger.and_then(trigger_to_macos_keycode);
                    let ok = send_replacement(plan.backspaces, &plan.restore_text, trig_kc);
                    if ok && plan.persist_ignore_word.is_some() {
                        let _ = engine.config().save(&RaskladConfig::default_path());
                    }
                }
            }
            drain_queued_and_replay(consumers, engine, false);
            tap_shared.finish_replay(hold_id);
        }
    }
}

fn release_hold_pass(
    hold_id: u64,
    trigger_kc: u16,
    tap_shared: &TapShared,
    consumers: &mut TapConsumers,
    engine: &mut Engine,
    drop_enter: bool,
) {
    if !drop_enter || trigger_kc != KVK_RETURN {
        let _ = send_replacement(0, "", Some(trigger_kc));
    }
    drain_queued_and_replay(consumers, engine, drop_enter);
    tap_shared.finish_replay(hold_id);
}

fn drain_queued_discard(consumers: &mut TapConsumers) {
    while consumers.queue_rx.pop().is_ok() {}
}

fn drain_queued_and_replay(consumers: &mut TapConsumers, engine: &mut Engine, drop_enter: bool) {
    let mut batch: Vec<QueuedMacKey> = Vec::new();
    while let Ok(q) = consumers.queue_rx.pop() {
        batch.push(q);
    }
    if batch.is_empty() {
        return;
    }
    send_queued_keys(&batch, drop_enter);
    let now = Instant::now();
    for q in batch {
        if drop_enter && q.keycode == KVK_RETURN {
            continue;
        }
        let key = PhysicalKey::from_macos_keycode(q.keycode);
        if !q.is_up {
            let _ = engine.on_key_down(key, ModifierState::default(), now);
        } else {
            let _ = engine.on_key_up(key, now);
        }
    }
}

fn compute_policy_bits(
    engine: &Engine,
    focus: &MacFocusSnapshot,
    layout_supported: bool,
    undo_armed: bool,
) -> u32 {
    if !layout_supported
        || focus.secure_input
        || engine.is_paused()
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
    if cfg.undo_on_immediate_backspace && undo_armed {
        bits |= POLICY_HOLD_BACKSPACE_UNDO;
    }
    if cfg.undo_hotkey == "ctrl_shift_z" && undo_armed {
        bits |= POLICY_HOLD_CTRL_SHIFT_Z;
    }
    if cfg.manual_hotkey == "ctrl_shift_space" {
        bits |= POLICY_HOLD_CTRL_SHIFT_SPACE;
    }
    if bits != 0 {
        bits |= POLICY_ACTIVE;
    }
    bits
}

fn compute_degraded_reason(
    installed: &crate::layout::InstalledSources,
    tap_enabled: bool,
    active_src: &ActiveLayoutSource,
) -> Option<String> {
    if !is_ax_trusted() {
        return Some(
            "Accessibility permission missing (System Settings -> Privacy & Security -> Accessibility)"
                .into(),
        );
    }
    if !tap_enabled {
        return Some(
            "CGEventTap disabled (check Accessibility & Input Monitoring permissions)".into(),
        );
    }
    if installed.en_ids.is_empty() || installed.ru_ids.is_empty() {
        return Some(
            "Enable both US/ABC and Russian (or Russian - PC) keyboard input sources in macOS Settings"
                .into(),
        );
    }
    if let ActiveLayoutSource::Unsupported { source_id } = active_src {
        return Some(format!(
            "active input source unsupported (pass-through): {source_id}"
        ));
    }
    None
}

/// Non-prompting macOS diagnostics for `rasklad doctor` (NEVER triggers TCC permission dialogs!).
pub fn print_macos_diagnostics() {
    let ax = is_ax_trusted();
    let listen = unsafe { CGPreflightListenEventAccess() != 0 };
    let post = unsafe { CGPreflightPostEventAccess() != 0 };
    let secure = is_secure_input_enabled();
    let installed = list_supported_sources_main();
    let active = current_input_source_main();

    println!(
        "platform:    macos | ax_trusted={ax} | listen_events={listen} | post_events={post} | secure_input={secure}"
    );
    println!(
        "layouts:     en={:?} | ru={:?}",
        installed.en_ids, installed.ru_ids
    );
    println!("active_tis:  {active:?}");
    println!("socket:      {}", agent_control_socket_path().display());

    if !ax || !listen || !post {
        println!("warning:     grant Accessibility & Input Monitoring to the installed rasklad binary in System Settings -> Privacy & Security");
        println!(
            "note:        Terminal CLI and LaunchAgent may have separate macOS TCC trust entries."
        );
    }
    if installed.en_ids.is_empty() || installed.ru_ids.is_empty() {
        println!("warning:     enable both English (US/ABC) and Russian (Russian / Russian - PC) in System Settings -> Keyboard -> Input Sources");
    }

    if let Ok(ControlResponse::Status(s)) = send_control_request(&ControlRequest::GetStatus) {
        println!(
            "agent:       running | paused={} | layout={} ({}) | profile={:?} | field={:?} | corrections={}",
            s.paused,
            s.layout.code(),
            s.layout_source_id.as_deref().unwrap_or("?"),
            s.profile,
            s.field_state,
            s.total_corrections
        );
        if let Some(ref reason) = s.degraded_reason {
            println!("agent_note:  {reason}");
        }
    } else {
        println!("agent:       not running");
    }
}
