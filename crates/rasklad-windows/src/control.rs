//! Hardened per-user Windows control IPC via Named Pipe:
//! - Pipe name derived from current user's exact Windows SID (`\\.\pipe\rasklad-agent-<SID>`)
//! - Owner-only SDDL DACL (`D:(A;;GA;;;<SID>)`)
//! - `FILE_FLAG_FIRST_PIPE_INSTANCE` + `PIPE_REJECT_REMOTE_CLIENTS`
//! - Client opens with `SECURITY_IDENTIFICATION` (blocks impersonation)
//! - Handles each connected client on a short-lived thread + `FlushFileBuffers` before disconnect!

use rasklad_ipc::{read_frame, write_frame, AgentStatus, ControlRequest, ControlResponse};
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    GetTokenInformation, TokenUser, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
    TOKEN_USER,
};
use windows::Win32::Storage::FileSystem::{
    FlushFileBuffers, ReadFile, WriteFile, FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX,
    SECURITY_IDENTIFICATION,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

pub fn current_user_sid_string() -> Option<String> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).ok()?;
        let mut needed: u32 = 0;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
        if needed == 0 || needed > 4096 {
            let _ = CloseHandle(token);
            return None;
        }
        let mut buf = vec![0u8; needed as usize];
        let ok = GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            needed,
            &mut needed,
        );
        let _ = CloseHandle(token);
        ok.ok()?;
        let user = &*(buf.as_ptr().cast::<TOKEN_USER>());
        let mut sid_pwstr = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut sid_pwstr).ok()?;
        let s = sid_pwstr.to_string().ok();
        let _ = LocalFree(HLOCAL(sid_pwstr.0.cast()));
        s
    }
}

pub fn pipe_name() -> String {
    let sid = current_user_sid_string().unwrap_or_else(|| "local".into());
    format!(r"\\.\pipe\rasklad-agent-{sid}")
}

fn create_pipe_instance(
    wide_name: &[u16],
    sddl_wide: &[u16],
    first: bool,
) -> Result<HANDLE, String> {
    unsafe {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl_wide.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
        .map_err(|e| format!("ConvertStringSecurityDescriptorToSecurityDescriptorW failed: {e}"))?;

        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };
        let mut open_mode = PIPE_ACCESS_DUPLEX;
        if first {
            open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }
        let handle = CreateNamedPipeW(
            PCWSTR(wide_name.as_ptr()),
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            8,
            65536,
            65536,
            500,
            Some(&sa),
        );
        let _ = LocalFree(HLOCAL(sd.0));
        if handle.is_invalid() {
            return Err(format!(
                "CreateNamedPipeW failed (another rasklad agent may already be running): {}",
                io::Error::last_os_error()
            ));
        }
        Ok(handle)
    }
}

pub fn spawn_control_pipe_server(
    status: Arc<Mutex<AgentStatus>>,
    tx: Sender<ControlRequest>,
) -> Result<(), String> {
    let sid = current_user_sid_string()
        .ok_or_else(|| "unable to resolve current user SID for secure Named Pipe".to_string())?;
    let name = format!(r"\\.\pipe\rasklad-agent-{sid}");
    let sddl = format!("D:(A;;GA;;;{sid})");
    let wide_name: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let sddl_wide: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();

    // Claim the exclusive first instance BEFORE spawning the background server thread!
    let first_handle = create_pipe_instance(&wide_name, &sddl_wide, true)?;
    let first_raw = first_handle.0 as usize;

    thread::Builder::new()
        .name("rasklad-win-ctl".into())
        .spawn(move || {
            let mut next_handle = Some(HANDLE(first_raw as *mut _));
            loop {
                let handle = match next_handle.take() {
                    Some(h) => h,
                    None => match create_pipe_instance(&wide_name, &sddl_wide, false) {
                        Ok(h) => h,
                        Err(_) => {
                            thread::sleep(std::time::Duration::from_millis(200));
                            continue;
                        }
                    },
                };
                if unsafe { ConnectNamedPipe(handle, None) }.is_err() {
                    let err = io::Error::last_os_error();
                    // ERROR_PIPE_CONNECTED (535) means client connected before ConnectNamedPipe.
                    if err.raw_os_error() != Some(535) {
                        unsafe {
                            let _ = OwnedHandle::from_raw_handle(handle.0);
                        }
                        continue;
                    }
                }
                let raw_ptr = handle.0 as usize;
                let st = Arc::clone(&status);
                let tx_clone = tx.clone();
                let _ = thread::Builder::new()
                    .name("rasklad-win-ctl-client".into())
                    .spawn(move || {
                        let h = HANDLE(raw_ptr as *mut _);
                        let mut pipe = PipeStream { handle: h };
                        if let Ok(Some(req)) = read_frame::<_, ControlRequest>(&mut pipe) {
                            let resp = match req {
                                ControlRequest::GetStatus => {
                                    let snap = st.lock().unwrap().clone();
                                    ControlResponse::Status(snap)
                                }
                                other => {
                                    let msg = format!("queued {other:?}");
                                    let _ = tx_clone.send(other);
                                    ControlResponse::Ok { message: msg }
                                }
                            };
                            let _ = write_frame(&mut pipe, &resp);
                            // Flush response completely before disconnecting pipe so client never gets truncated!
                            unsafe {
                                let _ = FlushFileBuffers(h);
                            }
                        }
                        unsafe {
                            let _ = DisconnectNamedPipe(h);
                            let _owned = OwnedHandle::from_raw_handle(h.0);
                        }
                    });
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn send_control_request(req: &ControlRequest) -> Result<ControlResponse, String> {
    let name = pipe_name();
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .security_qos_flags(SECURITY_IDENTIFICATION.0)
        .open(&name)
        .map_err(|e| format!("cannot connect to running rasklad agent ({name}): {e}"))?;
    write_frame(&mut file, req).map_err(|e| e.to_string())?;
    read_frame::<_, ControlResponse>(&mut file)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "empty response from rasklad agent".into())
}

struct PipeStream {
    handle: HANDLE,
}

impl Read for PipeStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut read_bytes: u32 = 0;
        let res = unsafe { ReadFile(self.handle, Some(buf), Some(&mut read_bytes), None) };
        res.map_err(|e| io::Error::other(e.to_string()))?;
        Ok(read_bytes as usize)
    }
}

impl Write for PipeStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut written: u32 = 0;
        let res = unsafe { WriteFile(self.handle, Some(buf), Some(&mut written), None) };
        res.map_err(|e| io::Error::other(e.to_string()))?;
        Ok(written as usize)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
