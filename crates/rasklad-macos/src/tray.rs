//! Main-thread macOS AppKit host (`NSApplication` with `Accessory` policy — no Dock icon!),
//! optional native `NSStatusBar` menu item, and synchronized `CFRunLoopSource` v0 `MainThreadBroker`.
//! - Single `Mutex<BrokerState>` guards `closed`, `queue`, `source: Option<CfOwned>`, and `main_rl`
//!   so `CFRunLoopSourceSignal` can NEVER race against invalidation/drop (zero UAF!), and shutdown
//!   immediately drains & drops pending jobs so worker `rx.recv()` never deadlocks.

use crate::control::ControlMessage;
use crate::ffi::{
    kCFRunLoopCommonModes, CFRunLoopAddSource, CFRunLoopGetMain, CFRunLoopRef,
    CFRunLoopRemoveSource, CFRunLoopSourceContext, CFRunLoopSourceCreate,
    CFRunLoopSourceInvalidate, CFRunLoopSourceSignal, CFRunLoopStop, CFRunLoopWakeUp, CFTypeRef,
    CfOwned,
};
use objc2::rc::Retained;
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSMenu, NSMenuItem, NSStatusBar, NSStatusItem,
    NSVariableStatusItemLength, NSWorkspace,
};
use objc2_foundation::{MainThreadMarker, NSObject, NSString};
use rasklad_core::RaskladConfig;
use rasklad_ipc::ControlRequest;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};

type MainJob = Box<dyn FnOnce(MainThreadMarker) + Send + 'static>;

struct BrokerState {
    closed: bool,
    queue: VecDeque<MainJob>,
    source: Option<CfOwned>,
    main_rl: usize, // CFRunLoopRef as usize
}

/// Handle cloned to worker threads for synchronous or asynchronous execution on the macOS main thread.
#[derive(Clone)]
pub struct MainThreadBroker {
    state: Arc<Mutex<BrokerState>>,
}

impl MainThreadBroker {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(BrokerState {
                closed: false,
                queue: VecDeque::with_capacity(32),
                source: None,
                main_rl: 0,
            })),
        }
    }

    pub fn run_sync<T, F>(&self, f: F) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        self.run_sync_mtm(move |_| f())
    }

    pub fn run_sync_mtm<T, F>(&self, f: F) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce(MainThreadMarker) -> T + Send + 'static,
    {
        if let Some(mtm) = MainThreadMarker::new() {
            return Ok(f(mtm));
        }
        let (tx, rx) = mpsc::sync_channel::<T>(1);
        self.post_mtm(move |mtm| {
            let _ = tx.send(f(mtm));
        })?;
        rx.recv()
            .map_err(|_| "macOS main thread loop exited before completing job".to_string())
    }

    /// Post an asynchronous closure to the macOS main thread, signaling the `CFRunLoopSource`
    /// while holding the state lock so `source` cannot be invalidated or freed concurrently.
    pub fn post_mtm<F>(&self, f: F) -> Result<(), String>
    where
        F: FnOnce(MainThreadMarker) + Send + 'static,
    {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "main thread broker lock poisoned".to_string())?;
        if guard.closed {
            return Err("main thread broker is closed".into());
        }
        let Some(src_ptr) = guard.source.as_ref().map(|src| src.as_mut_ptr()) else {
            return Err("main thread run loop not active".into());
        };
        let rl = guard.main_rl as CFRunLoopRef;
        if rl.is_null() {
            return Err("main thread run loop not active".into());
        }
        guard.queue.push_back(Box::new(f));
        unsafe {
            CFRunLoopSourceSignal(src_ptr);
            CFRunLoopWakeUp(rl);
        }
        Ok(())
    }

    pub fn frontmost_app(&self) -> Result<(i32, Option<String>), String> {
        self.run_sync(query_frontmost_app_main)
    }

    pub fn request_stop_app(&self) {
        let _ = self.post_mtm(|mtm| {
            let app = NSApplication::sharedApplication(mtm);
            app.stop(None);
            unsafe {
                let rl = CFRunLoopGetMain();
                CFRunLoopStop(rl);
                CFRunLoopWakeUp(rl);
            }
        });
    }
}

