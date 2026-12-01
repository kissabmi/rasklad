//! Hardened per-user macOS control IPC over Unix domain socket (`~/Library/Caches/rasklad/agent.sock`):
//! - Private `0700` directory created with mode `0700` and verified via open-fd `fstat` (no symlink TOCTOU)
//! - Exclusive `flock(LOCK_EX | LOCK_NB)` on `O_NOFOLLOW` `agent.lock` guards single-instance startup
//! - Removes stale `agent.sock` ONLY when verified to be a Unix socket (`is_socket()`)
//! - `0600` socket permissions + `getpeereid` UID check on BOTH server and client before reading any frame
//! - Propagates real worker `ControlResponse` (including errors) back to CLI callers for synchronous actions

use rasklad_ipc::{
    agent_control_socket_path, read_frame, write_frame, AgentStatus, ControlRequest,
    ControlResponse,
};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{self, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

/// Atomic commit/cancel handshake for synchronous `ConvertSelection` IPC calls:
/// - `PENDING`: client is waiting, worker has not committed an irreversible mutation yet.
/// - `COMMITTED`: worker won CAS immediately before AX write or `Cmd+V`; client waits for reply.
/// - `CANCELLED`: client timed out first; worker must abort without mutating selection/clipboard.
pub const CANCEL_STATE_PENDING: u8 = 0;
pub const CANCEL_STATE_COMMITTED: u8 = 1;
pub const CANCEL_STATE_CANCELLED: u8 = 2;

/// Envelope delivered from IPC server -> worker, with optional reply & atomic commit/cancel
/// handshake for actions whose actual result must be reported back to the CLI (`ConvertSelection`).
pub struct ControlMessage {
    pub request: ControlRequest,
    pub reply: Option<SyncSender<ControlResponse>>,
    pub cancel_state: Option<Arc<AtomicU8>>,
}

/// Guard keeping the exclusive single-instance `flock` alive for the lifetime of the agent.
pub struct InstanceLockGuard {
    _lock_file: File,
}

fn verify_peer_euid(stream: &UnixStream) -> Result<(), String> {
    let mut peer_uid: libc::uid_t = 0;
    let mut peer_gid: libc::gid_t = 0;
    let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut peer_uid, &mut peer_gid) };
    if rc != 0 {
        return Err("getpeereid failed on control socket".into());
    }
    let my_uid = unsafe { libc::geteuid() };
    if peer_uid != my_uid {
        return Err(format!(
            "rejected peer uid {peer_uid} (expected current eUID {my_uid})"
        ));
    }
    Ok(())
}

fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    let my_uid = unsafe { libc::geteuid() };
    if !dir.exists() {
        let mut builder = DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder
            .create(dir)
            .map_err(|e| format!("failed to create {}: {e}", dir.display()))?;
    }
    // Open directory fd with O_NOFOLLOW and verify ownership/type via fstat on the open descriptor.
    let dir_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(dir)
        .map_err(|e| format!("refusing unsafe socket directory {}: {e}", dir.display()))?;
    let meta = dir_file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_dir() || meta.uid() != my_uid {
        return Err(format!(
            "socket directory {} is owned by uid {}, expected {my_uid}",
            dir.display(),
            meta.uid()
        ));
    }
    let rc = unsafe { libc::fchmod(dir_file.as_raw_fd(), 0o700) };
    if rc != 0 {
        return Err(format!(
            "fchmod(0700) failed on {}: {}",
            dir.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

pub fn spawn_control_server(
    status: Arc<Mutex<AgentStatus>>,
    tx: Sender<ControlMessage>,
) -> Result<InstanceLockGuard, String> {
    let sock_path = agent_control_socket_path();
    let parent = sock_path
        .parent()
        .ok_or_else(|| "invalid control socket path".to_string())?;
    ensure_private_dir(parent)?;

    let lock_path = parent.join("agent.lock");
    let lock_file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&lock_path)
        .map_err(|e| format!("failed to open {}: {e}", lock_path.display()))?;
    let rc = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        return Err(format!(
            "another rasklad agent is already running (lock held on {})",
            lock_path.display()
        ));
    }

    // Safe to remove stale socket strictly while holding the exclusive flock AND ONLY if it is a socket!
    if let Ok(meta) = fs::symlink_metadata(&sock_path) {
        if !meta.file_type().is_socket() {
            return Err(format!(
                "refusing to unlink non-socket path at {}",
                sock_path.display()
            ));
        }
        let _ = fs::remove_file(&sock_path);
    }

    let listener = UnixListener::bind(&sock_path)
        .map_err(|e| format!("failed to bind {}: {e}", sock_path.display()))?;
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))
        .map_err(|e| e.to_string())?;

    thread::Builder::new()
        .name("rasklad-mac-ctl".into())
        .spawn(move || {
            for conn in listener.incoming().flatten() {
                let st = Arc::clone(&status);
                let tx_clone = tx.clone();
                let _ = thread::Builder::new()
                    .name("rasklad-mac-ctl-client".into())
                    .spawn(move || handle_client(conn, st, tx_clone));
            }
        })
        .map_err(|e| e.to_string())?;

    Ok(InstanceLockGuard {
        _lock_file: lock_file,
    })
}

