//! Pure-Rust X11 backend (`x11rb` XKB + `_NET_ACTIVE_WINDOW`/`WM_CLASS`) plus
//! unprivileged X11-only input mode (XI2 passive observe + `GrabKey` manual hotkey + XTEST).

use crate::backends::{map_layout_names, BackendCaps, BackendEvent, DesktopBackend, WindowInfo};
use rasklad_core::Layout;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xkb::{self, ConnectionExt as _, ID};
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, ModMask, Window};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

pub struct X11Backend {
    conn: RustConnection,
    root: Window,
    atom_net_active: u32,
    atom_wm_class: u32,
    en_group: Option<u8>,
    ru_group: Option<u8>,
    last_layout: Option<Layout>,
    last_window: Option<WindowInfo>,
}

impl X11Backend {
    pub fn connect() -> Result<Self, String> {
        let (conn, screen_num) =
            RustConnection::connect(None).map_err(|e| format!("X11 connect failed: {e}"))?;
        let root = conn.setup().roots[screen_num].root;

        // Negotiate XKB 1.0 extension.
        let xkb_ver = conn
            .xkb_use_extension(1, 0)
            .map_err(|e| format!("xkb_use_extension send error: {e}"))?
            .reply()
            .map_err(|e| format!("xkb_use_extension reply error: {e}"))?;
        if !xkb_ver.supported {
            return Err("X11 server does not support XKB extension".into());
        }

        let atom_net_active = conn
            .intern_atom(false, b"_NET_ACTIVE_WINDOW")
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| e.to_string())?
            .atom;
        let atom_wm_class = conn
            .intern_atom(false, b"WM_CLASS")
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| e.to_string())?
            .atom;

        let mut backend = Self {
            conn,
            root,
            atom_net_active,
            atom_wm_class,
            en_group: None,
            ru_group: None,
            last_layout: None,
            last_window: None,
        };
        backend.refresh_group_names();
        let _ = backend.current_layout();
        Ok(backend)
    }

    fn refresh_group_names(&mut self) {
        let Ok(cookie) = self
            .conn
            .xkb_get_names(ID::USE_CORE_KBD.into(), xkb::NameDetail::GROUP_NAMES)
        else {
            return;
        };
        let Ok(reply) = cookie.reply() else {
            return;
        };
        let mut names = Vec::new();
        if let Some(groups) = reply.value_list.groups {
            for atom in groups {
                if atom == 0 {
                    continue;
                }
                if let Ok(c) = self.conn.get_atom_name(atom) {
                    if let Ok(r) = c.reply() {
                        names.push(String::from_utf8_lossy(&r.name).into_owned());
                    }
                }
            }
        }
        let (en, ru) = map_layout_names(&names);
        self.en_group = en.map(|i| i as u8);
        self.ru_group = ru.map(|i| i as u8);
    }

    fn read_xkb_group(&self) -> Option<u8> {
        let reply = self
            .conn
            .xkb_get_state(ID::USE_CORE_KBD.into())
            .ok()?
            .reply()
            .ok()?;
        Some(u8::from(reply.group))
    }

    /// Read live CapsLock (`ModMask::LOCK`) state from XKB `locked_mods`.
    pub fn read_capslock_state(&self) -> Option<bool> {
        let reply = self
            .conn
            .xkb_get_state(ID::USE_CORE_KBD.into())
            .ok()?
            .reply()
            .ok()?;
        Some(reply.locked_mods.contains(ModMask::LOCK))
    }

    /// Inject a sequence of X11 keycodes (evdev + 8) via XTEST for unprivileged X11 mode.
    pub fn xtest_emit_keys(
        &self,
        backspaces: usize,
        strokes: &[(u16, bool)],
        trigger_evdev: Option<u16>,
        toggle_capslock: bool,
    ) -> Result<(), String> {
        const X11_OFFSET: u8 = 8;
        let tap = |evdev_code: u16| -> Result<(), String> {
            let kc = (evdev_code as u8).saturating_add(X11_OFFSET);
            self.conn
                .xtest_fake_input(2, kc, 0, self.root, 0, 0, 0) // KeyPress
                .map_err(|e| e.to_string())?;
            self.conn
                .xtest_fake_input(3, kc, 0, self.root, 0, 0, 0) // KeyRelease
                .map_err(|e| e.to_string())?;
            Ok(())
        };

        for _ in 0..backspaces {
            tap(14)?; // KEY_BACKSPACE
        }
        if toggle_capslock {
            tap(58)?; // KEY_CAPSLOCK
        }
        let shift_kc = (42u8).saturating_add(X11_OFFSET);
        let mut shift_down = false;
        for &(code, shift) in strokes {
            if shift != shift_down {
                self.conn
                    .xtest_fake_input(if shift { 2 } else { 3 }, shift_kc, 0, self.root, 0, 0, 0)
                    .map_err(|e| e.to_string())?;
                shift_down = shift;
            }
            tap(code)?;
        }
        if shift_down {
            self.conn
                .xtest_fake_input(3, shift_kc, 0, self.root, 0, 0, 0)
                .map_err(|e| e.to_string())?;
        }
        if let Some(trig) = trigger_evdev {
            tap(trig)?;
        }
        self.conn.flush().map_err(|e| e.to_string())?;
        Ok(())
    }
}