impl Default for MainThreadBroker {
    fn default() -> Self {
        Self::new()
    }
}

pub fn query_frontmost_app_main() -> (i32, Option<String>) {
    let ws = NSWorkspace::sharedWorkspace();
    let Some(app) = ws.frontmostApplication() else {
        return (0, None);
    };
    let pid = app.processIdentifier();
    let bundle = app.bundleIdentifier().map(|s| s.to_string());
    (pid, bundle)
}

struct MenuTargetIvars {
    ctrl_tx: Sender<ControlMessage>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "RaskladMenuTarget"]
    #[ivars = MenuTargetIvars]
    struct MenuTarget;

    impl MenuTarget {
        #[unsafe(method(onTogglePause:))]
        fn on_toggle_pause(&self, _sender: *mut NSObject) {
            let _ = self.ivars().ctrl_tx.send(ControlMessage {
                request: ControlRequest::TogglePaused,
                reply: None,
                cancel_state: None,
            });
        }

        #[unsafe(method(onConvertSelection:))]
        fn on_convert_selection(&self, _sender: *mut NSObject) {
            let _ = self.ivars().ctrl_tx.send(ControlMessage {
                request: ControlRequest::ConvertSelection,
                reply: None,
                cancel_state: None,
            });
        }

        #[unsafe(method(onIgnoreApp:))]
        fn on_ignore_app(&self, _sender: *mut NSObject) {
            let _ = self.ivars().ctrl_tx.send(ControlMessage {
                request: ControlRequest::IgnoreActiveApp,
                reply: None,
                cancel_state: None,
            });
        }

        #[unsafe(method(onOpenConfig:))]
        fn on_open_config(&self, _sender: *mut NSObject) {
            let path = RaskladConfig::default_path();
            if !path.exists() {
                let _ = RaskladConfig::default().save(&path);
            }
            let _ = std::process::Command::new("open").arg(path).spawn();
        }

        #[unsafe(method(onQuit:))]
        fn on_quit(&self, _sender: *mut NSObject) {
            let _ = self.ivars().ctrl_tx.send(ControlMessage {
                request: ControlRequest::Shutdown,
                reply: None,
                cancel_state: None,
            });
        }
    }
);

impl MenuTarget {
    fn new(mtm: MainThreadMarker, ctrl_tx: Sender<ControlMessage>) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(MenuTargetIvars { ctrl_tx });
        unsafe { msg_send![super(this), init] }
    }
}

struct TrayUiState {
    status_item: Retained<NSStatusItem>,
    pause_item: Retained<NSMenuItem>,
    ignore_item: Retained<NSMenuItem>,
    _target: Retained<MenuTarget>,
}

thread_local! {
    static TRAY_UI: RefCell<Option<TrayUiState>> = const { RefCell::new(None) };
}

pub fn update_menu_bar(
    broker: &MainThreadBroker,
    title: String,
    paused: bool,
    active_app: Option<String>,
) {
    let _ = broker.post_mtm(move |mtm| {
        TRAY_UI.with(|cell| {
            let guard = cell.borrow();
            let Some(ref ui) = *guard else {
                return;
            };
            if let Some(btn) = ui.status_item.button(mtm) {
                btn.setTitle(&NSString::from_str(&title));
            }
            let pause_label = if paused {
                "Resume auto-switch"
            } else {
                "Pause auto-switch"
            };
            ui.pause_item.setTitle(&NSString::from_str(pause_label));

            let ignore_label = match active_app {
                Some(ref app) => format!("Ignore app ({app})"),
                None => "Ignore active app".to_string(),
            };
            ui.ignore_item.setTitle(&NSString::from_str(&ignore_label));
        });
    });
}

