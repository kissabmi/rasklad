//! Native Hyprland Wayland backend via `.socket.sock` (requests) and `.socket2.sock` (events).

use crate::backends::{map_layout_names, BackendCaps, BackendEvent, DesktopBackend, WindowInfo};
use rasklad_core::Layout;
use serde::Deserialize;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[derive(Debug, Deserialize)]
struct HyprDevices {
    #[serde(default)]
    keyboards: Vec<HyprKeyboard>,
}

#[derive(Debug, Deserialize)]
struct HyprKeyboard {
    name: String,
    #[serde(default)]
    layout: String,
    #[serde(default)]
    active_layout_index: usize,
    #[serde(default)]
    active_keymap: String,
    #[serde(default)]
    main: bool,
}

#[derive(Debug, Deserialize)]
struct HyprActiveWindow {
    #[serde(default)]
    class: String,
    #[serde(default)]
    address: String,
}

pub struct HyprlandBackend {
    cmd_sock: PathBuf,
    event_reader: Option<BufReader<UnixStream>>,
    active_kb_name: Option<String>,
    en_idx: Option<usize>,
    ru_idx: Option<usize>,
    last_layout: Option<Layout>,
    last_app_id: Option<String>,
    last_window_id: Option<String>,
}

impl HyprlandBackend {
    pub fn connect() -> io::Result<Self> {
        let sig = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").map_err(|_| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "missing HYPRLAND_INSTANCE_SIGNATURE",
            )
        })?;
        let runtime = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
        let dir = PathBuf::from(runtime).join("hypr").join(sig);
        let cmd_sock = dir.join(".socket.sock");
        let ev_sock = dir.join(".socket2.sock");
        if !cmd_sock.exists() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("Hyprland command socket not found: {}", cmd_sock.display()),
            ));
        }
        let event_reader = UnixStream::connect(&ev_sock).ok().and_then(|s| {
            s.set_nonblocking(true).ok()?;
            Some(BufReader::new(s))
        });

        let mut backend = Self {
            cmd_sock,
            event_reader,
            active_kb_name: None,
            en_idx: None,
            ru_idx: None,
            last_layout: None,
            last_app_id: None,
            last_window_id: None,
        };
        backend.refresh_devices(None);
        let _ = backend.active_window();
        Ok(backend)
    }

    fn send_cmd(&self, cmd: &str) -> io::Result<String> {
        let mut stream = UnixStream::connect(&self.cmd_sock)?;
        stream.set_read_timeout(Some(Duration::from_millis(150)))?;
        stream.set_write_timeout(Some(Duration::from_millis(150)))?;
        stream.write_all(cmd.as_bytes())?;
        stream.shutdown(std::net::Shutdown::Write)?;
        let mut resp = String::new();
        stream.read_to_string(&mut resp)?;
        Ok(resp)
    }

    fn pick_keyboard<'a>(
        devices: &'a HyprDevices,
        proxy_name: Option<&str>,
    ) -> Option<&'a HyprKeyboard> {
        if let Some(proxy) = proxy_name {
            if let Some(kb) = devices
                .keyboards
                .iter()
                .find(|k| k.name.eq_ignore_ascii_case(proxy) || k.name.contains("rasklad"))
            {
                return Some(kb);
            }
        }
        if let Some(kb) = devices
            .keyboards
            .iter()
            .find(|k| k.name.contains("rasklad"))
        {
            return Some(kb);
        }
        devices
            .keyboards
            .iter()
            .find(|k| k.main)
            .or_else(|| devices.keyboards.first())
    }

    fn refresh_devices(&mut self, proxy_name: Option<&str>) -> Option<Layout> {
        let raw = self.send_cmd("j/devices").ok()?;
        let devs: HyprDevices = serde_json::from_str(&raw).ok()?;
        let kb = Self::pick_keyboard(&devs, proxy_name)?;
        self.active_kb_name = Some(kb.name.clone());
        let layouts: Vec<String> = kb.layout.split(',').map(|s| s.trim().to_string()).collect();
        let (en, ru) = map_layout_names(&layouts);
        self.en_idx = en;
        self.ru_idx = ru;
        let current = if Some(kb.active_layout_index) == en {
            Some(Layout::En)
        } else if Some(kb.active_layout_index) == ru {
            Some(Layout::Ru)
        } else {
            layout_from_keymap_name(&kb.active_keymap)
        };
        if let Some(l) = current {
            self.last_layout = Some(l);
        }
        current
    }
}

