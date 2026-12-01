//! Safe Win32 manual selected-text conversion:
//! - Serialized via process mutex so CLI & agent cannot corrupt clipboard concurrently
//! - Creates a real `HWND_MESSAGE` clipboard owner window (honors Win32 `EmptyClipboard` contract!)
//! - Bounds UTF-16 read strictly by `GlobalSize` (zero out-of-bounds read!)
//! - Frees `HGLOBAL` if `SetClipboardData` fails (zero memory leak!)
//! - Checks `GetClipboardSequenceNumber()` and verifies unchanged `GetForegroundWindow()` before `Ctrl+V`!

use crate::inject::{send_batch, RASKLAD_MAGIC_EXTRA_INFO};
use rasklad_core::convert_selection_text;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;
use windows::core::w;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber, OpenClipboard,
    SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_C, VK_CONTROL,
    VK_V,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, GetForegroundWindow, HWND_MESSAGE,
};

const CF_UNICODETEXT_U32: u32 = 13;

static CLIPBOARD_LOCK: Mutex<()> = Mutex::new(());

struct MessageWindow(HWND);

impl MessageWindow {
    fn create() -> Result<Self, String> {
        unsafe {
            let hinst = GetModuleHandleW(None).map_err(|e| e.to_string())?;
            let hwnd = CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                w!("rasklad-clip"),
                Default::default(),
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                None,
                hinst,
                None,
            )
            .map_err(|e| format!("CreateWindowExW(HWND_MESSAGE) failed: {e}"))?;
            Ok(Self(hwnd))
        }
    }
}

impl Drop for MessageWindow {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}

pub fn convert_selected_text() -> Result<String, String> {
    let _guard = CLIPBOARD_LOCK
        .lock()
        .map_err(|_| "clipboard lock poisoned".to_string())?;
    let owner = MessageWindow::create()?;
    let fg_before = unsafe { GetForegroundWindow() };

    let saved = read_clipboard_unicode(owner.0);
    let seq_before = unsafe { GetClipboardSequenceNumber() };

    if !send_ctrl_chord(VK_C.0) {
        return Err("SendInput Ctrl+C was only partially delivered".into());
    }
    thread::sleep(Duration::from_millis(75));

    let seq_after = unsafe { GetClipboardSequenceNumber() };
    if seq_after == seq_before {
        return Err("target application did not copy any selection".into());
    }

    let selected = read_clipboard_unicode(owner.0).unwrap_or_default();
    if selected.trim().is_empty() {
        if let Some(orig) = saved {
            let _ = write_clipboard_unicode(owner.0, &orig);
        }
        return Err("selection is empty".into());
    }

    // Re-verify foreground window has NOT changed before pasting converted text!
    let fg_now = unsafe { GetForegroundWindow() };
    if fg_now != fg_before {
        if let Some(orig) = saved {
            let _ = write_clipboard_unicode(owner.0, &orig);
        }
        return Err("foreground window changed during selection conversion; aborted".into());
    }

    let (converted, _target) = convert_selection_text(&selected, None);
    write_clipboard_unicode(owner.0, &converted)?;
    let paste_ok = send_ctrl_chord(VK_V.0);
    thread::sleep(Duration::from_millis(75));

    if let Some(orig) = saved {
        let _ = write_clipboard_unicode(owner.0, &orig);
    }
    if !paste_ok {
        return Err("SendInput Ctrl+V was only partially delivered".into());
    }
    Ok(converted)
}

fn send_ctrl_chord(vk: u16) -> bool {
    let make = |k: u16, up: bool| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(k),
                wScan: 0,
                dwFlags: if up {
                    KEYEVENTF_KEYUP
                } else {
                    Default::default()
                },
                time: 0,
                dwExtraInfo: RASKLAD_MAGIC_EXTRA_INFO,
            },
        },
    };
    let batch = [
        make(VK_CONTROL.0, false),
        make(vk, false),
        make(vk, true),
        make(VK_CONTROL.0, true),
    ];
    send_batch(&batch).complete()
}

fn read_clipboard_unicode(owner: HWND) -> Option<String> {
    unsafe {
        if OpenClipboard(owner).is_err() {
            return None;
        }
        let result = (|| {
            let h = GetClipboardData(CF_UNICODETEXT_U32).ok()?;
            let hglobal = HGLOBAL(h.0);
            let byte_size = GlobalSize(hglobal);
            let max_units = (byte_size / 2).min(65536);
            if max_units == 0 {
                return None;
            }
            let ptr = GlobalLock(hglobal) as *const u16;
            if ptr.is_null() {
                return None;
            }
            // Strictly bound slice to GlobalSize BEFORE searching for NUL!
            let bounded = std::slice::from_raw_parts(ptr, max_units);
            let nul_pos = bounded
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(bounded.len());
            let s = String::from_utf16_lossy(&bounded[..nul_pos]);
            let _ = GlobalUnlock(hglobal);
            Some(s)
        })();
        let _ = CloseClipboard();
        result
    }
}

fn write_clipboard_unicode(owner: HWND, text: &str) -> Result<(), String> {
    unsafe {
        OpenClipboard(owner).map_err(|e| format!("OpenClipboard failed: {e}"))?;
        let res = (|| -> Result<(), String> {
            EmptyClipboard().map_err(|e| e.to_string())?;
            let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
            let bytes = wide.len() * 2;
            let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes).map_err(|e| e.to_string())?;
            let ptr = GlobalLock(hmem) as *mut u16;
            if ptr.is_null() {
                let _ = GlobalFree(hmem);
                return Err("GlobalLock failed".into());
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
            let _ = GlobalUnlock(hmem);
            if let Err(e) = SetClipboardData(CF_UNICODETEXT_U32, HANDLE(hmem.0)) {
                // Transfer of ownership failed -> free HGLOBAL ourselves!
                let _ = GlobalFree(hmem);
                return Err(format!("SetClipboardData failed: {e}"));
            }
            Ok(())
        })();
        let _ = CloseClipboard();
        res
    }
}
