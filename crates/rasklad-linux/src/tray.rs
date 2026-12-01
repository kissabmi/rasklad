//! Lightweight native Linux system tray via StatusNotifierItem D-Bus (`ksni`).
//! Zero GTK4/Qt/libappindicator C dependencies.

use ksni::blocking::TrayMethods;
use ksni::{menu::StandardItem, MenuItem, Tray};
use rasklad_core::Layout;
use rasklad_ipc::ControlRequest;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone)]
pub struct TrayState {
    pub paused: bool,
    pub layout: Layout,
    pub backend: String,
    pub active_app: Option<String>,
}

struct RaskladTray {
    state: Arc<Mutex<TrayState>>,
    tx: Sender<ControlRequest>,
}

impl Tray for RaskladTray {
    fn id(&self) -> String {
        "rasklad".into()
    }

    fn title(&self) -> String {
        let s = self.state.lock().unwrap();
        if s.paused {
            "rasklad (paused)".into()
        } else {
            format!("rasklad ({})", s.layout.code())
        }
    }

    fn icon_name(&self) -> String {
        let s = self.state.lock().unwrap();
        if s.paused {
            "input-keyboard-symbolic".into()
        } else {
            "preferences-desktop-keyboard".into()
        }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let s = self.state.lock().unwrap().clone();
        let pause_label = if s.paused {
            "Resume auto-switch"
        } else {
            "Pause auto-switch"
        };
        let app_label = match &s.active_app {
            Some(app) => format!("Ignore app ({app})"),
            None => "Ignore current app".into(),
        };
        let tx_toggle = self.tx.clone();
        let tx_ignore = self.tx.clone();
        let tx_quit = self.tx.clone();
        vec![
            MenuItem::Standard(StandardItem {
                label: format!("rasklad · {} · {}", s.layout.code(), s.backend),
                enabled: false,
                ..Default::default()
            }),
            MenuItem::Separator,
            MenuItem::Standard(StandardItem {
                label: pause_label.into(),
                activate: Box::new(move |_| {
                    let _ = tx_toggle.send(ControlRequest::TogglePaused);
                }),
                ..Default::default()
            }),
            MenuItem::Standard(StandardItem {
                label: app_label,
                enabled: s.active_app.is_some(),
                activate: Box::new(move |_| {
                    let _ = tx_ignore.send(ControlRequest::IgnoreActiveApp);
                }),
                ..Default::default()
            }),
            MenuItem::Standard(StandardItem {
                label: "Open config.toml".into(),
                activate: Box::new(|_| {
                    let path = rasklad_core::RaskladConfig::default_path();
                    let _ = std::process::Command::new("xdg-open").arg(path).spawn();
                }),
                ..Default::default()
            }),
            MenuItem::Separator,
            MenuItem::Standard(StandardItem {
                label: "Quit".into(),
                activate: Box::new(move |_| {
                    let _ = tx_quit.send(ControlRequest::Shutdown);
                }),
                ..Default::default()
            }),
        ]
    }
}

pub struct TrayHandle {
    state: Arc<Mutex<TrayState>>,
    handle: Option<ksni::blocking::Handle<RaskladTray>>,
}

impl TrayHandle {
    pub fn spawn(initial: TrayState, tx: Sender<ControlRequest>) -> Self {
        let state = Arc::new(Mutex::new(initial));
        let tray = RaskladTray {
            state: Arc::clone(&state),
            tx,
        };
        let handle = match tray.spawn() {
            Ok(h) => Some(h),
            Err(e) => {
                tracing::debug!("StatusNotifierItem tray unavailable (continuing headless): {e}");
                None
            }
        };
        Self { state, handle }
    }

    pub fn update(&self, paused: bool, layout: Layout, active_app: Option<String>) {
        if let Ok(mut s) = self.state.lock() {
            if s.paused == paused && s.layout == layout && s.active_app == active_app {
                return;
            }
            s.paused = paused;
            s.layout = layout;
            s.active_app = active_app;
        }
        if let Some(ref h) = self.handle {
            h.update(|_| {});
        }
    }
}
