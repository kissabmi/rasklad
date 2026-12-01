//! Query active local graphical session, seat, and fail-closed `LockedHint` from `systemd-logind`.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::OwnedObjectPath;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveGraphicalSession {
    pub session_id: String,
    pub uid: u32,
    pub seat: String,
    pub active: bool,
    pub locked: bool,
}

pub struct LogindMonitor {
    conn: Option<Connection>,
}

impl LogindMonitor {
    pub fn connect() -> Self {
        let conn = Connection::system().ok();
        Self { conn }
    }

    /// Inspect `org.freedesktop.login1` to find the active local graphical session for a specific
    /// peer UID (or default `seat0` if `preferred_uid` is `None`).
    /// Fail-closed: if `LockedHint` cannot be read reliably, treats the session as `locked = true`.
    pub fn query_active_session(
        &self,
        preferred_uid: Option<u32>,
    ) -> Option<ActiveGraphicalSession> {
        let conn = self.conn.as_ref()?;
        let mgr = Proxy::new(
            conn,
            "org.freedesktop.login1",
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
        )
        .ok()?;

        let sessions: Vec<(String, u32, String, String, OwnedObjectPath)> =
            mgr.call("ListSessions", &()).ok()?;

        let mut fallback = None;
        for (session_id, uid, _user, seat, path) in sessions {
            if seat.is_empty() {
                continue;
            }
            let Ok(sess) = Proxy::new(
                conn,
                "org.freedesktop.login1",
                path.as_str(),
                "org.freedesktop.login1.Session",
            ) else {
                continue;
            };
            let class: String = sess.get_property("Class").unwrap_or_default();
            if class != "user" {
                continue;
            }
            let sess_type: String = sess.get_property("Type").unwrap_or_default();
            if sess_type != "wayland" && sess_type != "x11" {
                continue;
            }
            let active: bool = sess.get_property("Active").unwrap_or(false);
            if !active {
                continue;
            }
            // Fail-closed: unknown LockedHint MUST be treated as locked!
            let locked: bool = sess.get_property("LockedHint").unwrap_or(true);
            let info = ActiveGraphicalSession {
                session_id,
                uid,
                seat,
                active,
                locked,
            };
            if preferred_uid == Some(uid) {
                return Some(info);
            }
            if fallback.is_none() || info.seat == "seat0" {
                fallback = Some(info);
            }
        }
        fallback
    }
}

/// Resolve the udev seat (`ID_SEAT`, default `"seat0"`) for a `/dev/input/event*` character device.
pub fn seat_for_device(path: &Path) -> String {
    if let Ok(meta) = fs::metadata(path) {
        let rdev = meta.rdev();
        let major = libc::major(rdev);
        let minor = libc::minor(rdev);
        let udev_db = format!("/run/udev/data/c{major}:{minor}");
        if let Ok(content) = fs::read_to_string(&udev_db) {
            for line in content.lines() {
                if let Some(seat) = line.strip_prefix("E:ID_SEAT=") {
                    if !seat.trim().is_empty() {
                        return seat.trim().to_string();
                    }
                }
            }
        }
    }
    "seat0".to_string()
}
