//! Native Hyprland Wayland backend via `.socket.sock` (requests) and `.socket2.sock` (events).

use crate::backends::{map_layout_names, BackendCaps, BackendEvent, DesktopBackend, WindowInfo};
use rasklad_core::Layout;
use serde::Deserialize;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const INITIAL_RECONNECT_BACKOFF: Duration = Duration::from_millis(250);
const MAX_RECONNECT_BACKOFF: Duration = Duration::from_secs(5);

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
    ev_sock: PathBuf,
    event_reader: Option<BufReader<UnixStream>>,
    initial_reconnect_backoff: Duration,
    reconnect_backoff: Duration,
    next_reconnect_at: Option<Instant>,
    active_kb_name: Option<String>,
    en_idx: Option<usize>,
    ru_idx: Option<usize>,
    last_layout: Option<Layout>,
    last_app_id: Option<String>,
    last_window_id: Option<String>,
    /// Last layout/window actually published via `poll_events()` (or initial connect snapshot).
    /// Kept strictly separate from direct point-in-time reads (`active_window()`, `current_layout()`)
    /// so focus/layout checks during a hold can NEVER suppress fallback `FocusChanged`/`LayoutChanged`!
    emitted_layout: Option<Layout>,
    emitted_app_id: Option<String>,
    emitted_window_id: Option<String>,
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
        Self::connect_with_sockets(cmd_sock, ev_sock, INITIAL_RECONNECT_BACKOFF)
    }

    fn connect_with_sockets(
        cmd_sock: PathBuf,
        ev_sock: PathBuf,
        initial_reconnect_backoff: Duration,
    ) -> io::Result<Self> {
        if !cmd_sock.exists() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("Hyprland command socket not found: {}", cmd_sock.display()),
            ));
        }
        let event_reader = Self::try_connect_event_socket(&ev_sock);
        let next_reconnect_at = if event_reader.is_none() {
            Some(Instant::now() + initial_reconnect_backoff)
        } else {
            None
        };

        let mut backend = Self {
            cmd_sock,
            ev_sock,
            event_reader,
            initial_reconnect_backoff,
            reconnect_backoff: initial_reconnect_backoff,
            next_reconnect_at,
            active_kb_name: None,
            en_idx: None,
            ru_idx: None,
            last_layout: None,
            last_app_id: None,
            last_window_id: None,
            emitted_layout: None,
            emitted_app_id: None,
            emitted_window_id: None,
        };
        backend.refresh_devices(None);
        let _ = backend.active_window();
        backend.emitted_layout = backend.last_layout;
        backend.emitted_app_id = backend.last_app_id.clone();
        backend.emitted_window_id = backend.last_window_id.clone();
        Ok(backend)
    }

    fn try_connect_event_socket(ev_sock: &Path) -> Option<BufReader<UnixStream>> {
        UnixStream::connect(ev_sock).ok().and_then(|s| {
            s.set_nonblocking(true).ok()?;
            Some(BufReader::new(s))
        })
    }

    fn poll_state_via_cmd_socket(&mut self, events: &mut Vec<BackendEvent>) {
        if let Some(cur_layout) = self.refresh_devices(None) {
            if Some(cur_layout) != self.emitted_layout {
                self.emitted_layout = Some(cur_layout);
                events.push(BackendEvent::LayoutChanged(cur_layout));
            }
        }
        if let Some(win) = self.active_window() {
            if win.app_id != self.emitted_app_id || win.window_id != self.emitted_window_id {
                self.emitted_app_id = win.app_id.clone();
                self.emitted_window_id = win.window_id.clone();
                events.push(BackendEvent::FocusChanged(win));
            }
        }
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

        if self.event_reader.is_none() {
            let now = Instant::now();
            if self.next_reconnect_at.is_none_or(|t| now >= t) {
                if let Some(reader) = Self::try_connect_event_socket(&self.ev_sock) {
                    tracing::info!(
                        socket = %self.ev_sock.display(),
                        "reconnected to Hyprland event socket (.socket2.sock)"
                    );
                    self.event_reader = Some(reader);
                    self.reconnect_backoff = self.initial_reconnect_backoff;
                    self.next_reconnect_at = None;
                } else {
                    let delay = self.reconnect_backoff;
                    self.next_reconnect_at = Some(now + delay);
                    self.reconnect_backoff = (delay * 2).min(MAX_RECONNECT_BACKOFF);
                }
            }
            // Poll authoritative layout & active window over `.socket.sock` both while event
            // socket is down AND once right on reconnect so missed transitions are caught up!
            self.poll_state_via_cmd_socket(&mut events);
            return events;
        }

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
                                    self.emitted_layout = Some(l);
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
            // Detach EOF/broken event socket so `event_fd()` stops returning a perpetual POLLHUP fd,
            // and schedule reconnect with exponential backoff while falling back to `.socket.sock`.
            tracing::warn!(
                socket = %self.ev_sock.display(),
                "Hyprland event socket closed; falling back to command socket polling"
            );
            self.event_reader = None;
            self.reconnect_backoff = self.initial_reconnect_backoff;
            self.next_reconnect_at = Some(Instant::now() + self.initial_reconnect_backoff);
        }
        if focus_dirty {
            // Re-query authoritative `j/activewindow` so `window_id` is ALWAYS populated and exact!
            let win = self.active_window().unwrap_or_else(|| WindowInfo {
                app_id: self.last_app_id.clone(),
                window_id: self.last_window_id.clone(),
                is_password_hint: None,
            });
            self.emitted_app_id = win.app_id.clone();
            self.emitted_window_id = win.window_id.clone();
            events.push(BackendEvent::FocusChanged(win));
        }
        if closed {
            self.poll_state_via_cmd_socket(&mut events);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    struct MockHyprState {
        layout_idx: usize,
        keymap: String,
        class: String,
        address: String,
    }

    #[test]
    fn event_socket_eof_falls_back_to_cmd_polling_and_reconnects_with_backoff() {
        let dir = std::env::temp_dir().join(format!(
            "rasklad-hypr-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cmd_path = dir.join(".socket.sock");
        let ev_path = dir.join(".socket2.sock");

        let state = Arc::new(Mutex::new(MockHyprState {
            layout_idx: 0,
            keymap: "English (US)".into(),
            class: "firefox".into(),
            address: "0x111".into(),
        }));
        let stop = Arc::new(AtomicBool::new(false));

        // Start command socket server (`.socket.sock`).
        let cmd_listener = UnixListener::bind(&cmd_path).unwrap();
        cmd_listener.set_nonblocking(true).unwrap();
        let state_cmd = Arc::clone(&state);
        let stop_cmd = Arc::clone(&stop);
        let cmd_thread = std::thread::spawn(move || {
            while !stop_cmd.load(Ordering::Acquire) {
                if let Ok((mut stream, _)) = cmd_listener.accept() {
                    let mut req = String::new();
                    let _ = stream.read_to_string(&mut req);
                    let st = state_cmd.lock().unwrap();
                    let resp = if req == "j/devices" {
                        format!(
                            r#"{{"keyboards":[{{"name":"rasklad-virtual-keyboard","layout":"us,ru","active_layout_index":{},"active_keymap":"{}","main":true}}]}}"#,
                            st.layout_idx, st.keymap
                        )
                    } else if req == "j/activewindow" {
                        format!(r#"{{"class":"{}","address":"{}"}}"#, st.class, st.address)
                    } else {
                        "ok".into()
                    };
                    let _ = stream.write_all(resp.as_bytes());
                } else {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
        });

        // Start initial event socket server (`.socket2.sock`), accept once, then drop to trigger EOF.
        let ev_listener1 = UnixListener::bind(&ev_path).unwrap();
        let mut backend = HyprlandBackend::connect_with_sockets(
            cmd_path.clone(),
            ev_path.clone(),
            Duration::from_millis(40),
        )
        .unwrap();
        assert!(backend.event_fd().is_some());
        let (ev_conn1, _) = ev_listener1.accept().unwrap();
        drop(ev_conn1);
        drop(ev_listener1);
        let _ = std::fs::remove_file(&ev_path);

        // 1. Poll observes EOF and detaches event_fd().
        let _ = backend.poll_events();
        assert!(backend.event_fd().is_none());

        // 2. While `.socket2.sock` is missing, command-socket fallback MUST detect layout & focus changes!
        {
            let mut st = state.lock().unwrap();
            st.layout_idx = 1;
            st.keymap = "Russian".into();
            st.class = "telegram".into();
            st.address = "0x222".into();
        }
        let fallback_evs = backend.poll_events();
        assert!(
            fallback_evs
                .iter()
                .any(|e| matches!(e, BackendEvent::LayoutChanged(Layout::Ru))),
            "expected LayoutChanged(Ru) via cmd-socket fallback, got {fallback_evs:?}"
        );
        assert!(
            fallback_evs.iter().any(|e| matches!(
                e,
                BackendEvent::FocusChanged(WindowInfo {
                    app_id: Some(ref app),
                    window_id: Some(ref wid),
                    ..
                }) if app == "telegram" && wid == "0x222"
            )),
            "expected FocusChanged(telegram/0x222) via cmd-socket fallback, got {fallback_evs:?}"
        );

        // 3. Failed reconnect increases backoff without crashing.
        std::thread::sleep(Duration::from_millis(45));
        let _ = backend.poll_events();
        assert!(backend.event_fd().is_none());
        assert!(backend.reconnect_backoff >= Duration::from_millis(80));

        // 4. Bring `.socket2.sock` back; after backoff elapses, backend MUST reconnect and resume live events!
        let ev_listener2 = UnixListener::bind(&ev_path).unwrap();
        std::thread::sleep(Duration::from_millis(90));
        let _ = backend.poll_events();
        assert!(backend.event_fd().is_some());
        assert_eq!(backend.reconnect_backoff, Duration::from_millis(40));

        let (mut ev_conn2, _) = ev_listener2.accept().unwrap();
        ev_conn2
            .write_all(b"activelayout>>rasklad-virtual-keyboard,English (US)\n")
            .unwrap();
        ev_conn2.flush().unwrap();
        std::thread::sleep(Duration::from_millis(10));

        let live_evs = backend.poll_events();
        assert!(
            live_evs
                .iter()
                .any(|e| matches!(e, BackendEvent::LayoutChanged(Layout::En))),
            "expected live LayoutChanged(En) after reconnect, got {live_evs:?}"
        );

        stop.store(true, Ordering::Release);
        let _ = cmd_thread.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn direct_active_window_and_current_layout_queries_do_not_suppress_fallback_events() {
        let dir = std::env::temp_dir().join(format!(
            "rasklad-hypr-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cmd_path = dir.join(".socket.sock");
        let ev_path = dir.join(".socket2.sock"); // deliberately absent -> fallback polling mode

        let state = Arc::new(Mutex::new(MockHyprState {
            layout_idx: 0,
            keymap: "English (US)".into(),
            class: "firefox".into(),
            address: "0x111".into(),
        }));
        let stop = Arc::new(AtomicBool::new(false));

        let cmd_listener = UnixListener::bind(&cmd_path).unwrap();
        cmd_listener.set_nonblocking(true).unwrap();
        let state_cmd = Arc::clone(&state);
        let stop_cmd = Arc::clone(&stop);
        let cmd_thread = std::thread::spawn(move || {
            while !stop_cmd.load(Ordering::Acquire) {
                if let Ok((mut stream, _)) = cmd_listener.accept() {
                    let mut req = String::new();
                    let _ = stream.read_to_string(&mut req);
                    let st = state_cmd.lock().unwrap();
                    let resp = if req == "j/devices" {
                        format!(
                            r#"{{"keyboards":[{{"name":"rasklad-virtual-keyboard","layout":"us,ru","active_layout_index":{},"active_keymap":"{}","main":true}}]}}"#,
                            st.layout_idx, st.keymap
                        )
                    } else if req == "j/activewindow" {
                        format!(r#"{{"class":"{}","address":"{}"}}"#, st.class, st.address)
                    } else {
                        "ok".into()
                    };
                    let _ = stream.write_all(resp.as_bytes());
                } else {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
        });

        let mut backend = HyprlandBackend::connect_with_sockets(
            cmd_path.clone(),
            ev_path.clone(),
            Duration::from_secs(60),
        )
        .unwrap();
        assert!(backend.event_fd().is_none());

        // Focus & layout change, then agent performs point-in-time `active_window()` & `current_layout()`
        // checks BEFORE `poll_events()` runs!
        {
            let mut st = state.lock().unwrap();
            st.layout_idx = 1;
            st.keymap = "Russian".into();
            st.class = "telegram".into();
            st.address = "0x222".into();
        }
        assert_eq!(
            backend.active_window().and_then(|w| w.window_id).as_deref(),
            Some("0x222")
        );
        assert_eq!(backend.current_layout(), Some(Layout::Ru));

        // Next `poll_events()` MUST still emit BOTH `LayoutChanged(Ru)` AND `FocusChanged(telegram/0x222)`!
        let evs = backend.poll_events();
        assert!(
            evs.iter()
                .any(|e| matches!(e, BackendEvent::LayoutChanged(Layout::Ru))),
            "point-in-time current_layout() must NOT suppress fallback LayoutChanged, got: {evs:?}"
        );
        assert!(
            evs.iter().any(|e| matches!(
                e,
                BackendEvent::FocusChanged(WindowInfo {
                    app_id: Some(ref app),
                    window_id: Some(ref wid),
                    ..
                }) if app == "telegram" && wid == "0x222"
            )),
            "point-in-time active_window() must NOT suppress fallback FocusChanged, got: {evs:?}"
        );
        // Subsequent poll with no further change emits nothing.
        assert!(backend.poll_events().is_empty());

        stop.store(true, Ordering::Release);
        let _ = cmd_thread.join();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
