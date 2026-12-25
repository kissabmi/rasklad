//! macOS agent coordinator (3-executor architecture):
//! 1. Main thread: `NSApplication` (`Accessory`), `NSStatusBar` menu, Carbon TIS, `NSWorkspace`, `NSPasteboard`.
//! 2. Tap thread: 0-ms lock-free `CGEventTap` + 30 ms `CFRunLoopTimer` watchdog + TCC retry loop.
//! 3. Worker thread: owns `Engine` exclusively, consumes lock-free `rtrb` ring buffers,
//!    probes live Secure Input + `CFEqual`-verified AX focus, coordinates TIS layout switch +
//!    `CGEvent` injection, and strictly rolls back unconfirmed mutations.

use crate::control::{
    send_control_request, spawn_control_server, ControlMessage, CANCEL_STATE_CANCELLED,
};
use crate::ffi::{
    CGEventFlags, CGPreflightListenEventAccess, CGPreflightPostEventAccess,
    K_CG_EVENT_FLAG_MASK_ALTERNATE, K_CG_EVENT_FLAG_MASK_COMMAND, K_CG_EVENT_FLAG_MASK_CONTROL,
};
use crate::focus::{
    has_non_empty_ax_selection, is_ax_trusted, is_secure_input_enabled, probe_focus_ax,
    MacFocusSnapshot,
};
use crate::inject::{
    send_passthrough_key, send_queued_keys, send_replacement, trigger_to_macos_keycode,
    wait_for_modifiers_clear, QueuedMacKey,
};
use crate::layout::{
    classify_tis_id, current_input_source_main, list_supported_sources_main, select_layout_main,
    ActiveLayoutSource,
};
use crate::logic::{
    prepare_macos_replace_injection, prepare_macos_undo_injection, KVK_LSHIFT_CODE, KVK_RSHIFT_CODE,
};
use crate::selection::convert_selected_text;
use crate::tap::{
    create_tap_channels, mods_from_cg_flags, run_tap_thread, TapConsumers, TapEvent, TapShared,
    POLICY_ACTIVE, POLICY_HOLD_BACKSPACE_UNDO, POLICY_HOLD_CTRL_SHIFT_SPACE,
    POLICY_HOLD_CTRL_SHIFT_Z, POLICY_HOLD_DOUBLE_SHIFT, POLICY_HOLD_SPACE,
};
use crate::tray::{query_frontmost_app_main, run_main_app_loop, update_menu_bar, MainThreadBroker};
use rasklad_core::{
    load_undo_once_words, save_undo_once_words, AppProfile, Engine, EngineAction, FieldState,
    LanguageModels, Layout, PhysicalKey, RaskladConfig,
};
use rasklad_ipc::{agent_control_socket_path, AgentStatus, ControlRequest, ControlResponse};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const KVK_RETURN: u16 = 0x24;
const KVK_SPACE: u16 = 0x31;
const KVK_BACKSPACE: u16 = 0x33;

pub struct MacAgentOptions {
    pub no_tray: bool,
}