pub fn run_main_app_loop<F>(
    broker: &MainThreadBroker,
    show_tray: bool,
    ctrl_tx: Sender<ControlMessage>,
    on_ready: F,
) -> Result<(), String>
where
    F: FnOnce(),
{
    let mtm = MainThreadMarker::new()
        .ok_or_else(|| "rasklad macOS agent must run on the main thread".to_string())?;

    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    if show_tray {
        let bar = NSStatusBar::systemStatusBar();
        let status_item = bar.statusItemWithLength(NSVariableStatusItemLength);
        if let Some(btn) = status_item.button(mtm) {
            btn.setTitle(&NSString::from_str("EN"));
        }

        let target = MenuTarget::new(mtm, ctrl_tx);
        let menu = NSMenu::new(mtm);
        let empty = NSString::from_str("");

        let pause_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("Pause auto-switch"),
                Some(sel!(onTogglePause:)),
                &empty,
            )
        };
        unsafe { pause_item.setTarget(Some(&target)) };
        menu.addItem(&pause_item);

        let convert_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("Convert selection"),
                Some(sel!(onConvertSelection:)),
                &empty,
            )
        };
        unsafe { convert_item.setTarget(Some(&target)) };
        menu.addItem(&convert_item);

        let ignore_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("Ignore active app"),
                Some(sel!(onIgnoreApp:)),
                &empty,
            )
        };
        unsafe { ignore_item.setTarget(Some(&target)) };
        menu.addItem(&ignore_item);

        let config_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("Open config.toml"),
                Some(sel!(onOpenConfig:)),
                &empty,
            )
        };
        unsafe { config_item.setTarget(Some(&target)) };
        menu.addItem(&config_item);

        menu.addItem(&NSMenuItem::separatorItem(mtm));

        let quit_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("Quit rasklad"),
                Some(sel!(onQuit:)),
                &empty,
            )
        };
        unsafe { quit_item.setTarget(Some(&target)) };
        menu.addItem(&quit_item);

        status_item.setMenu(Some(&menu));

        TRAY_UI.with(|cell| {
            *cell.borrow_mut() = Some(TrayUiState {
                status_item,
                pause_item,
                ignore_item,
                _target: target,
            });
        });
    }

    let state_ptr = Arc::as_ptr(&broker.state) as *mut c_void;
    let mut ctx = CFRunLoopSourceContext {
        version: 0,
        info: state_ptr,
        retain: None,
        release: None,
        copy_description: None,
        equal: None,
        hash: None,
        schedule: None,
        cancel: None,
        perform: Some(broker_perform_callback),
    };

    let source_owned = unsafe {
        let raw = CFRunLoopSourceCreate(std::ptr::null(), 0, &mut ctx);
        CfOwned::from_owned(raw as CFTypeRef)
            .ok_or_else(|| "CFRunLoopSourceCreate failed on main thread".to_string())?
    };

    let main_rl = unsafe { CFRunLoopGetMain() };
    unsafe {
        CFRunLoopAddSource(main_rl, source_owned.as_mut_ptr(), kCFRunLoopCommonModes);
    }
    {
        let mut guard = broker.state.lock().unwrap();
        guard.closed = false;
        guard.source = Some(source_owned);
        guard.main_rl = main_rl as usize;
    }

    on_ready();

    app.run();

    // Synchronized teardown under a single lock: close queue, drop pending jobs so blocked
    // `run_sync` senders unblock immediately, and detach/invalidate `CFRunLoopSource`.
    let dropped_source = {
        let mut guard = broker.state.lock().unwrap();
        guard.closed = true;
        guard.queue.clear();
        guard.main_rl = 0;
        guard.source.take()
    };
    if let Some(src) = dropped_source {
        unsafe {
            CFRunLoopRemoveSource(main_rl, src.as_mut_ptr(), kCFRunLoopCommonModes);
            CFRunLoopSourceInvalidate(src.as_mut_ptr());
        }
    }
    TRAY_UI.with(|cell| {
        *cell.borrow_mut() = None;
    });
    Ok(())
}

unsafe extern "C" fn broker_perform_callback(info: *mut c_void) {
    if info.is_null() {
        return;
    }
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let state = &*(info as *const Mutex<BrokerState>);
    loop {
        let job = {
            let Ok(mut guard) = state.lock() else {
                return;
            };
            if guard.closed {
                return;
            }
            guard.queue.pop_front()
        };
        match job {
            Some(f) => f(mtm),
            None => break,
        }
    }
}
