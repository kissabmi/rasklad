use rasklad_core::{AppProfile, FieldState, Layout};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::io::{self, Read, Write};
use std::path::PathBuf;

/// Maximum serialized IPC frame size (64 KiB) to guard against malformed streams.
pub const MAX_FRAME_BYTES: usize = 64 * 1024;

/// Default privileged helper socket path on Linux.
pub const DEFAULT_HELPER_SOCKET: &str = "/run/rasklad/helper.sock";

/// Resolve the per-user private agent control socket path on Unix.
/// - Linux: `$XDG_RUNTIME_DIR/rasklad/agent.sock`, fallback `/tmp/rasklad-<uid>/agent.sock`.
/// - macOS: `~/Library/Caches/rasklad/agent.sock` (respecting Darwin's 104-byte `sun_path` limit,
///   falling back to `/tmp/rasklad-<uid>/agent.sock` if `$HOME` is exceptionally long).
pub fn agent_control_socket_path() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME") {
            if !home.is_empty() {
                let candidate = PathBuf::from(&home)
                    .join("Library")
                    .join("Caches")
                    .join("rasklad")
                    .join("agent.sock");
                if candidate.as_os_str().len() < 96 {
                    return candidate;
                }
            }
        }
        let uid = unsafe { libc::geteuid() };
        PathBuf::from(format!("/tmp/rasklad-{uid}")).join("agent.sock")
    }
    #[cfg(not(target_os = "macos"))]
    {
        if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR") {
            if !xdg.is_empty() {
                return PathBuf::from(xdg).join("rasklad").join("agent.sock");
            }
        }
        #[cfg(unix)]
        {
            let uid = unsafe { libc::geteuid() };
            PathBuf::from(format!("/tmp/rasklad-{uid}")).join("agent.sock")
        }
        #[cfg(not(unix))]
        {
            PathBuf::from("rasklad-agent.sock")
        }
    }
}

/// Physical keystroke to replay via `uinput` after layout switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayStroke {
    pub evdev_code: u16,
    pub shift: bool,
}

/// Messages sent from privileged `rasklad helper` -> unprivileged `rasklad agent`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HelperEvent {
    /// Physical keyboard key event (`value`: 1=press, 0=release, 2=repeat).
    KeyEvent {
        code: u16,
        value: i32,
        hold_id: Option<u64>,
        shift: bool,
        ctrl: bool,
        alt: bool,
        meta: bool,
        capslock: bool,
    },
    /// Confirmation sent by helper after handling `AgentCommand::ExecuteReplace`.
    /// Agent MUST only arm Undo / commit replacement count when `applied == true`.
    ReplaceResult { hold_id: u64, applied: bool },
    /// Mouse or touchpad button click observed passively (resets word buffer).
    PointerClick,
    /// `SYN_DROPPED` occurred and helper reconciled physical/virtual key states via `EVIOCGKEY`.
    SynDroppedResync,
    /// Active seat session state changed via `systemd-logind`.
    SessionState { active: bool, locked: bool },
    /// Emergency hardware chord (`LCtrl+LAlt+LShift+Esc`) released all grabs.
    PanicReleased,
    /// Snapshot of helper device topology.
    Status(HelperStatus),
    /// Pong reply to agent heartbeat.
    Pong,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HelperStatus {
    pub proxy_sysname: String,
    pub proxy_name: String,
    pub seat: String,
    pub grabbed_keyboards: Vec<String>,
    pub busy_keyboards: Vec<String>,
    pub session_active: bool,
    pub session_locked: bool,
}

/// Commands sent from `rasklad agent` -> `rasklad helper`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentCommand {
    /// Configure which trigger keys `helper` should temporarily hold before forwarding.
    SetHoldPolicy {
        active: bool,
        hold_space: bool,
        hold_enter: bool,
        hold_backspace_undo: bool,
        manual_key_code: Option<u16>,
        #[serde(default)]
        hold_ctrl_shift_space: bool,
    },
    /// Release a currently held trigger (`hold_id`), optionally emitting it plus queued keys.
    ReleasePass { hold_id: u64, emit_trigger: bool },
    /// Abort replacement after focus change: NEVER emit the held trigger (e.g. Enter!),
    /// flush only safe non-Enter queued keys.
    AbortDropTrigger { hold_id: u64 },
    /// Execute a bounded replacement bound to the active single-use `hold_id`.
    ExecuteReplace {
        hold_id: u64,
        backspaces: usize,
        replay: Vec<ReplayStroke>,
        trigger_code: Option<u16>,
        toggle_capslock: bool,
    },
    /// Request current `HelperStatus`.
    RequestStatus,
    /// Heartbeat ping.
    Ping,
}

/// Control messages between CLI / Waybar / Tray -> running `rasklad agent`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum ControlRequest {
    GetStatus,
    SetPaused { paused: bool },
    TogglePaused,
    IgnoreWord { word: String, forever: bool },
    IgnoreActiveApp,
    ConvertSelection,
    ReloadConfig,
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentStatus {
    pub running: bool,
    pub paused: bool,
    pub layout: Layout,
    pub backend: String,
    pub input_mode: String,
    pub profile: AppProfile,
    pub field_state: FieldState,
    pub active_app: Option<String>,
    pub can_hold_enter: bool,
    pub total_corrections: u64,
    pub degraded_reason: Option<String>,
    /// Optional platform-specific layout source identifier (e.g. macOS TIS ID like
    /// `com.apple.keylayout.RussianWin` or `unknown` when an unsupported IME/layout is active).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout_source_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ControlResponse {
    Ok { message: String },
    Status(AgentStatus),
    Error { message: String },
}

