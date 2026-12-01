//! Lightweight native Win32 system tray (`Shell_NotifyIconW`) + HKCU per-user autostart.
//! Properly handles packed `NOTIFYICONDATAW` (`szTip` assigned by value -> no E0793 on x86)
//! and `WIN32_ERROR` / RAII `HKEY` closing.

use rasklad_core::RaskladConfig;
use rasklad_ipc::ControlRequest;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, OnceLock};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_SZ,
};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetCursorPos, GetMessageW, LoadIconW, PostMessageW, PostQuitMessage,
    RegisterClassW, SetForegroundWindow, TrackPopupMenu, TranslateMessage, CW_USEDEFAULT,
    IDI_APPLICATION, MF_CHECKED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG, TPM_BOTTOMALIGN,
    TPM_LEFTALIGN, WM_APP, WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_RBUTTONUP, WNDCLASSW,
    WS_OVERLAPPEDWINDOW,
};

const WM_TRAYICON: u32 = WM_APP + 1;
const ID_TOGGLE_PAUSE: usize = 1001;
const ID_IGNORE_APP: usize = 1002;
const ID_AUTOSTART: usize = 1003;
const ID_OPEN_CONFIG: usize = 1004;
const ID_QUIT: usize = 1005;

struct TrayCtx {
    tx: Sender<ControlRequest>,
    paused: bool,
    layout_code: String,
    active_app: Option<String>,
    hwnd: isize,
}

static TRAY_CTX: OnceLock<Arc<Mutex<TrayCtx>>> = OnceLock::new();

pub struct WinTrayHandle {
    ctx: Arc<Mutex<TrayCtx>>,
}

impl WinTrayHandle {
    pub fn spawn(tx: Sender<ControlRequest>, initial_paused: bool) -> Self {
        let ctx = Arc::new(Mutex::new(TrayCtx {
            tx,
            paused: initial_paused,
            layout_code: "EN".into(),
            active_app: None,
            hwnd: 0,
        }));
        let _ = TRAY_CTX.set(Arc::clone(&ctx));
        let thread_ctx = Arc::clone(&ctx);
        let _ = std::thread::Builder::new()
            .name("rasklad-win-tray".into())
            .spawn(move || {
                let _ = run_tray_window(thread_ctx);
            });
        Self { ctx }
    }

    pub fn update(&self, paused: bool, layout_code: &str, active_app: Option<String>) {
        let hwnd_raw = {
            let Ok(mut s) = self.ctx.lock() else {
                return;
            };
            if s.paused == paused && s.layout_code == layout_code && s.active_app == active_app {
                return;
            }
            s.paused = paused;
            s.layout_code = layout_code.to_string();
            s.active_app = active_app;
            s.hwnd
        };
        if hwnd_raw != 0 {
            let tip = if paused {
                format!("rasklad ({layout_code} · paused)")
            } else {
                format!("rasklad ({layout_code})")
            };
            unsafe {
                let nid = build_nid(HWND(hwnd_raw as *mut _), &tip);
                let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
            }
        }
    }

