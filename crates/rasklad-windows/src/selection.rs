//! Safe Win32 manual selected-text conversion:
//! - Serialized via process mutex so CLI & agent cannot corrupt clipboard concurrently
//! - Creates a real `HWND_MESSAGE` clipboard owner window (honors Win32 `EmptyClipboard` contract!)
//! - Refuses BEFORE `Ctrl+C` if clipboard holds non-plain-text formats (HTML/RTF/images/files) or
//!   oversized text (> 65,536 UTF-16 code units) that cannot be fully restored
//! - Bounds UTF-16 read strictly by `GlobalSize` and rejects > 65,536 UTF-16 units (no truncation!)
//! - Frees `HGLOBAL` if `SetClipboardData` fails (zero memory leak!)
//! - Checks `GetClipboardSequenceNumber()` atomically inside `OpenClipboard` before writing AND
//!   before restoring so concurrent clipboard updates by other apps are NEVER clobbered!

use crate::clipboard_guard::{
    all_formats_restorable_plain_text, check_utf16_within_limit, decode_bounded_utf16,
    validate_post_copy_clipboard, PostCopyCheck, CF_UNICODETEXT_U32, MAX_CLIPBOARD_UTF16_UNITS,
};
use crate::inject::{send_batch, RASKLAD_MAGIC_EXTRA_INFO};
use rasklad_core::convert_selection_text;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;
use windows::core::w;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, CountClipboardFormats, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
    GetClipboardOwner, GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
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
    CreateWindowExW, DestroyWindow, GetForegroundWindow, GetWindowThreadProcessId, HWND_MESSAGE,
};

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

enum ClipboardBackup {
    Empty,
    Text(String),
}

enum CopiedSelection {
    Ok(String),
    /// Foreign process or non-plain-text formats appeared in clipboard after `Ctrl+C`:
    /// MUST abort WITHOUT overwriting or restoring over the foreign clipboard!
    Foreign(String),
    /// Copy belonged to target plain text, but decoding/validation failed (e.g. > 65,536 units):
    /// safe to restore `saved` if sequence number still matches `seq_after_copy`.
    OwnError(String),
}