#[derive(Debug, thiserror::Error)]
pub enum IpcError {
    #[error("IPC I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("IPC frame too large: {0} bytes")]
    FrameTooLarge(usize),
    #[error("IPC JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Write a length-prefixed JSON frame (`u32 LE` length + UTF-8 JSON bytes).
pub fn write_frame<W: Write, T: Serialize>(writer: &mut W, msg: &T) -> Result<(), IpcError> {
    let payload = serde_json::to_vec(msg)?;
    if payload.len() > MAX_FRAME_BYTES {
        return Err(IpcError::FrameTooLarge(payload.len()));
    }
    let len = (payload.len() as u32).to_le_bytes();
    writer.write_all(&len)?;
    writer.write_all(&payload)?;
    writer.flush()?;
    Ok(())
}

/// Read one frame synchronously from a blocking stream. Returns `Ok(None)` on clean EOF.
pub fn read_frame<R: Read, T: DeserializeOwned>(reader: &mut R) -> Result<Option<T>, IpcError> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(IpcError::Io(e)),
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(IpcError::FrameTooLarge(len));
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload)?;
    let msg = serde_json::from_slice(&payload)?;
    Ok(Some(msg))
}

/// Stateful per-connection non-blocking frame decoder.
/// Safely handles partial reads across `WouldBlock` boundaries without ever tearing a frame!
#[derive(Debug, Default)]
pub struct FrameReader {
    buf: Vec<u8>,
}

#[derive(Debug)]
pub enum ReadFramesStatus {
    /// Stream still open (hit `WouldBlock` or read all available data).
    Open,
    /// Peer closed connection cleanly (EOF).
    Closed,
}

impl FrameReader {
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(4096),
        }
    }

    /// Read all currently available bytes from a non-blocking stream and decode every complete frame.
    pub fn read_available<R: Read, T: DeserializeOwned>(
        &mut self,
        reader: &mut R,
        out: &mut Vec<T>,
    ) -> Result<ReadFramesStatus, IpcError> {
        let mut tmp = [0u8; 4096];
        let mut closed = false;
        loop {
            match reader.read(&mut tmp) {
                Ok(0) => {
                    closed = true;
                    break;
                }
                Ok(n) => {
                    if self.buf.len() + n > MAX_FRAME_BYTES * 4 {
                        return Err(IpcError::FrameTooLarge(self.buf.len() + n));
                    }
                    self.buf.extend_from_slice(&tmp[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(IpcError::Io(e)),
            }
        }

        while self.buf.len() >= 4 {
            let len =
                u32::from_le_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]) as usize;
            if len > MAX_FRAME_BYTES {
                return Err(IpcError::FrameTooLarge(len));
            }
            if self.buf.len() < 4 + len {
                break;
            }
            let msg: T = serde_json::from_slice(&self.buf[4..4 + len])?;
            self.buf.drain(..4 + len);
            out.push(msg);
        }

        if closed {
            Ok(ReadFramesStatus::Closed)
        } else {
            Ok(ReadFramesStatus::Open)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    struct ChunkedReader {
        data: Vec<u8>,
        pos: usize,
        step: usize,
    }

    impl Read for ChunkedReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.pos >= self.data.len() {
                return Err(io::Error::from(io::ErrorKind::WouldBlock));
            }
            let end = (self.pos + self.step).min(self.data.len());
            let n = (end - self.pos).min(buf.len());
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            // Force a WouldBlock between every tiny chunk to exercise partial-frame buffering!
            Ok(n)
        }
    }

    #[test]
    fn roundtrip_frames_and_partial_nonblocking_chunks() {
        let mut raw = Vec::new();
        let cmd1 = AgentCommand::ExecuteReplace {
            hold_id: 42,
            backspaces: 6,
            replay: vec![ReplayStroke {
                evdev_code: 34,
                shift: false,
            }],
            trigger_code: Some(57),
            toggle_capslock: false,
        };
        let cmd2 = AgentCommand::Ping;
        write_frame(&mut raw, &cmd1).unwrap();
        write_frame(&mut raw, &cmd2).unwrap();

        // Blocking roundtrip
        let mut cur = Cursor::new(raw.clone());
        assert_eq!(
            read_frame::<_, AgentCommand>(&mut cur).unwrap(),
            Some(cmd1.clone())
        );
        assert_eq!(
            read_frame::<_, AgentCommand>(&mut cur).unwrap(),
            Some(cmd2.clone())
        );
        assert_eq!(read_frame::<_, AgentCommand>(&mut cur).unwrap(), None);

        // Non-blocking 3-byte chunked roundtrip
        let mut reader = FrameReader::new();
        let mut chunked = ChunkedReader {
            data: raw,
            pos: 0,
            step: 3,
        };
        let mut decoded: Vec<AgentCommand> = Vec::new();
        reader.read_available(&mut chunked, &mut decoded).unwrap();
        assert_eq!(decoded, vec![cmd1, cmd2]);
    }
}
