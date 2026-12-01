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

    /// Drain pending netlink messages; returns `true` if any `SUBSYSTEM=input` add/remove occurred.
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
            if slice.windows(15).any(|w| w == b"SUBSYSTEM=input")
                && (slice.windows(10).any(|w| w == b"ACTION=add")
                    || slice.windows(13).any(|w| w == b"ACTION=remove"))
            {
                changed = true;
            }
        }
        changed
    }
}
