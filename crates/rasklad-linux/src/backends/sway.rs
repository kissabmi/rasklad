//! Native Sway IPC backend (`$SWAYSOCK`) using the standard i3/sway binary IPC framing.

use crate::backends::{map_layout_names, BackendCaps, BackendEvent, DesktopBackend, WindowInfo};
use rasklad_core::Layout;
use serde::Deserialize;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const IPC_MAGIC: &[u8; 6] = b"i3-ipc";
const MSG_RUN_COMMAND: u32 = 0;
const MSG_GET_TREE: u32 = 4;
const MSG_GET_INPUTS: u32 = 100;

#[derive(Debug, Deserialize)]
struct SwayInput {
    identifier: String,
    #[serde(rename = "type")]
    input_type: String,
    #[serde(default)]
    xkb_layout_names: Vec<String>,
    xkb_active_layout_index: Option<usize>,
}

pub struct SwayBackend {
    sock_path: PathBuf,
    en_idx: Option<usize>,
    ru_idx: Option<usize>,
    last_layout: Option<Layout>,
    last_window: Option<WindowInfo>,
}

impl SwayBackend {
    pub fn connect() -> io::Result<Self> {
        let sock_path = PathBuf::from(
            std::env::var("SWAYSOCK")
                .map_err(|_| io::Error::new(io::ErrorKind::NotFound, "SWAYSOCK not set"))?,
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

    fn rpc(&self, msg_type: u32, payload: &[u8]) -> io::Result<String> {
        let mut stream = UnixStream::connect(&self.sock_path)?;
        stream.set_read_timeout(Some(Duration::from_millis(150)))?;
        stream.set_write_timeout(Some(Duration::from_millis(150)))?;
        stream.write_all(IPC_MAGIC)?;
        stream.write_all(&(payload.len() as u32).to_le_bytes())?;
        stream.write_all(&msg_type.to_le_bytes())?;
        stream.write_all(payload)?;
        stream.flush()?;

        let mut header = [0u8; 14];
        stream.read_exact(&mut header)?;
        if &header[0..6] != IPC_MAGIC {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bad sway magic"));
        }
        let len = u32::from_le_bytes([header[6], header[7], header[8], header[9]]) as usize;
        let mut buf = vec![0u8; len.min(4 * 1024 * 1024)];
        stream.read_exact(&mut buf)?;
        String::from_utf8(buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    fn read_keyboard_state(&mut self) -> Option<Layout> {
        let raw = self.rpc(MSG_GET_INPUTS, &[]).ok()?;
        let inputs: Vec<SwayInput> = serde_json::from_str(&raw).ok()?;
        let kb = inputs
            .iter()
            .find(|i| i.input_type == "keyboard" && i.identifier.contains("rasklad"))
            .or_else(|| {
                inputs
                    .iter()
                    .find(|i| i.input_type == "keyboard" && !i.xkb_layout_names.is_empty())
            })?;
        let (en, ru) = map_layout_names(&kb.xkb_layout_names);
        self.en_idx = en;
        self.ru_idx = ru;
        let active = kb.xkb_active_layout_index?;
        let layout = if Some(active) == en {
            Some(Layout::En)
        } else if Some(active) == ru {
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

impl DesktopBackend for SwayBackend {
    fn name(&self) -> &'static str {
        "sway"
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
                Some("Sway keyboard inputs must include both `us` and `ru` layouts".into())
            },
        }
    }

    fn current_layout(&mut self) -> Option<Layout> {
        self.read_keyboard_state().or(self.last_layout)
    }

    fn set_layout(&mut self, target: Layout, _proxy_device: Option<&str>) -> Result<bool, String> {
        let idx = match target {
            Layout::En => self.en_idx,
            Layout::Ru => self.ru_idx,
        }
        .ok_or_else(|| format!("target layout {target:?} not configured in Sway"))?;
        let cmd = format!("input type:keyboard xkb_switch_layout {idx}");
        self.rpc(MSG_RUN_COMMAND, cmd.as_bytes())
            .map_err(|e| format!("Sway xkb_switch_layout failed: {e}"))?;
        let deadline = Instant::now() + Duration::from_millis(80);
        while Instant::now() < deadline {
            if self.read_keyboard_state() == Some(target) {
                return Ok(true);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(false)
    }

    fn active_window(&mut self) -> Option<WindowInfo> {
        let raw = self.rpc(MSG_GET_TREE, &[]).ok()?;
        let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
        find_focused_sway_node(&val).map(|(app, window_id)| WindowInfo {
            app_id: app,
            window_id,
            is_password_hint: None,
        })
    }

    fn poll_events(&mut self) -> Vec<BackendEvent> {
        let mut events = Vec::new();
        let prev = self.last_layout;
        if let Some(curr) = self.read_keyboard_state() {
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

fn find_focused_sway_node(node: &serde_json::Value) -> Option<(Option<String>, Option<String>)> {
    if node.get("focused").and_then(|v| v.as_bool()) == Some(true) {
        let app = node
            .get("app_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(String::from)
            .or_else(|| {
                node.get("window_properties")
                    .and_then(|p| p.get("class"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(String::from)
            });
        let win_id = node
            .get("id")
            .and_then(|v| v.as_i64())
            .map(|n| n.to_string());
        if app.is_some() || win_id.is_some() {
            return Some((app, win_id));
        }
    }
    for key in ["nodes", "floating_nodes"] {
        if let Some(arr) = node.get(key).and_then(|v| v.as_array()) {
            for child in arr {
                if let Some(found) = find_focused_sway_node(child) {
                    return Some(found);
                }
            }
        }
    }
    None
}
