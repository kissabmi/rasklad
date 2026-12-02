//! Query active local graphical session, seat, and fail-closed `LockedHint` from `systemd-logind`.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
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

/// Seat resolution status for a `/dev/input/event*` character device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceSeat {
    /// Resolved from udev DB (either explicit `E:ID_SEAT=...` or initialized default `"seat0"`).
    Resolved(String),
    /// udev DB directory exists, but `/run/udev/data/c<maj>:<min>` is not present yet
    /// (freshly hotplugged device whose `ID_SEAT` udev rule may still be running!).
    PendingUdev,
}

/// Parse `E:ID_SEAT=...` from a `/run/udev/data/c<maj>:<min>` database blob, defaulting to `"seat0"`.
pub fn parse_udev_seat(udev_db_content: &str) -> String {
    for line in udev_db_content.lines() {
        if let Some(seat) = line.strip_prefix("E:ID_SEAT=") {
            if !seat.trim().is_empty() {
                return seat.trim().to_string();
            }
        }
    }
    "seat0".to_string()
}

/// Probe a character device's udev seat against `udev_data_dir` (normally `/run/udev/data`).
/// Returns `PendingUdev` when `udev_data_dir` exists but `c<maj>:<min>` has not been written yet
/// so freshly hotplugged `seat1` keyboards are never prematurely assumed to be `seat0`!
pub fn probe_device_seat_with_udev_root(path: &Path, udev_data_dir: &Path) -> DeviceSeat {
    let Ok(meta) = fs::metadata(path) else {
        return DeviceSeat::PendingUdev;
    };
    let rdev = meta.rdev();
    let major = libc::major(rdev);
    let minor = libc::minor(rdev);
    let udev_db = udev_data_dir.join(format!("c{major}:{minor}"));
    if let Ok(content) = fs::read_to_string(&udev_db) {
        return DeviceSeat::Resolved(parse_udev_seat(&content));
    }
    if !udev_data_dir.is_dir() {
        // Minimal non-udev host (no `/run/udev/data` at all): fall back to default `"seat0"`.
        return DeviceSeat::Resolved("seat0".to_string());
    }
    DeviceSeat::PendingUdev
}

/// Probe the live udev seat for a `/dev/input/event*` character device.
pub fn probe_device_seat(path: &Path) -> DeviceSeat {
    probe_device_seat_with_udev_root(path, Path::new("/run/udev/data"))
}

/// Resolve the udev seat (`ID_SEAT`, default `"seat0"`) for a `/dev/input/event*` character device.
pub fn seat_for_device(path: &Path) -> String {
    match probe_device_seat(path) {
        DeviceSeat::Resolved(seat) => seat,
        DeviceSeat::PendingUdev => "seat0".to_string(),
    }
}

/// Resolve the udev seat of our virtual `uinput` keyboard identified by `UI_GET_SYSNAME`
/// (e.g. `input42`). Without an explicit udev `ID_SEAT` rule, Linux virtual input devices
/// belong to `"seat0"`.
pub fn seat_for_virtual_device(proxy_sysname: &str) -> String {
    if proxy_sysname.is_empty() {
        return "seat0".to_string();
    }
    let virt_dir = Path::new("/sys/devices/virtual/input").join(proxy_sysname);
    if let Ok(entries) = fs::read_dir(&virt_dir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if name.starts_with("event") {
                    let dev_path = Path::new("/dev/input").join(name);
                    if dev_path.exists() {
                        return seat_for_device(&dev_path);
                    }
                }
            }
        }
    }
    if let Ok(entries) = fs::read_dir("/sys/class/input") {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if name.starts_with("event") {
                    let link = entry.path().join("device");
                    if let Ok(target) = fs::canonicalize(&link) {
                        if target.file_name().and_then(|n| n.to_str()) == Some(proxy_sysname) {
                            let dev_path = Path::new("/dev/input").join(name);
                            if dev_path.exists() {
                                return seat_for_device(&dev_path);
                            }
                        }
                    }
                }
            }
        }
    }
    "seat0".to_string()
}

/// Multi-seat safety invariant: ONLY grab a physical keyboard when its seat matches BOTH the
/// active graphical session's seat AND the seat of our virtual `uinput` output device!
pub fn seats_compatible_for_grab(
    target_seat: &str,
    physical_seat: &str,
    virtual_seat: &str,
) -> bool {
    !target_seat.is_empty() && physical_seat == target_seat && virtual_seat == physical_seat
}