pub fn convert_selected_text() -> Result<String, String> {
    let _guard = CLIPBOARD_LOCK
        .lock()
        .map_err(|_| "clipboard lock poisoned".to_string())?;
    let owner = MessageWindow::create()?;
    let fg_before = unsafe { GetForegroundWindow() };
    let mut fg_pid_before = 0u32;
    if !fg_before.0.is_null() {
        let _ = unsafe { GetWindowThreadProcessId(fg_before, Some(&mut fg_pid_before)) };
    }

    // Refuse BEFORE `Ctrl+C` if the existing clipboard cannot be fully read & restored
    // (e.g. > 65,536 UTF-16 code units, HTML/RTF/image/file formats, or locked clipboard)!
    let saved = snapshot_clipboard_before_copy(owner.0)?;
    let seq_before = unsafe { GetClipboardSequenceNumber() };

    if !send_ctrl_chord(VK_C.0) {
        return Err("SendInput Ctrl+C was only partially delivered".into());
    }
    thread::sleep(Duration::from_millis(75));

    let seq_after_copy = unsafe { GetClipboardSequenceNumber() };
    if seq_after_copy == seq_before {
        return Err("target application did not copy any selection".into());
    }

    let selected =
        match read_copied_selection_checked(owner.0, fg_before, fg_pid_before, seq_after_copy) {
            CopiedSelection::Ok(text) => text,
            CopiedSelection::Foreign(err) => return Err(err),
            CopiedSelection::OwnError(err) => {
                restore_clipboard_if_seq(owner.0, &saved, seq_after_copy);
                return Err(err);
            }
        };
    if selected.trim().is_empty() {
        restore_clipboard_if_seq(owner.0, &saved, seq_after_copy);
        return Err("selection is empty".into());
    }

    // Re-verify foreground window has NOT changed before writing & pasting converted text!
    let fg_now = unsafe { GetForegroundWindow() };
    if fg_now != fg_before {
        restore_clipboard_if_seq(owner.0, &saved, seq_after_copy);
        return Err("foreground window changed during selection conversion; aborted".into());
    }

    let (converted, _target) = convert_selection_text(&selected, None);
    if let Err(err) = check_utf16_within_limit(&converted, MAX_CLIPBOARD_UTF16_UNITS) {
        restore_clipboard_if_seq(owner.0, &saved, seq_after_copy);
        return Err(err.into());
    }
    let our_write_seq = match write_clipboard_unicode_if_seq(owner.0, &converted, seq_after_copy) {
        Ok(seq) => seq,
        Err(err) => {
            restore_clipboard_if_seq(owner.0, &saved, seq_after_copy);
            return Err(err);
        }
    };

    let paste_ok = send_ctrl_chord(VK_V.0);
    thread::sleep(Duration::from_millis(75));

    // Only restore original clipboard if NO other application overwrote clipboard since our write!
    restore_clipboard_if_seq(owner.0, &saved, our_write_seq);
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

fn snapshot_clipboard_before_copy(owner: HWND) -> Result<ClipboardBackup, String> {
    unsafe {
        OpenClipboard(owner).map_err(|e| format!("failed to open clipboard before Ctrl+C: {e}"))?;
        let res = (|| -> Result<ClipboardBackup, String> {
            let formats = enumerate_open_clipboard_formats();
            if formats.is_empty() {
                if CountClipboardFormats() == 0 {
                    return Ok(ClipboardBackup::Empty);
                }
                return Err("failed to enumerate existing clipboard formats; aborted".into());
            }
            if !all_formats_restorable_plain_text(&formats) {
                return Err(
                    "existing clipboard contains non-plain-text formats (e.g. HTML/RTF/image/files) that cannot be fully restored; aborted"
                        .into(),
                );
            }
            if IsClipboardFormatAvailable(CF_UNICODETEXT_U32).is_ok() {
                let text = read_open_clipboard_unicode_checked()?;
                Ok(ClipboardBackup::Text(text))
            } else {
                Err("existing clipboard lacks CF_UNICODETEXT; refusing to overwrite".into())
            }
        })();
        let _ = CloseClipboard();
        res
    }
}

fn read_copied_selection_checked(
    owner: HWND,
    fg_before: HWND,
    fg_pid_before: u32,
    expected_seq: u32,
) -> CopiedSelection {
    unsafe {
        if let Err(e) = OpenClipboard(owner) {
            return CopiedSelection::Foreign(format!("failed to open clipboard after Ctrl+C: {e}"));
        }
        let res = (|| -> CopiedSelection {
            if GetClipboardSequenceNumber() != expected_seq {
                return CopiedSelection::Foreign(
                    "clipboard changed concurrently after Ctrl+C; refusing to overwrite".into(),
                );
            }
            let (clip_owner_hwnd, clip_owner_pid) = match GetClipboardOwner() {
                Ok(clip_owner) if !clip_owner.0.is_null() => {
                    let mut owner_pid = 0u32;
                    let _ = GetWindowThreadProcessId(clip_owner, Some(&mut owner_pid));
                    (clip_owner.0 as usize, owner_pid)
                }
                _ => (0, 0),
            };
            let formats = enumerate_open_clipboard_formats();
            match validate_post_copy_clipboard(
                fg_before.0 as usize,
                fg_pid_before,
                clip_owner_hwnd,
                clip_owner_pid,
                &formats,
            ) {
                PostCopyCheck::Allow => {}
                PostCopyCheck::ForeignOwner => {
                    return CopiedSelection::Foreign(
                        "clipboard owner differs from target foreground process after Ctrl+C; refusing to overwrite foreign clipboard".into(),
                    );
                }
                PostCopyCheck::NonPlainTextFormats => {
                    return CopiedSelection::Foreign(
                        "copied clipboard contains non-plain-text formats; refusing to overwrite"
                            .into(),
                    );
                }
            }
            if formats.is_empty() {
                if CountClipboardFormats() == 0 {
                    return CopiedSelection::OwnError("copied clipboard is empty".into());
                }
                return CopiedSelection::Foreign(
                    "failed to enumerate clipboard formats after Ctrl+C; refusing to overwrite"
                        .into(),
                );
            }
            if IsClipboardFormatAvailable(CF_UNICODETEXT_U32).is_err() {
                return CopiedSelection::Foreign(
                    "copied clipboard lacks CF_UNICODETEXT; refusing to overwrite".into(),
                );
            }
            match read_open_clipboard_unicode_checked() {
                Ok(text) => CopiedSelection::Ok(text),
                Err(err) => CopiedSelection::OwnError(err),
            }
        })();
        let _ = CloseClipboard();
        res
    }
}

unsafe fn enumerate_open_clipboard_formats() -> Vec<u32> {
    let mut formats = Vec::new();
    let mut fmt = EnumClipboardFormats(0);
    while fmt != 0 {
        formats.push(fmt);
        fmt = EnumClipboardFormats(fmt);
    }
    formats
}

unsafe fn read_open_clipboard_unicode_checked() -> Result<String, String> {
    let h = GetClipboardData(CF_UNICODETEXT_U32)
        .map_err(|e| format!("GetClipboardData(CF_UNICODETEXT) failed: {e}"))?;
    let hglobal = HGLOBAL(h.0);
    let byte_size = GlobalSize(hglobal);
    let total_units = byte_size / 2;
    if total_units == 0 {
        return Ok(String::new());
    }
    let inspect_units = total_units.min(MAX_CLIPBOARD_UTF16_UNITS + 1);
    let ptr = GlobalLock(hglobal) as *const u16;
    if ptr.is_null() {
        return Err("GlobalLock(CF_UNICODETEXT) returned null".into());
    }
    // Strictly bound slice to GlobalSize and reject text exceeding MAX_CLIPBOARD_UTF16_UNITS
    // instead of silently truncating!
    let bounded = std::slice::from_raw_parts(ptr, inspect_units);
    let decoded = decode_bounded_utf16(bounded, total_units, MAX_CLIPBOARD_UTF16_UNITS)
        .map_err(str::to_string);
    let _ = GlobalUnlock(hglobal);
    decoded
}

/// Atomically verify `GetClipboardSequenceNumber() == expected_seq`, write `text`, and return
/// the exact post-write sequence number while still holding the clipboard open.
fn write_clipboard_unicode_if_seq(
    owner: HWND,
    text: &str,
    expected_seq: u32,
) -> Result<u32, String> {
    unsafe {
        OpenClipboard(owner).map_err(|e| format!("OpenClipboard failed: {e}"))?;
        let res = (|| -> Result<u32, String> {
            if GetClipboardSequenceNumber() != expected_seq {
                return Err("clipboard changed concurrently before write; aborted".into());
            }
            write_open_clipboard_unicode(text)?;
            Ok(GetClipboardSequenceNumber())
        })();
        let _ = CloseClipboard();
        res
    }
}

/// Atomically verify `GetClipboardSequenceNumber() == expected_seq` inside `OpenClipboard`
/// before restoring `backup`, so another app's concurrent clipboard write is never overwritten!
fn restore_clipboard_if_seq(owner: HWND, backup: &ClipboardBackup, expected_seq: u32) {
    unsafe {
        if OpenClipboard(owner).is_err() {
            return;
        }
        if GetClipboardSequenceNumber() == expected_seq {
            match backup {
                ClipboardBackup::Text(orig) => {
                    let _ = write_open_clipboard_unicode(orig);
                }
                ClipboardBackup::Empty => {
                    let _ = EmptyClipboard();
                }
            }
        }
        let _ = CloseClipboard();
    }
}

unsafe fn write_open_clipboard_unicode(text: &str) -> Result<(), String> {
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
}
