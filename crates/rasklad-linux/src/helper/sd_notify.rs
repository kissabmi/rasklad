//! Pure-Rust systemd `sd_notify` implementation (zero `libsystemd` C dependency).

use std::os::unix::net::UnixDatagram;

pub fn notify(state: &str) {
    let Ok(socket_path) = std::env::var("NOTIFY_SOCKET") else {
        return;
    };
    if socket_path.is_empty() {
        return;
    }
    let Ok(sock) = UnixDatagram::unbound() else {
        return;
    };
    // Abstract sockets start with '@' in systemd NOTIFY_SOCKET.
    if let Some(stripped) = socket_path.strip_prefix('@') {
        #[cfg(target_os = "linux")]
        {
            use std::os::linux::net::SocketAddrExt;
            use std::os::unix::net::SocketAddr;
            if let Ok(addr) = SocketAddr::from_abstract_name(stripped.as_bytes()) {
                let _ = sock.send_to_addr(state.as_bytes(), &addr);
            }
        }
    } else {
        let _ = sock.send_to(state.as_bytes(), &socket_path);
    }
}

pub fn notify_ready() {
    notify("READY=1\nSTATUS=rasklad-helper active");
}

pub fn notify_watchdog() {
    notify("WATCHDOG=1");
}

pub fn notify_stopping() {
    notify("STOPPING=1");
}
