//! KDE Plasma 5/6 Wayland backend via session D-Bus `org.kde.keyboard` `/Layouts`.

use crate::backends::{map_layout_names, BackendCaps, BackendEvent, DesktopBackend, WindowInfo};
use rasklad_core::Layout;
use std::time::{Duration, Instant};
use zbus::blocking::{Connection, Proxy};

pub struct KdeBackend {
    conn: Connection,
    en_idx: Option<usize>,
    ru_idx: Option<usize>,
    last_layout: Option<Layout>,
}

impl KdeBackend {
    pub fn connect() -> Result<Self, String> {
        let conn = Connection::session().map_err(|e| format!("session D-Bus error: {e}"))?;
        let mut backend = Self {
            conn,
            en_idx: None,
            ru_idx: None,
            last_layout: None,
        };
        backend.refresh_layouts()?;
        Ok(backend)
    }

    fn proxy(&self) -> Result<Proxy<'_>, String> {
        Proxy::new(
            &self.conn,
            "org.kde.keyboard",
            "/Layouts",
            "org.kde.KeyboardLayouts",
        )
        .map_err(|e| format!("org.kde.KeyboardLayouts proxy error: {e}"))
    }

    fn refresh_layouts(&mut self) -> Result<(), String> {
        let list: Vec<(String, String, String)> = {
            let p = self.proxy()?;
            // getLayoutsList() -> a(sss): (short_name, variant, display_name)
            p.call("getLayoutsList", &())
                .map_err(|e| format!("KDE getLayoutsList failed: {e}"))?
        };
        let names: Vec<String> = list.into_iter().map(|(short, _, _)| short).collect();
        let (en, ru) = map_layout_names(&names);
        self.en_idx = en;
        self.ru_idx = ru;
        Ok(())
    }

    fn read_index(&self) -> Option<usize> {
        let p = self.proxy().ok()?;
        let idx: u32 = p.call("getLayout", &()).ok()?;
        Some(idx as usize)
    }
}

impl DesktopBackend for KdeBackend {
    fn name(&self) -> &'static str {
        "kde-plasma"
    }

    fn capabilities(&self) -> BackendCaps {
        let ok = self.en_idx.is_some() && self.ru_idx.is_some();
        BackendCaps {
            can_read_layout: ok,
            can_set_layout: ok,
            can_watch_focus: false,
            verified_live: false,
            degraded_reason: if ok {
                None
            } else {
                Some("KDE KeyboardLayouts must include both `us` and `ru` layouts".into())
            },
        }
    }

    fn current_layout(&mut self) -> Option<Layout> {
        let idx = self.read_index()?;
        let layout = if Some(idx) == self.en_idx {
            Some(Layout::En)
        } else if Some(idx) == self.ru_idx {
            Some(Layout::Ru)
        } else {
            None
        };
        if let Some(l) = layout {
            self.last_layout = Some(l);
        }
        layout
    }

    fn set_layout(&mut self, target: Layout, _proxy_device: Option<&str>) -> Result<bool, String> {
        let idx = match target {
            Layout::En => self.en_idx,
            Layout::Ru => self.ru_idx,
        }
        .ok_or_else(|| format!("target layout {target:?} not configured in KDE"))?;
        let ok: bool = {
            let p = self.proxy()?;
            p.call("setLayout", &(idx as u32))
                .map_err(|e| format!("KDE setLayout failed: {e}"))?
        };
        if !ok {
            return Ok(false);
        }
        let deadline = Instant::now() + Duration::from_millis(80);
        while Instant::now() < deadline {
            if self.current_layout() == Some(target) {
                return Ok(true);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(false)
    }

    fn active_window(&mut self) -> Option<WindowInfo> {
        None
    }

    fn poll_events(&mut self) -> Vec<BackendEvent> {
        let prev = self.last_layout;
        if let Some(curr) = self.current_layout() {
            if prev != Some(curr) {
                return vec![BackendEvent::LayoutChanged(curr)];
            }
        }
        Vec::new()
    }
}
