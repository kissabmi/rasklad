//! Native Niri Wayland IPC backend (`$NIRI_SOCKET`).

use crate::backends::{map_layout_names, BackendCaps, BackendEvent, DesktopBackend, WindowInfo};
use rasklad_core::Layout;
use serde::Deserialize;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[derive(Debug, Deserialize)]
struct NiriLayouts {
    names: Vec<String>,
    current_idx: usize,
}

pub struct NiriBackend {
    sock_path: PathBuf,
    en_idx: Option<usize>,
    ru_idx: Option<usize>,
    last_layout: Option<Layout>,
    last_window: Option<WindowInfo>,
}

impl NiriBackend {
    pub fn connect() -> io::Result<Self> {
        let sock_path = PathBuf::from(
            std::env::var("NIRI_SOCKET")
                .map_err(|_| io::Error::new(io::ErrorKind::NotFound, "NIRI_SOCKET not set"))?,
        );
        let mut backend = Self {
            sock_path,
            en_idx: None,
            ru_idx: None,
            last_layout: None,
            last_window: None,
        };
        let _ = backend.current_layout();
        backend.last_window = backend.active_window();
        Ok(backend)
    }

    fn rpc(&self, json_line: &str) -> io::Result<serde_json::Value> {
        let mut stream = UnixStream::connect(&self.sock_path)?;
        stream.set_read_timeout(Some(Duration::from_millis(150)))?;
        stream.set_write_timeout(Some(Duration::from_millis(150)))?;
        stream.write_all(json_line.as_bytes())?;
        stream.write_all(b"\n")?;
        stream.flush()?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line)?;
        serde_json::from_str(&line).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    fn read_layouts(&mut self) -> Option<Layout> {
        let val = self.rpc("\"KeyboardLayouts\"").ok()?;
        let kb = val.get("Ok")?.get("KeyboardLayouts")?;
        let parsed: NiriLayouts = serde_json::from_value(kb.clone()).ok()?;
        let (en, ru) = map_layout_names(&parsed.names);
        self.en_idx = en;
        self.ru_idx = ru;
        let layout = if Some(parsed.current_idx) == en {
            Some(Layout::En)
        } else if Some(parsed.current_idx) == ru {
            Some(Layout::Ru)
        } else {
            None
        };
        if let Some(l) = layout {
            self.last_layout = Some(l);
        }
        layout
    }
}

impl DesktopBackend for NiriBackend {
    fn name(&self) -> &'static str {
        "niri"
    }

    fn capabilities(&self) -> BackendCaps {
        let ok = self.en_idx.is_some() && self.ru_idx.is_some();
        BackendCaps {
            can_read_layout: ok,
            can_set_layout: ok,
            can_watch_focus: true,
            verified_live: false,
            degraded_reason: if ok {
                None
            } else {
                Some("Niri keyboard layouts must include both `us` and `ru`".into())
            },
        }
    }

    fn current_layout(&mut self) -> Option<Layout> {
        self.read_layouts().or(self.last_layout)
    }

    fn set_layout(&mut self, target: Layout, _proxy_device: Option<&str>) -> Result<bool, String> {
        let idx = match target {
            Layout::En => self.en_idx,
            Layout::Ru => self.ru_idx,
        }
        .ok_or_else(|| format!("target layout {target:?} not configured in Niri"))?;
        let req = format!(r#"{{"Action":{{"SwitchLayout":{{"layout":{{"Index":{idx}}}}}}}}}"#);
        self.rpc(&req)
            .map_err(|e| format!("Niri SwitchLayout failed: {e}"))?;
        let deadline = Instant::now() + Duration::from_millis(80);
        while Instant::now() < deadline {
            if self.read_layouts() == Some(target) {
                return Ok(true);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(false)
    }

    fn active_window(&mut self) -> Option<WindowInfo> {
        let val = self.rpc("\"FocusedWindow\"").ok()?;
        let win = val.get("Ok")?.get("FocusedWindow")?;
        if win.is_null() {
            return None;
        }
        let app_id = win
            .get("app_id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let id = win
            .get("id")
            .and_then(|v| v.as_u64())
            .map(|n| n.to_string());
        Some(WindowInfo {
            app_id,
            window_id: id,
            is_password_hint: None,
        })
    }

    fn poll_events(&mut self) -> Vec<BackendEvent> {
        let mut events = Vec::new();
        let prev = self.last_layout;
        if let Some(curr) = self.read_layouts() {
            if prev != Some(curr) {
                events.push(BackendEvent::LayoutChanged(curr));
            }
        }
        let next_win = self.active_window();
        if next_win != self.last_window {
            if let Some(ref w) = next_win {
                events.push(BackendEvent::FocusChanged(w.clone()));
            }
            self.last_window = next_win;
        }
        events
    }
}