fn handle_client(
    mut stream: UnixStream,
    status: Arc<Mutex<AgentStatus>>,
    tx: Sender<ControlMessage>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    if verify_peer_euid(&stream).is_err() {
        return;
    }
    if let Ok(Some(req)) = read_frame::<_, ControlRequest>(&mut stream) {
        let resp = match req {
            ControlRequest::GetStatus => {
                let snap = status.lock().unwrap().clone();
                ControlResponse::Status(snap)
            }
            ControlRequest::ConvertSelection => {
                let (reply_tx, reply_rx) = mpsc::sync_channel::<ControlResponse>(1);
                let cancel_state = Arc::new(AtomicU8::new(CANCEL_STATE_PENDING));
                if tx
                    .send(ControlMessage {
                        request: ControlRequest::ConvertSelection,
                        reply: Some(reply_tx),
                        cancel_state: Some(Arc::clone(&cancel_state)),
                    })
                    .is_err()
                {
                    ControlResponse::Error {
                        message: "agent worker is no longer running".into(),
                    }
                } else {
                    match reply_rx.recv_timeout(Duration::from_secs(2)) {
                        Ok(r) => r,
                        Err(_) => {
                            if cancel_state
                                .compare_exchange(
                                    CANCEL_STATE_PENDING,
                                    CANCEL_STATE_CANCELLED,
                                    Ordering::SeqCst,
                                    Ordering::Acquire,
                                )
                                .is_ok()
                            {
                                ControlResponse::Error {
                                    message: "timed out waiting for selection conversion".into(),
                                }
                            } else {
                                // Worker already committed AX write / Cmd+V -> wait briefly for its real result!
                                reply_rx
                                    .recv_timeout(Duration::from_secs(1))
                                    .unwrap_or_else(|_| ControlResponse::Error {
                                        message:
                                            "timed out waiting for committed selection conversion"
                                                .into(),
                                    })
                            }
                        }
                    }
                }
            }
            other => {
                let msg = format!("queued {other:?}");
                match tx.send(ControlMessage {
                    request: other,
                    reply: None,
                    cancel_state: None,
                }) {
                    Ok(()) => ControlResponse::Ok { message: msg },
                    Err(_) => ControlResponse::Error {
                        message: "agent worker is no longer running".into(),
                    },
                }
            }
        };
        let _ = write_frame(&mut stream, &resp);
    }
}

pub fn send_control_request(req: &ControlRequest) -> Result<ControlResponse, String> {
    let sock_path = agent_control_socket_path();
    let mut stream = UnixStream::connect(&sock_path).map_err(|e| {
        format!(
            "cannot connect to running rasklad agent ({}): {e}",
            sock_path.display()
        )
    })?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    verify_peer_euid(&stream)?;
    write_frame(&mut stream, req).map_err(|e| e.to_string())?;
    read_frame::<_, ControlResponse>(&mut stream)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "empty response from rasklad agent".into())
}
