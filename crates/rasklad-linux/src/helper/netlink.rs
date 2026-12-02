//! Pure-Rust `AF_NETLINK` (`NETLINK_KOBJECT_UEVENT`) monitor for `/dev/input` hotplug events.
//! Requires no `libudev` C dependency and works across any Linux distro/init
//! (note: systemd unit must NOT set `PrivateNetwork=true` so kernel netlink uevents arrive).

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

pub struct UeventWatcher {
    fd: OwnedFd,
}

impl UeventWatcher {
    pub fn open() -> io::Result<Self> {
        let raw = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                libc::NETLINK_KOBJECT_UEVENT,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        addr.nl_family = libc::AF_NETLINK as libc::sa_family_t;
        addr.nl_pid = std::process::id();
        addr.nl_groups = 1; // kernel uevents group (KOBJECT_UEVENT)

        let ret = unsafe {
            libc::bind(
                fd.as_raw_fd(),
                (&addr as *const libc::sockaddr_nl).cast::<libc::sockaddr>(),
                std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
            )
        };
        if ret != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { fd })
    }

    pub fn raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    /// Drain pending netlink messages; returns `true` if any `SUBSYSTEM=input`
    /// add/remove/change occurred (including udev `change` events updating `ID_SEAT`).
    pub fn drain_input_change(&self) -> bool {
        let mut buf = [0u8; 4096];
        let mut changed = false;
        loop {
            let n = unsafe {
                libc::recv(
                    self.fd.as_raw_fd(),
                    buf.as_mut_ptr().cast::<libc::c_void>(),
                    buf.len(),
                    libc::MSG_DONTWAIT,
                )
            };
            if n <= 0 {
                break;
            }
            let slice = &buf[..n as usize];
            if is_input_hotplug_uevent(slice) {
                changed = true;
            }
        }
        changed
    }
}

fn is_input_hotplug_uevent(slice: &[u8]) -> bool {
    slice.windows(15).any(|w| w == b"SUBSYSTEM=input")
        && (slice.windows(10).any(|w| w == b"ACTION=add")
            || slice.windows(13).any(|w| w == b"ACTION=remove")
            || slice.windows(13).any(|w| w == b"ACTION=change"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_input_add_remove_and_change_uevents() {
        assert!(is_input_hotplug_uevent(
            b"add@/devices/input0\0ACTION=add\0SUBSYSTEM=input\0"
        ));
        assert!(is_input_hotplug_uevent(
            b"remove@/devices/input0\0ACTION=remove\0SUBSYSTEM=input\0"
        ));
        assert!(is_input_hotplug_uevent(
            b"change@/devices/input0\0ACTION=change\0SUBSYSTEM=input\0ID_SEAT=seat1\0"
        ));
        assert!(!is_input_hotplug_uevent(
            b"change@/devices/drm0\0ACTION=change\0SUBSYSTEM=drm\0"
        ));
    }
}
