//! Foreground focus tracking, process exe lookup, Token Integrity Level UIPI guard,
//! and UIA MTA password-field monitor.

use rasklad_core::FieldState;
use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use windows::core::PWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenIntegrityLevel,
    TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, QueryFullProcessImageNameW,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, UIA_DocumentControlTypeId, UIA_EditControlTypeId,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetGUIThreadInfo, GetWindowThreadProcessId, GUITHREADINFO,
};

const SECURITY_MANDATORY_MEDIUM_RID: u32 = 0x2000;
const SECURITY_MANDATORY_HIGH_RID: u32 = 0x3000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FocusSnapshot {
    pub hwnd_fg: isize,
    pub hwnd_focus: isize,
    pub thread_id: u32,
    pub app_id: Option<String>,
    pub uipi_blocked: bool,
    pub field_state: FieldState,
}

impl Default for FocusSnapshot {
    fn default() -> Self {
        Self {
            hwnd_fg: 0,
            hwnd_focus: 0,
            thread_id: 0,
            app_id: None,
            uipi_blocked: false,
            field_state: FieldState::Unknown,
        }
    }
}

pub fn current_process_integrity_rid() -> u32 {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return SECURITY_MANDATORY_MEDIUM_RID;
        }
        let rid = token_integrity_rid(token).unwrap_or(SECURITY_MANDATORY_MEDIUM_RID);
        let _ = CloseHandle(token);
        rid
    }
}

pub fn query_focus(self_integrity_rid: u32, uia_field_state: FieldState) -> FocusSnapshot {
    let hwnd_fg = unsafe { GetForegroundWindow() };
    if hwnd_fg.0.is_null() {
        return FocusSnapshot {
            field_state: FieldState::Unknown,
            ..Default::default()
        };
    }

    let mut pid: u32 = 0;
    let mut thread_id = unsafe { GetWindowThreadProcessId(hwnd_fg, Some(&mut pid)) };

    let mut gti = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    let hwnd_focus =
        if unsafe { GetGUIThreadInfo(thread_id, &mut gti) }.is_ok() && !gti.hwndFocus.0.is_null() {
            let focus_tid = unsafe { GetWindowThreadProcessId(gti.hwndFocus, Some(&mut pid)) };
            if focus_tid != 0 {
                thread_id = focus_tid;
            }
            gti.hwndFocus
        } else {
            hwnd_fg
        };

    let (app_id, target_rid) = inspect_process(pid);
    // True UIPI check: if target process integrity level exceeds ours (or cannot be queried),
    // skip cleanly without attempting SendInput!
    let uipi_blocked = target_rid > self_integrity_rid;

    FocusSnapshot {
        hwnd_fg: hwnd_fg.0 as isize,
        hwnd_focus: hwnd_focus.0 as isize,
        thread_id,
        app_id,
        uipi_blocked,
        field_state: uia_field_state,
    }
}

fn inspect_process(pid: u32) -> (Option<String>, u32) {
    if pid == 0 {
        return (None, SECURITY_MANDATORY_MEDIUM_RID);
    }
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return (None, SECURITY_MANDATORY_HIGH_RID);
        };
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let app_id = if QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok()
        {
            let full = String::from_utf16_lossy(&buf[..len as usize]);
            Path::new(&full)
                .file_name()
                .and_then(|s| s.to_str())
                .map(|s| s.to_string())
        } else {
            None
        };

        let rid = {
            let mut token = HANDLE::default();
            if OpenProcessToken(handle, TOKEN_QUERY, &mut token).is_ok() {
                let res = token_integrity_rid(token).unwrap_or(SECURITY_MANDATORY_HIGH_RID);
                let _ = CloseHandle(token);
                res
            } else {
                SECURITY_MANDATORY_HIGH_RID
            }
        };

        let _ = CloseHandle(handle);
        (app_id, rid)
    }
}

unsafe fn token_integrity_rid(token: HANDLE) -> Option<u32> {
    let mut needed: u32 = 0;
    let _ = GetTokenInformation(token, TokenIntegrityLevel, None, 0, &mut needed);
    if needed == 0 || needed > 4096 {
        return None;
    }
    let mut buf = vec![0u8; needed as usize];
    GetTokenInformation(
        token,
        TokenIntegrityLevel,
        Some(buf.as_mut_ptr().cast()),
        needed,
        &mut needed,
    )
    .ok()?;
    let label = &*(buf.as_ptr().cast::<TOKEN_MANDATORY_LABEL>());
    let sid = label.Label.Sid;
    let count = *GetSidSubAuthorityCount(sid);
    if count == 0 {
        return None;
    }
    let rid = *GetSidSubAuthority(sid, (count - 1) as u32);
    Some(rid)
}

fn encode_fs(fs: FieldState) -> u8 {
    match fs {
        FieldState::Unknown => 0,
        FieldState::EditableNormal => 1,
        FieldState::Password => 2,
    }
}

fn decode_fs(v: u8) -> FieldState {
    match v {
        1 => FieldState::EditableNormal,
        2 => FieldState::Password,
        _ => FieldState::Unknown,
    }
}

/// UI Automation MTA background guard & synchronous live probe (used off the hook thread!).
pub struct UiaGuard {
    state: Arc<AtomicU8>,
}

impl UiaGuard {
    pub fn start() -> Self {
        let state = Arc::new(AtomicU8::new(encode_fs(FieldState::Unknown)));
        let shared = Arc::clone(&state);
        let _ = thread::Builder::new()
            .name("rasklad-uia".into())
            .spawn(move || unsafe {
                if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
                    return;
                }
                if let Ok(uia) =
                    CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                {
                    loop {
                        let fs = probe_uia_focus(&uia);
                        shared.store(encode_fs(fs), Ordering::Release);
                        thread::sleep(Duration::from_millis(60));
                    }
                }
                shared.store(encode_fs(FieldState::Unknown), Ordering::Release);
                CoUninitialize();
            });
        Self { state }
    }

    pub fn current(&self) -> FieldState {
        decode_fs(self.state.load(Ordering::Acquire))
    }

    pub fn mark_unknown(&self) {
        self.state
            .store(encode_fs(FieldState::Unknown), Ordering::Release);
    }

    /// Perform an immediate live UIA password check on the worker thread right before SendInput.
    /// Fail-closed on `CurrentIsPassword()` error -> returns `FieldState::Unknown` (never `EditableNormal`)!
    pub fn probe_live_now(&self) -> FieldState {
        unsafe {
            let init_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
            let fs =
                CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                    .map(|uia| probe_uia_focus(&uia))
                    .unwrap_or(FieldState::Unknown);
            if init_ok {
                CoUninitialize();
            }
            self.state.store(encode_fs(fs), Ordering::Release);
            fs
        }
    }
}

unsafe fn probe_uia_focus(uia: &IUIAutomation) -> FieldState {
    let Ok(elem) = uia.GetFocusedElement() else {
        return FieldState::Unknown;
    };
    // Fail-closed: if `CurrentIsPassword()` fails, DO NOT fall through to `EditableNormal`!
    match elem.CurrentIsPassword() {
        Ok(is_pwd) if is_pwd.as_bool() => return FieldState::Password,
        Ok(_) => {}
        Err(_) => return FieldState::Unknown,
    }
    if let Ok(ct) = elem.CurrentControlType() {
        if ct == UIA_EditControlTypeId || ct == UIA_DocumentControlTypeId {
            return FieldState::EditableNormal;
        }
    }
    FieldState::Unknown
}