impl DesktopBackend for X11Backend {
    fn name(&self) -> &'static str {
        "x11"
    }

    fn capabilities(&self) -> BackendCaps {
        let ok = self.en_group.is_some() && self.ru_group.is_some();
        BackendCaps {
            can_read_layout: ok,
            can_set_layout: ok,
            can_watch_focus: true,
            verified_live: false,
            degraded_reason: if ok {
                None
            } else {
                Some("X11 XKB keymap must include both English (us) and Russian (ru) groups".into())
            },
        }
    }

    fn current_layout(&mut self) -> Option<Layout> {
        let g = self.read_xkb_group()?;
        let layout = if Some(g) == self.en_group {
            Some(Layout::En)
        } else if Some(g) == self.ru_group {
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
        let g = match target {
            Layout::En => self.en_group,
            Layout::Ru => self.ru_group,
        }
        .ok_or_else(|| format!("target layout {target:?} not configured in XKB"))?;
        let group = xkb::Group::from(g);
        self.conn
            .xkb_latch_lock_state(
                ID::USE_CORE_KBD.into(),
                ModMask::default(),
                ModMask::default(),
                true,
                group,
                ModMask::default(),
                false,
                0,
            )
            .map_err(|e| format!("xkb_latch_lock_state failed: {e}"))?;
        self.conn.flush().map_err(|e| e.to_string())?;

        let deadline = Instant::now() + Duration::from_millis(80);
        while Instant::now() < deadline {
            if self.current_layout() == Some(target) {
                return Ok(true);
            }
            std::thread::sleep(Duration::from_millis(4));
        }
        Ok(false)
    }

    fn active_window(&mut self) -> Option<WindowInfo> {
        let active_prop = self
            .conn
            .get_property(
                false,
                self.root,
                self.atom_net_active,
                AtomEnum::WINDOW,
                0,
                1,
            )
            .ok()?
            .reply()
            .ok()?;
        let win = active_prop.value32()?.next()?;
        if win == 0 {
            return None;
        }
        let class_prop = self
            .conn
            .get_property(false, win, self.atom_wm_class, AtomEnum::STRING, 0, 256)
            .ok()?
            .reply()
            .ok()?;
        let raw = String::from_utf8_lossy(&class_prop.value);
        // WM_CLASS is `instance\0class\0`; take the class or fallback to instance.
        let parts: Vec<&str> = raw.split('\0').filter(|s| !s.is_empty()).collect();
        let app_id = parts
            .get(1)
            .or_else(|| parts.first())
            .map(|s| (*s).to_string());
        let info = WindowInfo {
            app_id,
            window_id: Some(win.to_string()),
            is_password_hint: None,
        };
        self.last_window = Some(info.clone());
        Some(info)
    }

    fn poll_events(&mut self) -> Vec<BackendEvent> {
        let mut out = Vec::new();
        let prev_l = self.last_layout;
        if let Some(curr) = self.current_layout() {
            if prev_l != Some(curr) {
                out.push(BackendEvent::LayoutChanged(curr));
            }
        }
        let prev_w = self.last_window.clone();
        if let Some(curr_w) = self.active_window() {
            if prev_w.as_ref() != Some(&curr_w) {
                out.push(BackendEvent::FocusChanged(curr_w));
            }
        }
        out
    }
}
