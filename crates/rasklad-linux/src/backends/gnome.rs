//! GNOME Shell 45-51 Wayland backend talking to our optional bundled extension
//! `rasklad@kissabmi.github.io` over session D-Bus (`io.github.kissabmi.Rasklad`).

use crate::backends::{map_layout_names, BackendCaps, BackendEvent, DesktopBackend, WindowInfo};
use rasklad_core::Layout;
use std::time::{Duration, Instant};
use zbus::blocking::{Connection, Proxy};

const BUS_NAME: &str = "io.github.kissabmi.Rasklad";
const OBJ_PATH: &str = "/io/github/kissabmi/Rasklad";
const IFACE_NAME: &str = "io.github.kissabmi.Rasklad";

pub struct GnomeBackend {
    conn: Option<Connection>,
    ext_available: bool,
    en_idx: Option<usize>,
    ru_idx: Option<usize>,
    last_layout: Option<Layout>,
    last_window: Option<WindowInfo>,
}

impl GnomeBackend {
    pub fn connect() -> Self {
        let conn = Connection::session().ok();
        let mut backend = Self {
            conn,
            ext_available: false,
            en_idx: None,
            ru_idx: None,
            last_layout: None,
            last_window: None,
        };
        backend.refresh_state();
        backend
    }

    fn proxy(&self) -> Option<Proxy<'_>> {
        let conn = self.conn.as_ref()?;
        Proxy::new(conn, BUS_NAME, OBJ_PATH, IFACE_NAME).ok()
    }

    /// `GetState() -> (as sources, u current_index, s active_wm_class, s window_id, b is_password_field)`
    fn refresh_state(&mut self) -> Option<(Layout, WindowInfo)> {
        let res: Result<(Vec<String>, u32, String, String, bool), _> = {
            let p = self.proxy()?;
            p.call("GetState", &())
        };
        let Ok((sources, current_idx, wm_class, window_id, is_password)) = res else {
            self.ext_available = false;
            return None;
        };
        self.ext_available = true;
        let (en, ru) = map_layout_names(&sources);
        self.en_idx = en;
        self.ru_idx = ru;
        let idx = current_idx as usize;
        let layout = if Some(idx) == en {
            Layout::En
        } else if Some(idx) == ru {
            Layout::Ru
        } else {
            return None;
        };
        let win = WindowInfo {
            app_id: (!wm_class.is_empty()).then_some(wm_class),
            window_id: (!window_id.is_empty()).then_some(window_id),
            is_password_hint: Some(is_password),
        };
        self.last_layout = Some(layout);
        self.last_window = Some(win.clone());
        Some((layout, win))
    }
}

impl DesktopBackend for GnomeBackend {
    fn name(&self) -> &'static str {
        "gnome-wayland"
    }

    fn capabilities(&self) -> BackendCaps {
        if !self.ext_available {
            return BackendCaps {
                can_read_layout: false,
                can_set_layout: false,
                can_watch_focus: false,
                verified_live: false,
                degraded_reason: Some(
                    "GNOME Wayland 45-51 restricts global layout APIs; install the optional bundled extension via `rasklad install-gnome-ext` and re-login for full auto mode"
                        .into(),
                ),
            };
        }
        let ok = self.en_idx.is_some() && self.ru_idx.is_some();
        BackendCaps {
            can_read_layout: ok,
            can_set_layout: ok,
            can_watch_focus: true,
            verified_live: false,
            degraded_reason: if ok {
                None
            } else {
                Some("GNOME input sources must include both `us` and `ru`".into())
            },
        }
    }

    fn current_layout(&mut self) -> Option<Layout> {
        self.refresh_state().map(|(l, _)| l).or(self.last_layout)
    }

    fn set_layout(&mut self, target: Layout, _proxy_device: Option<&str>) -> Result<bool, String> {
        if !self.ext_available {
            return Err("GNOME Shell extension `rasklad@kissabmi.github.io` is not active".into());
        }
        let idx = match target {
            Layout::En => self.en_idx,
            Layout::Ru => self.ru_idx,
        }
        .ok_or_else(|| format!("target layout {target:?} not configured in GNOME"))?;

        let ok: bool = {
            let p = self
                .proxy()
                .ok_or_else(|| "session D-Bus unavailable".to_string())?;
            p.call("SetLayout", &(idx as u32))
                .map_err(|e| format!("GNOME SetLayout D-Bus error: {e}"))?
        };
        if !ok {
            return Ok(false);
        }
        let deadline = Instant::now() + Duration::from_millis(80);
        while Instant::now() < deadline {
            if self.refresh_state().map(|(l, _)| l) == Some(target) {
                return Ok(true);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(false)
    }

    fn active_window(&mut self) -> Option<WindowInfo> {
        self.refresh_state()
            .map(|(_, w)| w)
            .or_else(|| self.last_window.clone())
    }

    fn poll_events(&mut self) -> Vec<BackendEvent> {
        let prev_l = self.last_layout;
        let prev_w = self.last_window.clone();
        let mut out = Vec::new();
        if let Some((l, w)) = self.refresh_state() {
            if prev_l != Some(l) {
                out.push(BackendEvent::LayoutChanged(l));
            }
            if prev_w.as_ref() != Some(&w) {
                out.push(BackendEvent::FocusChanged(w));
            }
        }
        out
    }
}
