//! Hardened per-user macOS control IPC over Unix domain socket (`~/Library/Caches/rasklad/agent.sock`):
//! - Private `0700` parent directory verified owned by current `eUID` (rejects symlinks)
//! - Exclusive `flock(LOCK_EX | LOCK_NB)` lockfile guards single-instance startup and stale socket cleanup
//! - `0600` socket permissions + `getpeereid` UID check on BOTH server and client before reading any frame
//! - Bounded read/write socket timeouts (2 s)

use rasklad_ipc::{
    agent_control_socket_path, read_frame, write_frame, AgentStatus, ControlRequest,
    ControlResponse,
};
use std::fs::{self, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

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
    if dir.exists() {
        let meta = fs::symlink_metadata(dir).map_err(|e| e.to_string())?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(format!(
                "refusing to use non-directory or symlink socket dir: {}",
                dir.display()
            ));
        }
        if meta.uid() != my_uid {
            return Err(format!(
                "socket directory {} is owned by uid {}, expected {my_uid}",
                dir.display(),
                meta.uid()
            ));
        }
    } else {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
    Ok(())
}

pub fn spawn_control_server(
    status: Arc<Mutex<AgentStatus>>,
    tx: Sender<ControlRequest>,
) -> Result<InstanceLockGuard, String> {
    let sock_path = agent_control_socket_path();
    let parent = sock_path
        .parent()
        .ok_or_else(|| "invalid control socket path".to_string())?;
    ensure_private_dir(parent)?;

    let lock_path = parent.join("agent.lock");
    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(&lock_path)
        .map_err(|e| format!("failed to open {}: {e}", lock_path.display()))?;
    let rc = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        return Err(format!(
            "another rasklad agent is already running (lock held on {})",
            lock_path.display()
        ));
    }

    // Safe to remove stale socket strictly while holding the exclusive flock!
    if sock_path.exists() {
        let meta = fs::symlink_metadata(&sock_path).map_err(|e| e.to_string())?;
        if meta.file_type().is_symlink() {
            return Err(format!(
                "refusing to unlink symlink at {}",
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
    tx: Sender<ControlRequest>,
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
            other => {
                let msg = format!("queued {other:?}");
                let _ = tx.send(other);
                ControlResponse::Ok { message: msg }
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
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    verify_peer_euid(&stream)?;
    write_frame(&mut stream, req).map_err(|e| e.to_string())?;
    read_frame::<_, ControlResponse>(&mut stream)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "empty response from rasklad agent".into())
}