impl DesktopBackend for HyprlandBackend {
    fn name(&self) -> &'static str {
        "hyprland"
    }

    fn capabilities(&self) -> BackendCaps {
        let both_present = self.en_idx.is_some() && self.ru_idx.is_some();
        BackendCaps {
            can_read_layout: both_present,
            can_set_layout: both_present,
            can_watch_focus: true,
            verified_live: true,
            degraded_reason: if both_present {
                None
            } else {
                Some("Hyprland keyboard layouts must include both `us` and `ru`".into())
            },
        }
    }

    fn current_layout(&mut self) -> Option<Layout> {
        self.refresh_devices(None).or(self.last_layout)
    }

    fn set_layout(&mut self, target: Layout, proxy_device: Option<&str>) -> Result<bool, String> {
        if self.en_idx.is_none()
            || self.ru_idx.is_none()
            || (proxy_device.is_some()
                && !self
                    .active_kb_name
                    .as_deref()
                    .is_some_and(|n| n.contains("rasklad")))
        {
            self.refresh_devices(proxy_device);
        }
        let idx = match target {
            Layout::En => self.en_idx,
            Layout::Ru => self.ru_idx,
        }
        .ok_or_else(|| format!("target layout {target:?} not configured in Hyprland"))?;

        // Switch ONLY our active virtual/main keyboard (~0.13 ms, 1 activelayout event instead
        // of flooding 14+ devices with `switchxkblayout all`!), falling back to `current` if unknown.
        let target_kb = self.active_kb_name.as_deref().unwrap_or("current");
        let cmd = format!("switchxkblayout {target_kb} {idx}");
        self.send_cmd(&cmd)
            .map_err(|e| format!("hyprland switchxkblayout failed: {e}"))?;

        // Bounded confirmation poll (<= 80ms, 1ms step) verifying the active keyboard applied `idx`.
        let deadline = Instant::now() + Duration::from_millis(80);
        while Instant::now() < deadline {
            if self.refresh_devices(proxy_device) == Some(target) {
                return Ok(true);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(false)
    }

    fn active_window(&mut self) -> Option<WindowInfo> {
        let raw = self.send_cmd("j/activewindow").ok()?;
        let win: HyprActiveWindow = serde_json::from_str(&raw).ok()?;
        let app_id = (!win.class.is_empty()).then_some(win.class);
        let window_id = (!win.address.is_empty()).then_some(win.address);
        self.last_app_id = app_id.clone();
        self.last_window_id = window_id.clone();
        Some(WindowInfo {
            app_id,
            window_id,
            is_password_hint: None,
        })
    }

    fn poll_events(&mut self) -> Vec<BackendEvent> {
        let mut events = Vec::new();
        let mut focus_dirty = false;
        let Some(reader) = self.event_reader.as_mut() else {
            return events;
        };
        let mut closed = false;
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => {
                    closed = true;
                    break;
                }
                Ok(_) => {
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    if let Some(rest) = trimmed.strip_prefix("activelayout>>") {
                        if let Some((kbd, keymap)) = rest.rsplit_once(',') {
                            // Filter out duplicate activelayout noise from secondary devices
                            // (power-button, video-bus, grabbed physical keyboards, etc.).
                            let relevant = self.active_kb_name.as_deref().is_none_or(|active| {
                                kbd.eq_ignore_ascii_case(active) || kbd.contains("rasklad")
                            });
                            if relevant {
                                if let Some(l) = layout_from_keymap_name(keymap) {
                                    self.last_layout = Some(l);
                                    events.push(BackendEvent::LayoutChanged(l));
                                }
                            }
                        }
                    } else if let Some(rest) = trimmed.strip_prefix("activewindowv2>>") {
                        let addr = rest.trim();
                        self.last_window_id = (!addr.is_empty()).then(|| format!("0x{addr}"));
                        focus_dirty = true;
                    } else if let Some(rest) = trimmed.strip_prefix("activewindow>>") {
                        if let Some((class, _title)) = rest.split_once(',') {
                            self.last_app_id = (!class.is_empty()).then(|| class.to_string());
                            focus_dirty = true;
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    closed = true;
                    break;
                }
            }
        }
        if closed {
            // Detach EOF/broken event socket so `event_fd()` stops returning a perpetual POLLHUP fd!
            self.event_reader = None;
        }
        if focus_dirty {
            // Re-query authoritative `j/activewindow` so `window_id` is ALWAYS populated and exact!
            if let Some(win) = self.active_window() {
                events.push(BackendEvent::FocusChanged(win));
            } else {
                events.push(BackendEvent::FocusChanged(WindowInfo {
                    app_id: self.last_app_id.clone(),
                    window_id: self.last_window_id.clone(),
                    is_password_hint: None,
                }));
            }
        }
        events
    }

    fn event_fd(&self) -> Option<RawFd> {
        self.event_reader.as_ref().map(|r| r.get_ref().as_raw_fd())
    }
}

fn layout_from_keymap_name(name: &str) -> Option<Layout> {
    let lower = name.to_ascii_lowercase();
    if lower.contains("russian") || lower == "ru" {
        Some(Layout::Ru)
    } else if lower.contains("english") || lower == "us" || lower == "en" {
        Some(Layout::En)
    } else {
        None
    }
}