pub fn run_agent(opts: MacAgentOptions) -> Result<(), String> {
    // 1. Pre-warm embedded FST & 2-/3-gram models BEFORE installing CGEventTap!
    let _ = LanguageModels::global();

    let config_path = RaskladConfig::default_path();
    let undo_state_path = RaskladConfig::undo_state_path_for(&config_path);
    let config = RaskladConfig::load_or_default(&config_path)
        .map_err(|e| format!("failed to load config {}: {e}", config_path.display()))?;
    let show_tray = config.show_tray && !opts.no_tray;

    // 2. Inspect initial TIS input sources & frontmost app right here on the main thread.
    let installed = list_supported_sources_main();
    let active_src = current_input_source_main();
    let (initial_layout, initial_source_id) = match &active_src {
        ActiveLayoutSource::Supported {
            layout, source_id, ..
        } => (*layout, Some(source_id.clone())),
        ActiveLayoutSource::Unsupported { source_id } => (Layout::En, Some(source_id.clone())),
        ActiveLayoutSource::Unknown => (Layout::En, Some("unknown".into())),
    };

    // Determine initial Russian variant from active RU source OR installed RU TIS ID
    // (critical when starting in US/ABC with Apple Russian enabled!).
    let initial_ru_variant = match &active_src {
        ActiveLayoutSource::Supported {
            layout: Layout::Ru,
            ru_variant,
            ..
        } => *ru_variant,
        _ => installed.effective_ru_variant(None),
    };

    let (init_pid, init_bundle) = query_frontmost_app_main();
    let initial_focus = probe_focus_ax(init_pid, init_bundle);

    // Hold Enter stays disabled (`can_hold_enter = false`) on macOS until live Mac verification.
    let mut engine = Engine::new(config.clone(), initial_layout, false);
    if engine.config().auto_learn_on_undo {
        engine.seed_prior_undo_words(load_undo_once_words(&undo_state_path));
    }
    engine.set_ru_variant(initial_ru_variant);
    engine.set_focus(
        initial_focus.bundle_id.as_deref(),
        initial_focus.field_state,
    );

    let degraded_reason = compute_degraded_reason(&installed, true, &active_src);

    let (ctrl_tx, ctrl_rx) = mpsc::channel::<ControlMessage>();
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
        let prod = producers_opt.take().unwrap();
        let tap_sh = Arc::clone(&tap_shared_for_thread);
        tap_handle = thread::Builder::new()
            .name("rasklad-mac-tap".into())
            .spawn(move || {
                run_tap_thread(tap_sh, prod);
            })
            .ok();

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

    // Main run loop returned cleanly -> assert global shutdown BEFORE joining threads!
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
    ctrl_rx: Receiver<ControlMessage>,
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

    let config_path = RaskladConfig::default_path();
    let undo_state_path = RaskladConfig::undo_state_path_for(&config_path);
    let mut undo_armed = false;
    let mut last_closed_hold_id: u64 = 0;
    let mut last_poll = Instant::now();
    let mut last_tray_key: (String, bool, Option<String>) = (String::new(), false, None);

    let layout_supported = matches!(active_src, ActiveLayoutSource::Supported { .. });
    tap_shared.set_policy_bits(compute_policy_bits(
        &engine,
        &live_focus,
        layout_supported,
        undo_armed,
    ));

    while !tap_shared.shutdown.load(Ordering::Acquire) {
        // 1. Drain CLI / menu bar control messages.
        while let Ok(msg) = ctrl_rx.try_recv() {
            match msg.request {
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
                    if let Ok(new_cfg) = RaskladConfig::load_or_default(&config_path) {
                        let learn = new_cfg.auto_learn_on_undo;
                        engine.update_config(new_cfg, live_focus.bundle_id.as_deref());
                        if learn {
                            engine.seed_prior_undo_words(load_undo_once_words(&undo_state_path));
                        }
                        undo_armed = false;
                    }
                }
                ControlRequest::ConvertSelection => {
                    if msg
                        .cancel_state
                        .as_ref()
                        .is_some_and(|c| c.load(Ordering::Acquire) == CANCEL_STATE_CANCELLED)
                    {
                        continue;
                    }
                    // Suspend new trigger holds AND close/drain any already-active hold BEFORE
                    // running synchronous clipboard conversion (which is checked before tap
                    // events in this loop) so the 220 ms watchdog NEVER drops queued keys!
                    tap_shared.set_policy_bits(0);
                    release_active_hold_before_blocking_op(
                        &tap_shared,
                        &mut consumers,
                        &mut engine,
                        &mut undo_armed,
                        &mut last_closed_hold_id,
                    );
                    let res = convert_selected_text(
                        &broker,
                        engine.config(),
                        engine.ru_variant(),
                        None,
                        msg.cancel_state.as_deref(),
                    );
                    if let Some(reply_tx) = msg.reply {
                        let resp = match res {
                            Ok(converted) => ControlResponse::Ok {
                                message: format!("converted ({} chars)", converted.chars().count()),
                            },
                            Err(e) => ControlResponse::Error { message: e },
                        };
                        let _ = reply_tx.send(resp);
                    }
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
                    drain_queued_discard_all(&mut consumers);
                }
                TapEvent::HoldTimedOut { hold_id } => {
                    engine.clear_all_buffers();
                    undo_armed = false;
                    // Only replay queued keys for this timed-out hold if target focus did NOT change!
                    let cur_epoch = tap_shared.focus_epoch.load(Ordering::Acquire);
                    let same = verify_target_only(&broker, &live_focus);
                    if same {
                        drain_queued_and_replay_safe(
                            &mut consumers,
                            hold_id,
                            cur_epoch,
                            &mut engine,
                            true,
                        );
                    } else {
                        drain_queued_discard_for(&mut consumers, hold_id);
                    }
                    last_closed_hold_id = last_closed_hold_id.max(hold_id);
                }
                TapEvent::Key {
                    keycode,
                    is_down,
                    is_repeat,
                    mods,
                    raw_flags,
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
                        if let Some(hid) = hold_id {
                            let same = verify_target_only(&broker, &live_focus);
                            close_hold_passthrough(
                                hid,
                                focus_epoch,
                                keycode,
                                raw_flags,
                                same,
                                false,
                                &tap_shared,
                                &mut consumers,
                                &mut engine,
                            );
                            last_closed_hold_id = last_closed_hold_id.max(hid);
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
                            raw_flags,
                            layout_before,
                            &mut active_src,
                            action,
                            &mut engine,
                            &live_focus,
                            &tap_shared,
                            &mut consumers,
                            &broker,
                            preferred_en_id.as_deref(),
                            preferred_ru_id.as_deref(),
                            &mut undo_armed,
                            &config_path,
                            &undo_state_path,
                        );
                        last_closed_hold_id = last_closed_hold_id.max(hid);
                    } else {
                        match action {
                            EngineAction::Pass => {}
                            EngineAction::ConvertSelection => {
                                tap_shared.set_policy_bits(0);
                                release_active_hold_before_blocking_op(
                                    &tap_shared,
                                    &mut consumers,
                                    &mut engine,
                                    &mut undo_armed,
                                    &mut last_closed_hold_id,
                                );
                                let _ = convert_selected_text(
                                    &broker,
                                    engine.config(),
                                    engine.ru_variant(),
                                    Some(&live_focus),
                                    None,
                                );
                            }
                            EngineAction::Replace(_) => {
                                // Unheld event cannot perform replacement -> roll back Engine
                                // immediately so layout, counter, and Undo snapshot stay exact!
                                engine.rollback_unconfirmed_replacement(layout_before);
                                undo_armed = false;
                            }
                            EngineAction::Undo(_) => {
                                // Unheld event cannot perform Undo -> restore layout & undo ignore learning
                                // WITHOUT decrementing total_corrections!
                                engine.rollback_unconfirmed_undo(layout_before, false);
                                undo_armed = false;
                            }
                        }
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

        // 2b. Rescue ONLY late-arriving queued physical keys from ALREADY-CLOSED holds
        // (`q.hold_id <= last_closed_hold_id`), NEVER touching keys queued for a newer active hold!
        if last_closed_hold_id > 0
            && consumers
                .queue_rx
                .peek()
                .is_ok_and(|q| q.hold_id <= last_closed_hold_id)
        {
            let cur_epoch = tap_shared.focus_epoch.load(Ordering::Acquire);
            let same = verify_target_only(&broker, &live_focus)
                && tap_shared.focus_epoch.load(Ordering::Acquire) == cur_epoch;
            rescue_orphaned_queued_keys(
                &mut consumers,
                last_closed_hold_id,
                cur_epoch,
                same,
                &mut engine,
            );
        }

        // 3. Periodically refresh Secure Input, AX focus, TIS input source, status, and menu bar.
        if last_poll.elapsed() >= Duration::from_millis(60) {
            if let Ok((pid, bundle)) = broker.frontmost_app() {
                let next_focus = probe_focus_ax(pid, bundle);
                if !next_focus.same_identity_for_poll(&live_focus) {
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
                                let eff_ru = if *layout == Layout::Ru {
                                    *ru_variant
                                } else {
                                    installed.effective_ru_variant(preferred_ru_id.as_deref())
                                };
                                engine.set_ru_variant(eff_ru);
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
                    } else {
                        let eff_ru = installed.effective_ru_variant(preferred_ru_id.as_deref());
                        engine.set_ru_variant(eff_ru);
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
            let src_id_str = active_src
                .source_id()
                .map(String::from)
                .or_else(|| Some("unknown".into()));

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
    trigger_flags: CGEventFlags,
    layout_before: Layout,
    active_src: &mut ActiveLayoutSource,
    action: EngineAction,
    engine: &mut Engine,
    expected_focus: &MacFocusSnapshot,
    tap_shared: &TapShared,
    consumers: &mut TapConsumers,
    broker: &MainThreadBroker,
    preferred_en_id: Option<&str>,
    preferred_ru_id: Option<&str>,
    undo_armed: &mut bool,
    config_path: &Path,
    undo_state_path: &Path,
) {
    let hold_still_active = || -> bool {
        tap_shared.active_hold_id.load(Ordering::Acquire) == hold_id
            && tap_shared.focus_epoch.load(Ordering::Acquire) == hold_epoch
    };

    let strict_pwd = engine.config().strict_password_guard;
    let verify_target_live = |check_password: bool| -> Option<MacFocusSnapshot> {
        if !hold_still_active() || is_secure_input_enabled() {
            return None;
        }
        let (pid, bundle) = broker.frontmost_app().ok()?;
        let live = probe_focus_ax(pid, bundle);
        // Re-check epoch & Secure Input AFTER potentially blocking main-thread/AX calls so
        // an in-field mouse click that moved the caret during AX IPC always aborts Backspace!
        if !hold_still_active() || is_secure_input_enabled() {
            return None;
        }
        if !expected_focus.same_target(&live) {
            return None;
        }
        if check_password
            && (live.field_state == FieldState::Password
                || (strict_pwd && live.field_state != FieldState::EditableNormal))
        {
            return None;
        }
        Some(live)
    };

    let blocking_mods = K_CG_EVENT_FLAG_MASK_CONTROL
        | K_CG_EVENT_FLAG_MASK_ALTERNATE
        | K_CG_EVENT_FLAG_MASK_COMMAND;

    match action {
        EngineAction::Pass => {
            *undo_armed = false;
            let same = verify_target_live(false).is_some();
            close_hold_passthrough(
                hold_id,
                hold_epoch,
                trigger_kc,
                trigger_flags,
                same,
                false,
                tap_shared,
                consumers,
                engine,
            );
        }
        EngineAction::ConvertSelection => {
            *undo_armed = false;
            // 1. Instant non-blocking validity check while hold is active (ZERO slow AX IPC
            //    under the 220 ms hold watchdog!).
            let still_valid_fast = hold_still_active() && !is_secure_input_enabled();
            let editable_ok = expected_focus.field_state != FieldState::Password
                && (!strict_pwd || expected_focus.field_state == FieldState::EditableNormal);
            let bound_focus = (still_valid_fast && editable_ok).then(|| expected_focus.clone());

            // 2. Suspend new trigger holds FIRST, then immediately release/drain the active hold
            //    queue BEFORE any blocking AXSelectedText / clipboard I/O so neither a slow AX
            //    timeout nor the 250 ms paste wait can ever trigger the 220 ms watchdog!
            //    Pass `drop_enter = true` because focus was not verified via synchronous AX here,
            //    so a queued Enter can NEVER leak into a programmatically focused window.
            tap_shared.set_policy_bits(0);
            finish_hold_drain(
                hold_id,
                still_valid_fast,
                tap_shared,
                consumers,
                engine,
                true,
            );

            // 3. Re-verify focus_epoch & Secure Input AFTER closing hold, then read & convert
            //    `AXSelectedText` strictly bound to the verified `MacFocusSnapshot` (`CFEqual`).
            if let Some(bound) = bound_focus {
                if tap_shared.focus_epoch.load(Ordering::Acquire) == hold_epoch
                    && !is_secure_input_enabled()
                {
                    let _ = convert_selected_text(
                        broker,
                        engine.config(),
                        engine.ru_variant(),
                        Some(&bound),
                        None,
                    );
                }
            }
        }
        EngineAction::Replace(plan) => {
            let mut applied = false;
            let expected_src_before = active_src.source_id().map(String::from);
            let mut switched_source_id: Option<String> = None;

            // Verify live TIS ID matches our expected source BEFORE switching (catches manual switch between polls).
            let tis_matches_before = expected_src_before.as_deref().is_some_and(|exp_id| {
                broker
                    .run_sync(current_input_source_main)
                    .ok()
                    .and_then(|s| s.source_id().map(String::from))
                    .as_deref()
                    == Some(exp_id)
            });

            // Hardware CapsLock toggle is intentionally skipped on macOS (`send_replacement` emits
            // exact Unicode text with flags=0), so Inverted-CapsLock fixes (`plan.toggle_capslock`)
            // still apply cleanly instead of cancelling the whole replacement.
            let mac_inject = prepare_macos_replace_injection(&plan);
            if tis_matches_before
                && verify_target_live(true).is_some()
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
                    switched_source_id = broker
                        .run_sync(move || select_layout_main(target, pref.as_deref()))
                        .ok()
                        .and_then(|r| r.ok())
                        .flatten();
                    layout_ok = switched_source_id.is_some();
                }

                // Re-verify confirmed empty AX selection (fail-closed!), THEN re-check clear modifiers,
                // Secure Input, and focus_epoch AFTER the blocking AX call right before Backspace!
                if layout_ok {
                    if let Some(live_now) = verify_target_live(true) {
                        let no_selection = has_non_empty_ax_selection(&live_now) == Some(false);
                        let mods_clear =
                            (tap_shared.live_flags.load(Ordering::Acquire) & blocking_mods) == 0;
                        if no_selection
                            && mods_clear
                            && !is_secure_input_enabled()
                            && hold_still_active()
                        {
                            let trig_kc = mac_inject.trigger.and_then(trigger_to_macos_keycode);
                            applied =
                                send_replacement(mac_inject.backspaces, mac_inject.text, trig_kc);
                        }
                    }
                }
            }

            if !applied {
                // If we already switched TIS before aborting, restore the previous layout best-effort
                // and synchronize `active_src` with the real OS input source!
                if switched_source_id.is_some() {
                    let prev_id = expected_src_before.clone();
                    let _ = broker
                        .run_sync(move || select_layout_main(layout_before, prev_id.as_deref()));
                    if let Ok(real_src) = broker.run_sync(current_input_source_main) {
                        *active_src = real_src;
                    }
                }
                engine.rollback_unconfirmed_replacement(layout_before);
                *undo_armed = false;
                let same = verify_target_live(false).is_some();
                if same && !plan.is_manual && trigger_kc == KVK_SPACE {
                    let _ = send_passthrough_key(trigger_kc, trigger_flags);
                }
                finish_hold_drain(
                    hold_id,
                    same,
                    tap_shared,
                    consumers,
                    engine,
                    trigger_kc == KVK_RETURN,
                );
            } else {
                if let Some(new_id) = switched_source_id {
                    let ru_variant = classify_tis_id(&new_id)
                        .map(|(_, v)| v)
                        .unwrap_or_else(|| engine.ru_variant());
                    *active_src = ActiveLayoutSource::Supported {
                        layout: plan.target_layout,
                        ru_variant,
                        source_id: new_id,
                    };
                }
                *undo_armed = plan.trigger == Some(PhysicalKey::Space) && !plan.is_manual;
                let same = verify_target_live(false).is_some();
                finish_hold_drain(hold_id, same, tap_shared, consumers, engine, false);
            }
        }
        EngineAction::Undo(plan) => {
            *undo_armed = false;
            let mut applied = false;
            let expected_src_before = active_src.source_id().map(String::from);
            let mut switched_source_id: Option<String> = None;

            // Verify live TIS ID matches our expected source BEFORE switching back!
            let tis_matches_before = expected_src_before.as_deref().is_some_and(|exp_id| {
                broker
                    .run_sync(current_input_source_main)
                    .ok()
                    .and_then(|s| s.source_id().map(String::from))
                    .as_deref()
                    == Some(exp_id)
            });

            // Hardware CapsLock toggle is skipped on macOS; Undo still restores text and layout.
            let mac_undo = prepare_macos_undo_injection(&plan);
            if tis_matches_before
                && verify_target_live(true).is_some()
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
                switched_source_id = broker
                    .run_sync(move || select_layout_main(target, pref.as_deref()))
                    .ok()
                    .and_then(|r| r.ok())
                    .flatten();

                if switched_source_id.is_some() {
                    if let Some(live_now) = verify_target_live(true) {
                        let no_selection = has_non_empty_ax_selection(&live_now) == Some(false);
                        let mods_clear =
                            (tap_shared.live_flags.load(Ordering::Acquire) & blocking_mods) == 0;
                        if no_selection
                            && mods_clear
                            && !is_secure_input_enabled()
                            && hold_still_active()
                        {
                            let trig_kc = mac_undo.trigger.and_then(trigger_to_macos_keycode);
                            applied = send_replacement(mac_undo.backspaces, mac_undo.text, trig_kc);
                            if applied {
                                if let Some(ref w) = plan.persist_ignore_word {
                                    match engine.config().save(config_path) {
                                        Ok(()) => {
                                            let _ = save_undo_once_words(
                                                undo_state_path,
                                                &engine.undo_once_words(),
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
                                    let _ = save_undo_once_words(
                                        undo_state_path,
                                        &engine.undo_once_words(),
                                    );
                                }
                            }
                        }
                    }
                }
            }

            if !applied {
                if switched_source_id.is_some() {
                    let prev_id = expected_src_before.clone();
                    let _ = broker
                        .run_sync(move || select_layout_main(layout_before, prev_id.as_deref()));
                    if let Ok(real_src) = broker.run_sync(current_input_source_main) {
                        *active_src = real_src;
                    }
                }
                engine.rollback_unconfirmed_undo(layout_before, false);
                let same = verify_target_live(false).is_some();
                // Restore swallowed Backspace ONLY to the same verified target!
                if same && trigger_kc == KVK_BACKSPACE {
                    let _ = send_passthrough_key(trigger_kc, trigger_flags);
                }
                finish_hold_drain(hold_id, same, tap_shared, consumers, engine, true);
            } else {
                if let Some(new_id) = switched_source_id {
                    let ru_variant = classify_tis_id(&new_id)
                        .map(|(_, v)| v)
                        .unwrap_or_else(|| engine.ru_variant());
                    *active_src = ActiveLayoutSource::Supported {
                        layout: plan.target_layout,
                        ru_variant,
                        source_id: new_id,
                    };
                }
                let same = verify_target_live(false).is_some();
                finish_hold_drain(hold_id, same, tap_shared, consumers, engine, false);
            }
        }
    }
}

fn verify_target_only(broker: &MainThreadBroker, expected: &MacFocusSnapshot) -> bool {
    if is_secure_input_enabled() {
        return false;
    }
    let Ok((pid, bundle)) = broker.frontmost_app() else {
        return false;
    };
    let live = probe_focus_ax(pid, bundle);
    expected.same_target(&live)
}

/// Before running a long synchronous operation (e.g. IPC `ControlRequest::ConvertSelection`
/// processed ahead of tap events), ensure any already-active hold is cleanly passed through and
/// closed WITHOUT performing synchronous AX IPC before closing the hold, so the 220 ms tap
/// watchdog cannot expire and drop suppressed keys.
fn release_active_hold_before_blocking_op(
    tap_shared: &TapShared,
    consumers: &mut TapConsumers,
    engine: &mut Engine,
    undo_armed: &mut bool,
    last_closed_hold_id: &mut u64,
) {
    // Wait briefly (<= 2 ms) for any in-flight 0-ms `tap_callback` that may have observed
    // non-zero `policy_bits` right before `set_policy_bits(0)` to finish publishing to `event_rx`.
    let spin_deadline = Instant::now() + Duration::from_millis(2);
    while tap_shared.tap_in_cb.load(Ordering::SeqCst) && Instant::now() < spin_deadline {
        std::hint::spin_loop();
    }
    if tap_shared.active_hold_id.load(Ordering::SeqCst) == 0 {
        return;
    }

    while let Ok(ev) = consumers.event_rx.pop() {
        match ev {
            TapEvent::PointerClick | TapEvent::ForeignSyntheticReset => {
                engine.on_pointer_or_external_reset();
                *undo_armed = false;
            }
            TapEvent::TapDisabled { .. } => {
                engine.clear_all_buffers();
                *undo_armed = false;
                drain_queued_discard_all(consumers);
            }
            TapEvent::HoldTimedOut { hold_id } => {
                engine.clear_all_buffers();
                *undo_armed = false;
                // Do not perform synchronous AX IPC here; hold already timed out, so discard
                // stale queued keys safely before the blocking operation begins.
                drain_queued_discard_for(consumers, hold_id);
                *last_closed_hold_id = (*last_closed_hold_id).max(hold_id);
            }
            TapEvent::Key {
                keycode,
                is_down,
                is_repeat,
                mods,
                raw_flags,
                secondary_fn,
                hold_id,
                focus_epoch,
                at,
            } => {
                if let Some(hid) = hold_id {
                    // Instant non-blocking validity check (ZERO AX IPC before closing hold):
                    // verify `active_hold_id` is still `hid` AND `focus_epoch` is unchanged.
                    let still_valid = tap_shared.active_hold_id.load(Ordering::Acquire) == hid
                        && tap_shared.focus_epoch.load(Ordering::Acquire) == focus_epoch
                        && !is_secure_input_enabled();
                    if mods.ctrl && mods.shift {
                        finish_hold_drain(hid, still_valid, tap_shared, consumers, engine, true);
                    } else {
                        close_hold_passthrough(
                            hid,
                            focus_epoch,
                            keycode,
                            raw_flags,
                            still_valid,
                            true,
                            tap_shared,
                            consumers,
                            engine,
                        );
                    }
                    *undo_armed = false;
                    *last_closed_hold_id = (*last_closed_hold_id).max(hid);
                } else if is_repeat || secondary_fn {
                    engine.clear_all_buffers();
                    *undo_armed = false;
                } else {
                    let key = PhysicalKey::from_macos_keycode(keycode);
                    let layout_before = engine.layout();
                    let act = if is_down {
                        engine.on_key_down(key, mods, at)
                    } else {
                        engine.on_key_up(key, at)
                    };
                    match act {
                        EngineAction::Replace(_) => {
                            engine.rollback_unconfirmed_replacement(layout_before);
                            *undo_armed = false;
                        }
                        EngineAction::Undo(_) => {
                            engine.rollback_unconfirmed_undo(layout_before, false);
                            *undo_armed = false;
                        }
                        EngineAction::Pass | EngineAction::ConvertSelection => {}
                    }
                }
            }
        }
    }

    // Defensive fallback if `active_hold_id` is still set (e.g. event ring dropped its key):
    // close & discard without blocking AX IPC and never leak Enter.
    let rem_hid = tap_shared.active_hold_id.load(Ordering::SeqCst);
    if rem_hid != 0 {
        finish_hold_drain(rem_hid, false, tap_shared, consumers, engine, true);
        *undo_armed = false;
        *last_closed_hold_id = (*last_closed_hold_id).max(rem_hid);
    }
}

#[allow(clippy::too_many_arguments)]
fn close_hold_passthrough(
    hold_id: u64,
    hold_epoch: u64,
    trigger_kc: u16,
    trigger_flags: CGEventFlags,
    same_target: bool,
    force_drop_enter: bool,
    tap_shared: &TapShared,
    consumers: &mut TapConsumers,
    engine: &mut Engine,
) {
    let hold_still_active = tap_shared.active_hold_id.load(Ordering::Acquire) == hold_id
        && tap_shared.focus_epoch.load(Ordering::Acquire) == hold_epoch;
    let can_emit = same_target && hold_still_active && !is_secure_input_enabled();
    let drop_enter = force_drop_enter || !can_emit || trigger_kc == KVK_RETURN;
    let is_shift_keyup_hold = trigger_kc == KVK_LSHIFT_CODE || trigger_kc == KVK_RSHIFT_CODE;
    if can_emit && !is_shift_keyup_hold && !(force_drop_enter && trigger_kc == KVK_RETURN) {
        let _ = send_passthrough_key(trigger_kc, trigger_flags);
    } else if !can_emit {
        engine.clear_all_buffers();
    }
    finish_hold_drain(hold_id, can_emit, tap_shared, consumers, engine, drop_enter);
}

/// Safely close a hold without dropping or reordering keys between the last pop and tap release:
/// 1. Perform initial FIFO drain while tap still queues incoming keys for `hold_id`.
/// 2. Mark `closing_hold_id = hold_id` (`SeqCst`) and wait (<= 2 ms) for any in-flight `tap_callback`
///    to finish pushing into `queue_tx`.
/// 3. Drain any final tail keys (and drop any stale `< hold_id` entries so queue head never stalls).
/// 4. Release `active_hold_id` and `closing_hold_id` via CAS (`finish_replay(hold_id)`).
fn finish_hold_drain(
    hold_id: u64,
    same_target: bool,
    tap_shared: &TapShared,
    consumers: &mut TapConsumers,
    engine: &mut Engine,
    drop_enter: bool,
) {
    let cur_epoch = tap_shared.focus_epoch.load(Ordering::Acquire);
    if same_target {
        drain_queued_and_replay_safe(consumers, hold_id, cur_epoch, engine, drop_enter);
    } else {
        drain_queued_discard_for(consumers, hold_id);
        engine.clear_all_buffers();
    }
    tap_shared.begin_closing_hold(hold_id);
    let post_epoch = tap_shared.focus_epoch.load(Ordering::Acquire);
    if same_target && post_epoch == cur_epoch {
        drain_queued_and_replay_safe(consumers, hold_id, post_epoch, engine, drop_enter);
    } else {
        drain_queued_discard_for(consumers, hold_id);
    }
    tap_shared.finish_replay(hold_id);
}

fn drain_queued_discard_all(consumers: &mut TapConsumers) {
    while consumers.queue_rx.pop().is_ok() {}
}

fn drain_queued_discard_for(consumers: &mut TapConsumers, hold_id: u64) {
    while let Ok(q) = consumers.queue_rx.peek() {
        if q.hold_id > hold_id {
            break;
        }
        let _ = consumers.queue_rx.pop();
    }
}

fn rescue_orphaned_queued_keys(
    consumers: &mut TapConsumers,
    max_closed_hold_id: u64,
    cur_epoch: u64,
    same_target: bool,
    engine: &mut Engine,
) {
    let mut replay_batch: Vec<QueuedMacKey> = Vec::new();
    while let Ok(q) = consumers.queue_rx.peek() {
        if q.hold_id > max_closed_hold_id {
            break;
        }
        if let Ok(item) = consumers.queue_rx.pop() {
            if same_target && item.focus_epoch == cur_epoch {
                replay_batch.push(item);
            }
        }
    }
    if replay_batch.is_empty() {
        return;
    }
    send_queued_keys(&replay_batch, false);
    let now = Instant::now();
    for q in replay_batch {
        let key = PhysicalKey::from_macos_keycode(q.keycode);
        let mods = mods_from_cg_flags(q.flags);
        let layout_before = engine.layout();
        let act = if !q.is_up {
            engine.on_key_down(key, mods, now)
        } else {
            engine.on_key_up(key, now)
        };
        match act {
            EngineAction::Replace(_) => engine.rollback_unconfirmed_replacement(layout_before),
            EngineAction::Undo(_) => engine.rollback_unconfirmed_undo(layout_before, false),
            EngineAction::Pass | EngineAction::ConvertSelection => {}
        }
    }
}

fn drain_queued_and_replay_safe(
    consumers: &mut TapConsumers,
    hold_id: u64,
    cur_epoch: u64,
    engine: &mut Engine,
    drop_enter: bool,
) {
    let mut batch: Vec<QueuedMacKey> = Vec::new();
    while let Ok(q) = consumers.queue_rx.peek() {
        if q.hold_id > hold_id {
            break;
        }
        if let Ok(item) = consumers.queue_rx.pop() {
            if item.hold_id == hold_id || item.focus_epoch == cur_epoch {
                batch.push(item);
            }
        }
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
        let mods = mods_from_cg_flags(q.flags);
        let layout_before = engine.layout();
        let act = if !q.is_up {
            engine.on_key_down(key, mods, now)
        } else {
            engine.on_key_up(key, now)
        };
        match act {
            EngineAction::Replace(_) => engine.rollback_unconfirmed_replacement(layout_before),
            EngineAction::Undo(_) => engine.rollback_unconfirmed_undo(layout_before, false),
            EngineAction::Pass | EngineAction::ConvertSelection => {}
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
        || !focus.ax_trusted
        || engine.is_paused()
        || engine.profile() == AppProfile::Disabled
        || engine.field_state() == FieldState::Password
        || (engine.config().strict_password_guard
            && engine.field_state() != FieldState::EditableNormal)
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
    match cfg.manual_hotkey.as_str() {
        "ctrl_shift_space" => bits |= POLICY_HOLD_CTRL_SHIFT_SPACE,
        "double_shift" => bits |= POLICY_HOLD_DOUBLE_SHIFT,
        _ => {}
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