/// Strict multi-seat check requiring a `Resolved` udev seat (rejects `PendingUdev` hotplug race).
pub fn seats_compatible_for_grab_state(
    target_seat: &str,
    physical: &DeviceSeat,
    virtual_seat: &str,
) -> bool {
    match physical {
        DeviceSeat::Resolved(seat) => seats_compatible_for_grab(target_seat, seat, virtual_seat),
        DeviceSeat::PendingUdev => false,
    }
}

/// Return IDs of already-grabbed keyboards whose current udev seat no longer matches
/// `target_seat` / `virtual_seat` (so `rescan_devices()` releases them immediately!).
pub fn select_mismatched_grabbed_ids<F>(
    grabbed: &[(u64, PathBuf)],
    target_seat: &str,
    virtual_seat: &str,
    mut probe: F,
) -> Vec<u64>
where
    F: FnMut(&Path) -> DeviceSeat,
{
    grabbed
        .iter()
        .filter(|(_, path)| {
            let seat = probe(path);
            !seats_compatible_for_grab_state(target_seat, &seat, virtual_seat)
        })
        .map(|(id, _)| *id)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_udev_seat_extracts_id_seat_or_defaults_to_seat0() {
        assert_eq!(
            parse_udev_seat("S:input/by-id/foo\nE:ID_SEAT=seat1\n"),
            "seat1"
        );
        assert_eq!(parse_udev_seat("E:ID_SEAT=  seat2  \n"), "seat2");
        assert_eq!(parse_udev_seat("E:ID_SEAT=\n"), "seat0");
        assert_eq!(
            parse_udev_seat("S:input/event0\nE:ID_INPUT_KEYBOARD=1\n"),
            "seat0"
        );
    }

    #[test]
    fn multi_seat_grab_requires_virtual_and_physical_seat_match() {
        assert!(seats_compatible_for_grab("seat0", "seat0", "seat0"));
        assert!(seats_compatible_for_grab("seat1", "seat1", "seat1"));
        // Virtual uinput keyboard on seat0 must NEVER grab a seat1 physical keyboard!
        assert!(!seats_compatible_for_grab("seat1", "seat1", "seat0"));
        assert!(!seats_compatible_for_grab("seat0", "seat1", "seat0"));
        assert!(!seats_compatible_for_grab("", "", ""));
    }

    #[test]
    fn hotplug_udev_race_defers_pending_and_releases_retagged_grabbed_keyboard() {
        let dir = std::env::temp_dir().join(format!(
            "rasklad-udev-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();

        let dev_null = Path::new("/dev/null");
        let meta = fs::metadata(dev_null).unwrap();
        let maj = libc::major(meta.rdev());
        let min = libc::minor(meta.rdev());
        let udev_file = dir.join(format!("c{maj}:{min}"));

        // 1. Fresh hotplug before udev writes c<maj>:<min>: MUST be PendingUdev, NOT seat0!
        let st1 = probe_device_seat_with_udev_root(dev_null, &dir);
        assert_eq!(st1, DeviceSeat::PendingUdev);
        assert!(!seats_compatible_for_grab_state("seat0", &st1, "seat0"));

        // 2. udev tags device as seat0 -> compatible for grab on seat0.
        fs::write(&udev_file, "E:ID_INPUT_KEYBOARD=1\n").unwrap();
        let st2 = probe_device_seat_with_udev_root(dev_null, &dir);
        assert_eq!(st2, DeviceSeat::Resolved("seat0".into()));
        assert!(seats_compatible_for_grab_state("seat0", &st2, "seat0"));

        let grabbed = vec![(7u64, dev_null.to_path_buf())];
        assert!(
            select_mismatched_grabbed_ids(&grabbed, "seat0", "seat0", |p| {
                probe_device_seat_with_udev_root(p, &dir)
            })
            .is_empty()
        );

        // 3. udev updates device to ID_SEAT=seat1 -> re-check MUST release already-grabbed keyboard!
        fs::write(&udev_file, "E:ID_SEAT=seat1\n").unwrap();
        let mismatched = select_mismatched_grabbed_ids(&grabbed, "seat0", "seat0", |p| {
            probe_device_seat_with_udev_root(p, &dir)
        });
        assert_eq!(mismatched, vec![7u64]);

        // 4. Non-udev environment (missing udev data dir) still degrades gracefully to seat0.
        let nonexistent = dir.join("no-udev-here");
        assert_eq!(
            probe_device_seat_with_udev_root(dev_null, &nonexistent),
            DeviceSeat::Resolved("seat0".into())
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
