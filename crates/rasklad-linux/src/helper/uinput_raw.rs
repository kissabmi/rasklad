//! Minimal raw `/dev/uinput` virtual keyboard wrapper supporting full keycodes (`1..=767`),
//! `EV_LED` (`LED_NUML`, `LED_CAPSL`, `LED_SCROLLL`), and `UI_GET_SYSNAME`.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};

// Linux UAPI constants from `<linux/uinput.h>` and `<linux/input-event-codes.h>`.
const UINPUT_MAX_NAME_SIZE: usize = 80;
const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_LED: u16 = 0x11;

const LED_NUML: u16 = 0x00;
const LED_CAPSL: u16 = 0x01;
const LED_SCROLLL: u16 = 0x02;

const BUS_VIRTUAL: u16 = 0x06;

// Linux ioctl numbers for x86_64/aarch64 (`_IO('U', 1)`, `_IOW('U', 3, uinput_setup)`, etc.).
const UI_DEV_CREATE: libc::c_ulong = 0x5501;
const UI_DEV_DESTROY: libc::c_ulong = 0x5502;
const UI_SET_EVBIT: libc::c_ulong = 0x4004_5564;
const UI_SET_KEYBIT: libc::c_ulong = 0x4004_5565;
const UI_SET_LEDBIT: libc::c_ulong = 0x4004_5569;
// `_IOW('U', 3, struct uinput_setup)` where sizeof(uinput_setup) == 92 bytes (0x5c):
const UI_DEV_SETUP: libc::c_ulong = 0x405c_5503;
// `_IOC(_IOC_READ, 'U', 44, 64)`:
const UI_GET_SYSNAME_64: libc::c_ulong = 0x8040_552c;

#[repr(C)]
struct InputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

#[repr(C)]
struct UinputSetup {
    id: InputId,
    name: [u8; UINPUT_MAX_NAME_SIZE],
    ff_effects_max: u32,
}

pub struct RawVirtualKeyboard {
    file: File,
    sysname: String,
}

impl RawVirtualKeyboard {
    pub fn create(name: &str) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/uinput")?;
        let fd = file.as_raw_fd();

        ioctl_int(fd, UI_SET_EVBIT, EV_KEY as libc::c_int)?;
        ioctl_int(fd, UI_SET_EVBIT, EV_LED as libc::c_int)?;

        // Support the entire Linux keycode range `1..=767` (covers standard + multimedia + extended keys).
        for code in 1..=767 {
            ioctl_int(fd, UI_SET_KEYBIT, code)?;
        }
        for led in [LED_NUML, LED_CAPSL, LED_SCROLLL] {
            ioctl_int(fd, UI_SET_LEDBIT, led as libc::c_int)?;
        }

        let mut setup = UinputSetup {
            id: InputId {
                bustype: BUS_VIRTUAL,
                vendor: 0x1d6b,
                product: 0x524b,
                version: 1,
            },
            name: [0u8; UINPUT_MAX_NAME_SIZE],
            ff_effects_max: 0,
        };
        let bytes = name.as_bytes();
        let copy_len = bytes.len().min(UINPUT_MAX_NAME_SIZE - 1);
        setup.name[..copy_len].copy_from_slice(&bytes[..copy_len]);

        let rc = unsafe { libc::ioctl(fd, UI_DEV_SETUP as _, &setup as *const UinputSetup) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        let rc = unsafe { libc::ioctl(fd, UI_DEV_CREATE as _) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }

        let mut sys_buf = [0u8; 64];
        let sys_rc = unsafe { libc::ioctl(fd, UI_GET_SYSNAME_64 as _, sys_buf.as_mut_ptr()) };
        let sysname = if sys_rc >= 0 {
            let nul = sys_buf
                .iter()
                .position(|&b| b == 0)
                .unwrap_or(sys_buf.len());
            String::from_utf8_lossy(&sys_buf[..nul]).into_owned()
        } else {
            String::new()
        };

        // Set non-blocking for LED reads.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags >= 0 {
            unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
        }

        Ok(Self { file, sysname })
    }

    pub fn sysname(&self) -> &str {
        &self.sysname
    }

    pub fn raw_fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }

    pub fn emit_key(&mut self, code: u16, value: i32) {
        self.emit_raw(EV_KEY, code, value);
    }

    pub fn emit_syn(&mut self) {
        self.emit_raw(EV_SYN, 0, 0);
    }

    fn emit_raw(&mut self, type_: u16, code: u16, value: i32) {
        let ev = libc::input_event {
            time: libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            },
            type_,
            code,
            value,
        };
        let bytes = unsafe {
            std::slice::from_raw_parts(
                (&ev as *const libc::input_event).cast::<u8>(),
                std::mem::size_of::<libc::input_event>(),
            )
        };
        let _ = self.file.write_all(bytes);
    }

    /// Read any pending `EV_LED` events from kernel/compositor destined for physical keyboards.
    pub fn read_led_events(&mut self) -> Vec<(u16, i32)> {
        let mut out = Vec::new();
        let ev_size = std::mem::size_of::<libc::input_event>();
        let mut buf = [0u8; 256];
        loop {
            match self.file.read(&mut buf) {
                Ok(n) if n >= ev_size => {
                    for chunk in buf[..n].chunks_exact(ev_size) {
                        let ev: libc::input_event =
                            unsafe { std::ptr::read_unaligned(chunk.as_ptr().cast()) };
                        if ev.type_ == EV_LED {
                            out.push((ev.code, ev.value));
                        }
                    }
                }
                _ => break,
            }
        }
        out
    }
}

impl Drop for RawVirtualKeyboard {
    fn drop(&mut self) {
        unsafe {
            libc::ioctl(self.file.as_raw_fd(), UI_DEV_DESTROY as _);
        }
    }
}

fn ioctl_int(fd: RawFd, req: libc::c_ulong, val: libc::c_int) -> io::Result<()> {
    let rc = unsafe { libc::ioctl(fd, req as _, val) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
