//! Main-thread macOS AppKit host (`NSApplication` with `Accessory` policy — no Dock icon!),
//! optional native `NSStatusBar` menu item, and `CFRunLoopSource` v0 `MainThreadBroker` so the
//! worker thread can run Carbon TIS / `NSWorkspace` / `NSPasteboard` / menu updates on the main
//! thread with sub-millisecond latency.

use crate::ffi::{
    kCFRunLoopCommonModes, CFRunLoopAddSource, CFRunLoopGetMain, CFRunLoopRef,
    CFRunLoopRemoveSource, CFRunLoopSourceContext, CFRunLoopSourceCreate,
    CFRunLoopSourceInvalidate, CFRunLoopSourceRef, CFRunLoopSourceSignal, CFRunLoopStop,
    CFRunLoopWakeUp, CFTypeRef, CfOwned,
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

struct BrokerInner {
    queue: Mutex<VecDeque<MainJob>>,
    source: Mutex<usize>,  // CFRunLoopSourceRef as usize
    main_rl: Mutex<usize>, // CFRunLoopRef as usize
}

/// Handle cloned to worker threads for synchronous or asynchronous execution on the macOS main thread.
#[derive(Clone)]
pub struct MainThreadBroker {
    inner: Arc<BrokerInner>,
}

impl MainThreadBroker {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(BrokerInner {
                queue: Mutex::new(VecDeque::with_capacity(32)),
                source: Mutex::new(0),
                main_rl: Mutex::new(0),
            }),
        }
    }

    /// Execute `f` synchronously on the macOS main thread and return its result.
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
        // Fast path if already on the main thread (e.g. `rasklad doctor`).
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

    /// Post an asynchronous closure to the macOS main thread.
    pub fn post_mtm<F>(&self, f: F) -> Result<(), String>
    where
        F: FnOnce(MainThreadMarker) + Send + 'static,
    {
        {
            let mut q = self
                .inner
                .queue
                .lock()
                .map_err(|_| "main thread broker queue poisoned".to_string())?;
            q.push_back(Box::new(f));
        }
        let src = *self.inner.source.lock().unwrap() as CFRunLoopSourceRef;
        let rl = *self.inner.main_rl.lock().unwrap() as CFRunLoopRef;
        if src.is_null() || rl.is_null() {
            return Err("main thread run loop not active".into());
        }
        unsafe {
            CFRunLoopSourceSignal(src);
            CFRunLoopWakeUp(rl);
        }
        Ok(())
    }

    /// Query the frontmost application's `(pid, bundle_id)` on the main thread via `NSWorkspace`.
    pub fn frontmost_app(&self) -> Result<(i32, Option<String>), String> {
        self.run_sync(query_frontmost_app_main)
    }

    /// Ask `NSApplication` to stop its run loop cleanly so Rust destructors and thread joins run.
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
    ctrl_tx: Sender<ControlRequest>,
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
            let _ = self.ivars().ctrl_tx.send(ControlRequest::TogglePaused);
        }

        #[unsafe(method(onConvertSelection:))]
        fn on_convert_selection(&self, _sender: *mut NSObject) {
            let _ = self.ivars().ctrl_tx.send(ControlRequest::ConvertSelection);
        }

        #[unsafe(method(onIgnoreApp:))]
        fn on_ignore_app(&self, _sender: *mut NSObject) {
            let _ = self.ivars().ctrl_tx.send(ControlRequest::IgnoreActiveApp);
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
            let _ = self.ivars().ctrl_tx.send(ControlRequest::Shutdown);
        }
    }
);

impl MenuTarget {
    fn new(mtm: MainThreadMarker, ctrl_tx: Sender<ControlRequest>) -> Retained<Self> {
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

/// Update the native menu bar title and menu labels from the worker thread (no-op if `--no-tray`).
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

/// Run the macOS main thread `NSApplication` loop + `MainThreadBroker` + optional `NSStatusBar` item.
/// Calls `on_ready` right after the `CFRunLoopSource` is attached so the worker & tap threads can start.
pub fn run_main_app_loop<F>(
    broker: &MainThreadBroker,
    show_tray: bool,
    ctrl_tx: Sender<ControlRequest>,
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

    // Attach CFRunLoopSource v0 on the main run loop to service `MainThreadBroker` jobs.
    let inner_ptr = Arc::as_ptr(&broker.inner) as *mut c_void;
    let mut ctx = CFRunLoopSourceContext {
        version: 0,
        info: inner_ptr,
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
    *broker.inner.source.lock().unwrap() = source_owned.as_mut_ptr() as usize;
    *broker.inner.main_rl.lock().unwrap() = main_rl as usize;

    on_ready();

    app.run();

    // Clean teardown once `request_stop_app()` stops the NSApplication run loop.
    *broker.inner.source.lock().unwrap() = 0;
    *broker.inner.main_rl.lock().unwrap() = 0;
    unsafe {
        CFRunLoopRemoveSource(main_rl, source_owned.as_mut_ptr(), kCFRunLoopCommonModes);
        CFRunLoopSourceInvalidate(source_owned.as_mut_ptr());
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
    let inner = &*(info as *const BrokerInner);
    loop {
        let job = {
            let Ok(mut q) = inner.queue.lock() else {
                return;
            };
            q.pop_front()
        };
        match job {
            Some(f) => f(mtm),
            None => break,
        }
    }
}