    pub fn shutdown(&self) {
        let hwnd_raw = self.ctx.lock().ok().map(|s| s.hwnd).unwrap_or(0);
        if hwnd_raw != 0 {
            unsafe {
                let _ = PostMessageW(HWND(hwnd_raw as *mut _), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
    }
}

fn run_tray_window(ctx: Arc<Mutex<TrayCtx>>) -> Result<(), String> {
    unsafe {
        let hinst = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let class_name = w!("RaskladTrayWindowClass");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(tray_wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            Default::default(),
            class_name,
            w!("rasklad"),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            None,
            None,
            hinst,
            None,
        )
        .map_err(|e| format!("CreateWindowExW tray failed: {e}"))?;

        if let Ok(mut s) = ctx.lock() {
            s.hwnd = hwnd.0 as isize;
        }

        let nid = build_nid(hwnd, "rasklad");
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        let _ = DestroyWindow(hwnd);
    }
    Ok(())
}

unsafe fn build_nid(hwnd: HWND, tip: &str) -> NOTIFYICONDATAW {
    // Build tip array locally and assign field by value (avoids E0793 unaligned ref on packed x86 struct!).
    let mut tip_buf = [0u16; 128];
    for (dst, ch) in tip_buf.iter_mut().take(127).zip(tip.encode_utf16()) {
        *dst = ch;
    }
    NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAYICON,
        hIcon: LoadIconW(None, IDI_APPLICATION).unwrap_or_default(),
        szTip: tip_buf,
        ..Default::default()
    }
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    w_param: WPARAM,
    l_param: LPARAM,
) -> LRESULT {
    match msg {
        WM_TRAYICON => {
            if l_param.0 as u32 == WM_RBUTTONUP {
                show_context_menu(hwnd);
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let cmd = (w_param.0 & 0xFFFF) as usize;
            if let Some(ctx) = TRAY_CTX.get() {
                let tx = ctx.lock().ok().map(|s| s.tx.clone());
                match cmd {
                    ID_TOGGLE_PAUSE => {
                        if let Some(tx) = tx {
                            let _ = tx.send(ControlRequest::TogglePaused);
                        }
                    }
                    ID_IGNORE_APP => {
                        if let Some(tx) = tx {
                            let _ = tx.send(ControlRequest::IgnoreActiveApp);
                        }
                    }
                    ID_AUTOSTART => {
                        let currently = is_autostart_enabled();
                        let _ = set_autostart(!currently);
                    }
                    ID_OPEN_CONFIG => {
                        let path = RaskladConfig::default_path();
                        let _ = std::process::Command::new("notepad.exe").arg(path).spawn();
                    }
                    ID_QUIT => {
                        if let Some(tx) = tx {
                            let _ = tx.send(ControlRequest::Shutdown);
                        }
                        PostQuitMessage(0);
                    }
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, w_param, l_param),
    }
}

unsafe fn show_context_menu(hwnd: HWND) {
    let Ok(menu) = CreatePopupMenu() else {
        return;
    };
    let (paused, active_app) = TRAY_CTX
        .get()
        .and_then(|c| c.lock().ok().map(|s| (s.paused, s.active_app.clone())))
        .unwrap_or((false, None));

    let pause_str = to_wide_null(if paused {
        "Resume auto-switch"
    } else {
        "Pause auto-switch"
    });
    let _ = AppendMenuW(menu, MF_STRING, ID_TOGGLE_PAUSE, PCWSTR(pause_str.as_ptr()));

    if let Some(app) = active_app {
        let label = to_wide_null(&format!("Ignore app ({app})"));
        let _ = AppendMenuW(menu, MF_STRING, ID_IGNORE_APP, PCWSTR(label.as_ptr()));
    }

    let auto_flags = MF_STRING
        | if is_autostart_enabled() {
            MF_CHECKED
        } else {
            MF_UNCHECKED
        };
    let auto_str = to_wide_null("Start with Windows");
    let _ = AppendMenuW(menu, auto_flags, ID_AUTOSTART, PCWSTR(auto_str.as_ptr()));

    let cfg_str = to_wide_null("Open config.toml");
    let _ = AppendMenuW(menu, MF_STRING, ID_OPEN_CONFIG, PCWSTR(cfg_str.as_ptr()));

    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let quit_str = to_wide_null("Quit");
    let _ = AppendMenuW(menu, MF_STRING, ID_QUIT, PCWSTR(quit_str.as_ptr()));

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);
    let _ = TrackPopupMenu(
        menu,
        TPM_BOTTOMALIGN | TPM_LEFTALIGN,
        pt.x,
        pt.y,
        0,
        hwnd,
        None,
    );
    let _ = DestroyMenu(menu);
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

struct OwnedRegKey(HKEY);

impl Drop for OwnedRegKey {
    fn drop(&mut self) {
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

/// Check per-user `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\rasklad`.
pub fn is_autostart_enabled() -> bool {
    unsafe {
        let mut raw = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Run"),
            0,
            KEY_READ,
            &mut raw,
        )
        .ok()
        .is_err()
        {
            return false;
        }
        let key = OwnedRegKey(raw);
        RegQueryValueExW(key.0, w!("rasklad"), None, None, None, None)
            .ok()
            .is_ok()
    }
}

/// Enable or disable per-user Windows autostart without requiring Administrator privileges.
pub fn set_autostart(enable: bool) -> Result<(), String> {
    // Prepare executable path BEFORE opening HKEY (plus RAII OwnedRegKey guarantees close!).
    let value_bytes = if enable {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let cmd = format!("\"{}\" agent", exe.display());
        let wide = to_wide_null(&cmd);
        let bytes: Vec<u8> = wide.iter().flat_map(|u| u.to_le_bytes()).collect();
        Some(bytes)
    } else {
        None
    };

    unsafe {
        let mut raw = HKEY::default();
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Run"),
            0,
            KEY_WRITE,
            &mut raw,
        )
        .ok()
        .map_err(|e| format!("RegOpenKeyExW Run failed: {e}"))?;
        let key = OwnedRegKey(raw);

        if let Some(bytes) = value_bytes {
            RegSetValueExW(key.0, w!("rasklad"), 0, REG_SZ, Some(&bytes))
                .ok()
                .map_err(|e| format!("RegSetValueExW failed: {e}"))
        } else {
            let _ = RegDeleteValueW(key.0, w!("rasklad"));
            Ok(())
        }
    }
}
