pub mod auth;
pub mod logind;
pub mod netlink;
pub mod router;
pub mod sd_notify;
pub mod uinput_raw;

use crate::helper::auth::peer_credentials;
use crate::helper::logind::{
    probe_device_seat, seat_for_virtual_device, seats_compatible_for_grab,
    seats_compatible_for_grab_state, select_mismatched_grabbed_ids, ActiveGraphicalSession,
    DeviceSeat, LogindMonitor,
};
use crate::helper::netlink::UeventWatcher;
use crate::helper::router::{InputRouter, RouterIo};
use crate::helper::uinput_raw::RawVirtualKeyboard;
use evdev::{Device, EventType, InputEvent, Key, LedType};
use rasklad_ipc::{
    write_frame, AgentCommand, FrameReader, HelperEvent, HelperStatus, ReadFramesStatus,
    DEFAULT_HELPER_SOCKET,
};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::RawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const LOGIND_STALE_TIMEOUT: Duration = Duration::from_millis(1500);
const PROXY_DEVICE_NAME: &str = "rasklad-virtual-keyboard";

// Linux `<linux/input-event-codes.h>` constants:
const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const SYN_REPORT: u16 = 0;
const SYN_DROPPED: u16 = 3;

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_stop_signal(_sig: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
}

struct WakePipe {
    read_fd: RawFd,
    write_fd: RawFd,
}

impl WakePipe {
    fn new() -> io::Result<Self> {
        let mut fds = [0 as libc::c_int; 2];
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            read_fd: fds[0],
            write_fd: fds[1],
        })
    }

    fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            let n = unsafe { libc::read(self.read_fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }
}

impl Drop for WakePipe {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.read_fd);
            libc::close(self.write_fd);
        }
    }
}

struct GrabbedKeyboard {
    id: u64,
    path: PathBuf,
    name: String,
    device: Device,
    dropping: bool,
}

struct PassivePointer {
    path: PathBuf,
    device: Device,
}

struct ClientConn {
    stream: UnixStream,
    reader: FrameReader,
    uid: u32,
}

struct LiveRouterIo<'a> {
    uinput: &'a mut RawVirtualKeyboard,
    pointers: &'a mut [PassivePointer],
    client: &'a mut Option<ClientConn>,
    session_wake_fd: RawFd,
    capturing: bool,
    client_broken: bool,
}

impl LiveRouterIo<'_> {
    fn drain_pointer_clicked(&mut self, ptr_idx: usize) -> bool {
        let mut clicked = false;
        if let Some(ptr) = self.pointers.get_mut(ptr_idx) {
            if let Ok(events) = ptr.device.fetch_events() {
                for ev in events {
                    if ev.event_type() == EventType::KEY
                        && ev.value() == 1
                        && matches!(ev.code(), 272..=276 | 330)
                    {
                        clicked = true;
                    }
                }
            }
        }
        clicked
    }
}

impl RouterIo for LiveRouterIo<'_> {
    fn emit_key(&mut self, code: u16, value: i32) {
        self.uinput.emit_key(code, value);
    }

    fn emit_syn(&mut self) {
        self.uinput.emit_syn();
    }

    fn should_capture(&self) -> bool {
        self.capturing && !self.client_broken
    }

    /// Yield for `2 ms` whenever raw emitted `input_event`s reach 40 (well below Linux kernel
    /// `evdev`'s 64-event `EVDEV_MIN_BUFFER_SIZE` ring buffer) so long replacements never trigger
    /// `SYN_DROPPED`. Never writes to client socket mid-burst!
    fn pace_burst(&mut self, check_abort: bool) -> (bool, bool) {
        let deadline = Instant::now() + Duration::from_millis(2);
        let mut clicked = false;
        let mut session_event = false;

        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let timeout_ms = rem.as_micros().div_ceil(1000).clamp(1, 2) as libc::c_int;
            let mut pfds: Vec<libc::pollfd> = Vec::with_capacity(self.pointers.len() + 1);
            let ptr_offset = if check_abort {
                pfds.push(poll_in(self.session_wake_fd));
                1
            } else {
                0
            };
            for p in self.pointers.iter() {
                pfds.push(poll_in(p.device.as_raw_fd()));
            }
            if pfds.is_empty() {
                std::thread::sleep(rem);
                break;
            }
            let rc =
                unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) };
            if rc < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if rc == 0 {
                continue;
            }
            if check_abort && (pfds[0].revents & libc::POLLIN) != 0 {
                session_event = true;
            }
            for (i, pfd) in pfds[ptr_offset..].iter().enumerate() {
                if (pfd.revents & libc::POLLIN) != 0 && self.drain_pointer_clicked(i) {
                    clicked = true;
                }
            }
            if check_abort && (clicked || session_event || STOP_REQUESTED.load(Ordering::SeqCst)) {
                break;
            }
        }
        let aborted =
            check_abort && (clicked || session_event || STOP_REQUESTED.load(Ordering::SeqCst));
        (aborted, clicked)
    }

    /// Non-blocking (0 ms) check for unread pointer clicks, pending logind session change/lock,
    /// or helper shutdown — runs before first Backspace and every delayed `KEY_ENTER`!
    fn check_abort_nonblocking(&mut self) -> (bool, bool) {
        let mut clicked = false;
        for i in 0..self.pointers.len() {
            if self.drain_pointer_clicked(i) {
                clicked = true;
            }
        }
        let mut s_pfd = poll_in(self.session_wake_fd);
        let session_event = unsafe { libc::poll(&mut s_pfd as *mut libc::pollfd, 1, 0) } > 0
            && (s_pfd.revents & libc::POLLIN) != 0;
        let aborted = clicked || session_event || STOP_REQUESTED.load(Ordering::SeqCst);
        (aborted, clicked)
    }

    fn send_event(&mut self, event: &HelperEvent) {
        if self.client_broken {
            return;
        }
        let Some(client) = self.client.as_mut() else {
            return;
        };
        let _ = client.stream.set_nonblocking(false);
        let _ = client
            .stream
            .set_write_timeout(Some(Duration::from_millis(50)));
        let res = write_frame(&mut client.stream, event);
        let _ = client.stream.set_nonblocking(true);
        if res.is_err() {
            self.client_broken = true;
        }
    }

    fn now(&self) -> Instant {
        Instant::now()
    }
}

pub fn run_helper(socket_path: Option<&Path>) -> io::Result<()> {
    install_signal_handlers();

    let sock_path = socket_path.unwrap_or_else(|| Path::new(DEFAULT_HELPER_SOCKET));
    if let Some(parent) = sock_path.parent() {
        fs::create_dir_all(parent)?;
    }
    if sock_path.exists() {
        let _ = fs::remove_file(sock_path);
    }

    let listener = UnixListener::bind(sock_path)?;
    fs::set_permissions(sock_path, fs::Permissions::from_mode(0o666))?;
    listener.set_nonblocking(true)?;

    let uinput = RawVirtualKeyboard::create(PROXY_DEVICE_NAME)?;
    let proxy_sysname = uinput.sysname().to_string();

    // Give Wayland/X11/libinput a brief moment to register our virtual keyboard before grabbing.
    thread::sleep(Duration::from_millis(100));

    let uevent = UeventWatcher::open().ok();
    let logind = LogindMonitor::connect();
    let session_pipe = Arc::new(WakePipe::new()?);
    let shared_session: Arc<Mutex<Option<ActiveGraphicalSession>>> = Arc::new(Mutex::new(None));
    let preferred_uid_atomic = Arc::new(AtomicU32::new(u32::MAX));
    let start_epoch = Instant::now();
    // Milliseconds since `start_epoch` of the last successful logind session poll; 0 = none yet.
    // Fail-closed: if the background logind monitor ever fails to connect or stalls > 1.5 s,
    // the hot loop revokes active keyboard grabs immediately!
    let logind_heartbeat_ms = Arc::new(AtomicU64::new(0));

    // Poll `systemd-logind` strictly off the hot input thread so D-Bus calls NEVER introduce
    // keyboard latency (0 ms D-Bus overhead in the main evdev/uinput loop)!
    {
        let sess_bg = Arc::clone(&shared_session);
        let uid_bg = Arc::clone(&preferred_uid_atomic);
        let pipe_bg = Arc::clone(&session_pipe);
        let hb_bg = Arc::clone(&logind_heartbeat_ms);
        thread::Builder::new()
            .name("rasklad-logind".into())
            .spawn(move || {
                let mut bg_logind = LogindMonitor::connect();
                let mut prev: Option<ActiveGraphicalSession> = None;
                let mut had_initial = false;
                while !STOP_REQUESTED.load(Ordering::Acquire) {
                    let raw_uid = uid_bg.load(Ordering::Acquire);
                    let pref = (raw_uid != u32::MAX).then_some(raw_uid);
                    let curr = bg_logind.query_active_session(pref);
                    let mut was_revoked = false;
                    if curr.is_some() {
                        let ms = start_epoch.elapsed().as_millis().max(1) as u64;
                        was_revoked = hb_bg.swap(ms, Ordering::AcqRel) == 0;
                    } else {
                        // Re-attempt connection next tick if bus dropped; do NOT refresh heartbeat!
                        bg_logind = LogindMonitor::connect();
                    }
                    if !had_initial || was_revoked || curr != prev {
                        had_initial = true;
                        prev = curr.clone();
                        if let Ok(mut guard) = sess_bg.lock() {
                            *guard = curr;
                        }
                        let b: u8 = 1;
                        unsafe {
                            let _ = libc::write(pipe_bg.write_fd, (&b as *const u8).cast(), 1);
                        }
                    }
                    for _ in 0..5 {
                        if STOP_REQUESTED.load(Ordering::Acquire) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(50));
                    }
                }
            })?;
    }

    tracing::info!(
        socket = %sock_path.display(),
        proxy_sysname = %proxy_sysname,
        "rasklad-helper started"
    );
    sd_notify::notify_ready();

    let mut state = HelperState {
        uinput,
        session_wake_fd: session_pipe.read_fd,
        proxy_sysname,
        keyboards: Vec::new(),
        pointers: Vec::new(),
        busy_keyboards: Vec::new(),
        deferred_grab_paths: HashSet::new(),
        next_kb_id: 1,
        router: InputRouter::new(),
        session: None,
        client: None,
        preferred_uid_atomic: Arc::clone(&preferred_uid_atomic),
    };

    let mut last_watchdog = Instant::now();
    let mut last_deferred_retry = Instant::now();
    let mut devices_dirty = false;

    while !STOP_REQUESTED.load(Ordering::SeqCst) {
        let now = Instant::now();

        // 1. Feed external systemd WatchdogSec strictly from the live input loop!
        if now.duration_since(last_watchdog) >= Duration::from_millis(500) {
            sd_notify::notify_watchdog();
            last_watchdog = now;
        }

        // 2. Enforce fail-closed logind heartbeat freshness: if the background monitor stalls
        // or loses D-Bus > 1.5 s, revoke all active keyboard grabs immediately!
        if state.session.is_some() {
            let now_ms = start_epoch.elapsed().as_millis() as u64;
            let hb_ms = logind_heartbeat_ms.load(Ordering::Acquire);
            if hb_ms == 0 || now_ms.saturating_sub(hb_ms) > LOGIND_STALE_TIMEOUT.as_millis() as u64
            {
                tracing::warn!("logind monitor heartbeat stale (>1.5s); revoking keyboard grabs");
                logind_heartbeat_ms.store(0, Ordering::Release);
                state.on_session_changed(None);
            }
        }

        // 3. Enforce hold watchdog (250 ms) so stalled agent NEVER freezes keyboard!
        state.check_hold_timeout();

        // 4. Retry deferred grabs (keyboards that had a key held during prior scan) or hotplug rescans.
        if !state.deferred_grab_paths.is_empty()
            && now.duration_since(last_deferred_retry) >= Duration::from_millis(150)
        {
            devices_dirty = true;
            last_deferred_retry = now;
        }
        if devices_dirty {
            devices_dirty = false;
            if state.should_capture_devices() {
                state.rescan_devices();
            }
        }

        // 5. Build pollfd table.
        let mut pfds: Vec<libc::pollfd> = Vec::with_capacity(18);
        let listener_idx = pfds.len();
        pfds.push(poll_in(listener.as_raw_fd()));

        let session_wake_idx = pfds.len();
        pfds.push(poll_in(session_pipe.read_fd));

        let client_idx = state.client.as_ref().map(|c| {
            let idx = pfds.len();
            pfds.push(poll_in(c.stream.as_raw_fd()));
            idx
        });

        let uevent_idx = uevent.as_ref().map(|u| {
            let idx = pfds.len();
            pfds.push(poll_in(u.raw_fd()));
            idx
        });

        let uinput_idx = pfds.len();
        pfds.push(poll_in(state.uinput.raw_fd()));

        let kb_start = pfds.len();
        for kb in &state.keyboards {
            pfds.push(poll_in(kb.device.as_raw_fd()));
        }
        let kb_end = pfds.len();

        let ptr_start = pfds.len();
        for ptr in &state.pointers {
            pfds.push(poll_in(ptr.device.as_raw_fd()));
        }
        let ptr_end = pfds.len();

        let poll_ms = if state.router.has_active_hold() {
            10
        } else {
            50
        };
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, poll_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }

        // Background logind session/lock state updates (0 ms D-Bus in hot loop).
        if (pfds[session_wake_idx].revents & libc::POLLIN) != 0 {
            session_pipe.drain();
            if let Ok(guard) = shared_session.lock() {
                if *guard != state.session {
                    state.on_session_changed(guard.clone());
                }
            }
        }

        // Accept new authenticated agent connections.
        if (pfds[listener_idx].revents & libc::POLLIN) != 0 {
            while let Ok((stream, _)) = listener.accept() {
                state.handle_new_client(stream, &logind, &logind_heartbeat_ms, start_epoch);
            }
        }

        // Hotplug netlink uevents.
        if let Some(idx) = uevent_idx {
            if (pfds[idx].revents & libc::POLLIN) != 0
                && uevent
                    .as_ref()
                    .is_some_and(UeventWatcher::drain_input_change)
            {
                devices_dirty = true;
            }
        }

        // Reverse EV_LED events from virtual keyboard -> physical keyboards.
        if (pfds[uinput_idx].revents & libc::POLLIN) != 0 {
            state.forward_uinput_leds();
        }

        // Commands from connected agent.
        if let Some(idx) = client_idx {
            if (pfds[idx].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
                state.drain_client_commands();
            }
        }

        // Physical keyboard events (read raw `libc::input_event` to observe real `SYN_DROPPED = 3`!).
        let mut removed_kb_ids = Vec::new();
        for (i, pfd) in pfds[kb_start..kb_end].iter().enumerate() {
            let err_or_hup = (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0;
            if err_or_hup || ((pfd.revents & libc::POLLIN) != 0 && state.process_keyboard(i)) {
                if let Some(kb) = state.keyboards.get(i) {
                    removed_kb_ids.push(kb.id);
                }
            }
        }
        if !removed_kb_ids.is_empty() {
            state.remove_keyboards(&removed_kb_ids);
            devices_dirty = true;
        }

        // Passive pointer click events.
        let mut need_ptr_rescan = false;
        for (i, pfd) in pfds[ptr_start..ptr_end].iter().enumerate() {
            let err_or_hup = (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0;
            if err_or_hup || ((pfd.revents & libc::POLLIN) != 0 && state.process_pointer(i)) {
                need_ptr_rescan = true;
            }
        }
        if need_ptr_rescan {
            devices_dirty = true;
        }
    }

    sd_notify::notify_stopping();
    STOP_REQUESTED.store(true, Ordering::SeqCst);
    // Release physical keyboards IMMEDIATELY before process teardown (never block on D-Bus!).
    state.release_all_devices();
    let _ = fs::remove_file(sock_path);
    tracing::info!("rasklad-helper stopped cleanly");
    Ok(())
}

struct HelperState {
    uinput: RawVirtualKeyboard,
    session_wake_fd: RawFd,
    proxy_sysname: String,
    keyboards: Vec<GrabbedKeyboard>,
    pointers: Vec<PassivePointer>,
    busy_keyboards: Vec<String>,
    deferred_grab_paths: HashSet<PathBuf>,
    next_kb_id: u64,
    router: InputRouter,
    session: Option<ActiveGraphicalSession>,
    client: Option<ClientConn>,
    preferred_uid_atomic: Arc<AtomicU32>,
}

impl HelperState {
    fn session_unlocked(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.active && !s.locked)
    }

    fn active_seat(&self) -> Option<&str> {
        self.session.as_ref().map(|s| s.seat.as_str())
    }

    fn should_capture_devices(&self) -> bool {
        !self.router.panic_bypass
            && self.session_unlocked()
            && self
                .client
                .as_ref()
                .is_some_and(|c| self.session.as_ref().is_some_and(|s| s.uid == c.uid))
    }

    fn with_router_io<R>(
        &mut self,
        capturing: bool,
        f: impl FnOnce(&mut InputRouter, &mut LiveRouterIo<'_>) -> R,
    ) -> R {
        let mut io = LiveRouterIo {
            uinput: &mut self.uinput,
            pointers: &mut self.pointers,
            client: &mut self.client,
            session_wake_fd: self.session_wake_fd,
            capturing,
            client_broken: false,
        };
        let res = f(&mut self.router, &mut io);
        let broken = io.client_broken;
        if broken {
            self.disconnect_client();
        }
        res
    }

    fn on_session_changed(&mut self, new_session: Option<ActiveGraphicalSession>) {
        let prev_seat = self.session.as_ref().map(|s| s.seat.clone());
        let new_seat = new_session.as_ref().map(|s| s.seat.clone());
        self.session = new_session;
        let active = self.session.as_ref().is_some_and(|s| s.active);
        let locked = self.session.as_ref().is_none_or(|s| s.locked);

        if !self.should_capture_devices() || prev_seat != new_seat {
            let cap = self.should_capture_devices();
            self.with_router_io(cap, |router, io| {
                router.abort_hold_passthrough(io, false, true);
            });
            self.release_all_devices();
        }
        if self.should_capture_devices() {
            self.rescan_devices();
        }

        self.send_event(&HelperEvent::SessionState { active, locked });
    }

    fn handle_new_client(
        &mut self,
        stream: UnixStream,
        logind: &LogindMonitor,
        logind_heartbeat_ms: &AtomicU64,
        start_epoch: Instant,
    ) {
        // Reject duplicate connections BEFORE making any D-Bus call so an already-active keyboard
        // loop can NEVER be stalled by spurious connections to helper.sock!
        if self.client.is_some() {
            tracing::warn!("rejecting duplicate helper client");
            return;
        }
        let Ok(cred) = peer_credentials(&stream) else {
            return;
        };
        // Re-query logind directly for this connecting UID to bind to its exact seat!
        let sess = logind.query_active_session(Some(cred.uid));
        let Some(sess) = sess else {
            tracing::warn!(
                uid = cred.uid,
                pid = cred.pid,
                "rejecting helper client: no active local graphical session for UID"
            );
            return;
        };
        if cred.uid != sess.uid {
            tracing::warn!(
                peer_uid = cred.uid,
                session_uid = sess.uid,
                "rejecting helper client: UID mismatch"
            );
            return;
        }
        if stream.set_nonblocking(true).is_err() {
            return;
        }
        let ms = start_epoch.elapsed().as_millis().max(1) as u64;
        logind_heartbeat_ms.store(ms, Ordering::Release);
        tracing::info!(
            uid = cred.uid,
            pid = cred.pid,
            seat = %sess.seat,
            "authenticated rasklad agent"
        );
        self.session = Some(sess);
        self.router.panic_bypass = false;
        self.preferred_uid_atomic.store(cred.uid, Ordering::Release);
        self.client = Some(ClientConn {
            stream,
            reader: FrameReader::new(),
            uid: cred.uid,
        });
        if self.should_capture_devices() {
            self.rescan_devices();
        }
        let status = self.build_status();
        self.send_event(&HelperEvent::Status(status));
    }

    fn disconnect_client(&mut self) {
        // Clear client FIRST so flushing queued safe non-Enter keys never writes to a dead socket!
        self.client = None;
        self.preferred_uid_atomic.store(u32::MAX, Ordering::Release);
        let mut io = LiveRouterIo {
            uinput: &mut self.uinput,
            pointers: &mut self.pointers,
            client: &mut self.client,
            session_wake_fd: self.session_wake_fd,
            capturing: true,
            client_broken: false,
        };
        self.router.on_client_disconnect(&mut io);
        self.release_all_devices();
        tracing::info!("agent disconnected; released all grabbed input devices");
    }

    fn send_event(&mut self, event: &HelperEvent) {
        let Some(client) = self.client.as_mut() else {
            return;
        };
        let _ = client.stream.set_nonblocking(false);
        let _ = client
            .stream
            .set_write_timeout(Some(Duration::from_millis(50)));
        let res = write_frame(&mut client.stream, event);
        let _ = client.stream.set_nonblocking(true);
        if res.is_err() {
            self.disconnect_client();
        }
    }

    fn drain_client_commands(&mut self) {
        let mut cmds = Vec::new();
        let closed = {
            let Some(client) = self.client.as_mut() else {
                return;
            };
            match client
                .reader
                .read_available::<_, AgentCommand>(&mut client.stream, &mut cmds)
            {
                Ok(ReadFramesStatus::Open) => false,
                Ok(ReadFramesStatus::Closed) => true,
                Err(e) => {
                    tracing::warn!("helper IPC framing error: {e}");
                    true
                }
            }
        };
        // If peer hit EOF or framing error in this same read, NEVER execute commands (such as
        // `ReleasePass`) that could release a held `KEY_ENTER` from a dead/crashed agent!
        if closed {
            if self.client.is_some() {
                self.client = None;
                self.preferred_uid_atomic.store(u32::MAX, Ordering::Release);
                let mut io = LiveRouterIo {
                    uinput: &mut self.uinput,
                    pointers: &mut self.pointers,
                    client: &mut self.client,
                    session_wake_fd: self.session_wake_fd,
                    capturing: true,
                    client_broken: false,
                };
                self.router.handle_client_batch(cmds, true, &mut io);
                self.release_all_devices();
                tracing::info!("agent disconnected; released all grabbed input devices");
            }
            return;
        }
        for cmd in cmds {
            if self.client.is_none() {
                break;
            }
            self.handle_agent_command(cmd);
        }
    }

    fn handle_agent_command(&mut self, cmd: AgentCommand) {
        match cmd {
            AgentCommand::RequestStatus => {
                let status = self.build_status();
                self.send_event(&HelperEvent::Status(status));
            }
            AgentCommand::Ping => {
                self.send_event(&HelperEvent::Pong);
            }
            other => {
                let cap = self.should_capture_devices();
                self.with_router_io(cap, |router, io| {
                    router.handle_agent_command(other, io);
                });
            }
        }
    }

    fn check_hold_timeout(&mut self) {
        let cap = self.should_capture_devices();
        self.with_router_io(cap, |router, io| {
            router.check_hold_timeout(io);
        });
    }

    /// Read raw `libc::input_event` records from physical keyboard fd so `SYN_DROPPED (3)`
    /// is observed directly (not swallowed by `evdev::Device::fetch_events`).
    fn process_keyboard(&mut self, kb_idx: usize) -> bool {
        let Some((kb_id, fd)) = self
            .keyboards
            .get(kb_idx)
            .map(|kb| (kb.id, kb.device.as_raw_fd()))
        else {
            return false;
        };

        let ev_size = std::mem::size_of::<libc::input_event>();
        let mut raw_buf = [0u8; 24 * 64];
        let mut events: Vec<libc::input_event> = Vec::new();
        let mut disconnected = false;

        loop {
            let n = unsafe {
                libc::read(
                    fd,
                    raw_buf.as_mut_ptr().cast::<libc::c_void>(),
                    raw_buf.len(),
                )
            };
            if n > 0 {
                let slice = &raw_buf[..n as usize];
                for chunk in slice.chunks_exact(ev_size) {
                    let ev: libc::input_event =
                        unsafe { std::ptr::read_unaligned(chunk.as_ptr().cast()) };
                    events.push(ev);
                }
            } else if n == 0 {
                disconnected = true;
                break;
            } else {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::WouldBlock {
                    break;
                }
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                disconnected = true;
                break;
            }
        }

        for ev in events {
            let dropping = self
                .keyboards
                .get(kb_idx)
                .map(|k| k.dropping)
                .unwrap_or(false);
            if ev.type_ == EV_SYN {
                if ev.code == SYN_DROPPED {
                    if let Some(kb) = self.keyboards.get_mut(kb_idx) {
                        kb.dropping = true;
                    }
                    continue;
                }
                if ev.code == SYN_REPORT && dropping {
                    if let Some(kb) = self.keyboards.get_mut(kb_idx) {
                        kb.dropping = false;
                    }
                    self.reconcile_after_syn_dropped(kb_idx);
                    continue;
                }
            }
            if dropping {
                continue;
            }
            if ev.type_ == EV_KEY {
                let cap = self.should_capture_devices();
                let panic = self.with_router_io(cap, |router, io| {
                    router.handle_physical_key(kb_id, ev.code, ev.value, io)
                });
                if panic {
                    self.release_all_devices();
                    return false;
                }
            }
        }

        disconnected
    }

    fn reconcile_after_syn_dropped(&mut self, kb_idx: usize) {
        let Some((kb_id, kernel_pressed)) = self.keyboards.get(kb_idx).map(|kb| {
            let pressed: HashSet<u16> = kb
                .device
                .get_key_state()
                .ok()
                .map(|keys| keys.iter().map(|k| k.code()).collect())
                .unwrap_or_default();
            (kb.id, pressed)
        }) else {
            return;
        };
        let cap = self.should_capture_devices();
        self.with_router_io(cap, |router, io| {
            router.reconcile_after_syn_dropped(kb_id, kernel_pressed, io);
        });
    }

    fn remove_keyboards(&mut self, ids: &[u64]) {
        self.keyboards.retain(|kb| !ids.contains(&kb.id));
        let cap = self.should_capture_devices();
        self.with_router_io(cap, |router, io| {
            router.unregister_keyboards(ids, io);
        });
    }

    fn process_pointer(&mut self, ptr_idx: usize) -> bool {
        let mut clicked = false;
        let mut disconnected = false;
        if let Some(ptr) = self.pointers.get_mut(ptr_idx) {
            match ptr.device.fetch_events() {
                Ok(events) => {
                    for ev in events {
                        if ev.event_type() == EventType::KEY
                            && ev.value() == 1
                            && matches!(ev.code(), 272..=276 | 330)
                        {
                            clicked = true;
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => disconnected = true,
            }
        }
        if clicked {
            let cap = self.should_capture_devices();
            self.with_router_io(cap, |router, io| {
                router.on_pointer_click(io);
            });
        }
        disconnected
    }

    fn forward_uinput_leds(&mut self) {
        let leds = self.uinput.read_led_events();
        if leds.is_empty() {
            return;
        }
        let mut evs = Vec::with_capacity(leds.len());
        for (code, val) in leds {
            if code == LedType::LED_CAPSL.0 {
                self.router.capslock_led = val != 0;
            }
            evs.push(InputEvent::new(EventType::LED, code, val));
        }
        for kb in &mut self.keyboards {
            let _ = kb.device.send_events(&evs);
        }
    }

    fn release_all_devices(&mut self) {
        let mut io = LiveRouterIo {
            uinput: &mut self.uinput,
            pointers: &mut self.pointers,
            client: &mut self.client,
            session_wake_fd: self.session_wake_fd,
            capturing: false,
            client_broken: false,
        };
        self.router.release_all_virtual_keys(&mut io);
        for kb in &mut self.keyboards {
            let _ = kb.device.ungrab();
        }
        self.keyboards.clear();
        self.router.clear_keyboards();
        self.pointers.clear();
        self.busy_keyboards.clear();
        self.deferred_grab_paths.clear();
    }

    fn rescan_devices(&mut self) {
        let Some(target_seat) = self.active_seat().map(str::to_string) else {
            return;
        };

        // Multi-seat isolation: verify our virtual uinput keyboard belongs to the SAME seat as
        // the active session BEFORE grabbing any physical keyboard on that seat!
        let proxy_seat = seat_for_virtual_device(&self.proxy_sysname);
        if proxy_seat != target_seat {
            tracing::warn!(
                target_seat = %target_seat,
                proxy_seat = %proxy_seat,
                proxy_sysname = %self.proxy_sysname,
                "virtual uinput keyboard seat does not match active session seat; refusing to grab"
            );
            if !self.keyboards.is_empty() || !self.pointers.is_empty() {
                self.release_all_devices();
            }
            return;
        }

        // Re-verify ALL already-grabbed keyboards & pointers on every rescan: if udev later
        // tagged a hotplugged keyboard with a different `ID_SEAT` (e.g. `seat1`), release it NOW!
        let grabbed_snapshot: Vec<(u64, PathBuf)> = self
            .keyboards
            .iter()
            .map(|k| (k.id, k.path.clone()))
            .collect();
        let mismatched_kb_ids = select_mismatched_grabbed_ids(
            &grabbed_snapshot,
            &target_seat,
            &proxy_seat,
            probe_device_seat,
        );
        if !mismatched_kb_ids.is_empty() {
            for kb in &mut self.keyboards {
                if mismatched_kb_ids.contains(&kb.id) {
                    tracing::warn!(
                        path = %kb.path.display(),
                        name = %kb.name,
                        target_seat = %target_seat,
                        proxy_seat = %proxy_seat,
                        "releasing grabbed keyboard whose udev seat no longer matches"
                    );
                    let _ = kb.device.ungrab();
                }
            }
            self.remove_keyboards(&mismatched_kb_ids);
        }
        self.pointers.retain(|ptr| {
            let seat = probe_device_seat(&ptr.path);
            seats_compatible_for_grab_state(&target_seat, &seat, &proxy_seat)
        });

        let existing_kb: HashSet<PathBuf> = self.keyboards.iter().map(|k| k.path.clone()).collect();
        let existing_ptr: HashSet<PathBuf> = self.pointers.iter().map(|p| p.path.clone()).collect();
        let mut seen_paths = HashSet::new();
        self.busy_keyboards.clear();
        self.deferred_grab_paths.clear();

        let Ok(entries) = fs::read_dir("/dev/input") else {
            return;
        };
        let mut paths: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("event"))
            })
            .collect();
        paths.sort();

        for path in paths {
            seen_paths.insert(path.clone());
            if existing_kb.contains(&path) || existing_ptr.contains(&path) {
                continue;
            }
            if self.is_own_virtual_device(&path) {
                continue;
            }
            let Ok(mut dev) = Device::open(&path) else {
                continue;
            };
            let name = dev.name().unwrap_or("unknown").to_string();
            if name == PROXY_DEVICE_NAME || name.contains("rasklad") {
                continue;
            }
            let Some(keys) = dev.supported_keys() else {
                continue;
            };
            let is_keyboard = keys.contains(Key::KEY_A)
                && keys.contains(Key::KEY_Z)
                && keys.contains(Key::KEY_SPACE)
                && keys.contains(Key::KEY_ENTER);
            let is_pointer = !is_keyboard && keys.contains(Key::BTN_LEFT);
            if !is_keyboard && !is_pointer {
                continue;
            }

            // Enforce strict multi-seat isolation AFTER identifying keyboard/pointer:
            // if udev hasn't created `/run/udev/data/c<maj>:<min>` yet on fresh hotplug, defer
            // instead of assuming `seat0` (prevents grabbing a `seat1` keyboard during hotplug!).
            match probe_device_seat(&path) {
                DeviceSeat::PendingUdev => {
                    self.deferred_grab_paths.insert(path);
                    continue;
                }
                DeviceSeat::Resolved(ref phys_seat) => {
                    if !seats_compatible_for_grab(&target_seat, phys_seat, &proxy_seat) {
                        continue;
                    }
                }
            }

            if is_keyboard {
                if set_nonblocking(dev.as_raw_fd()).is_err() {
                    continue;
                }
                // NEVER grab while a physical key is pressed: defer grab until all keys are released!
                if dev
                    .get_key_state()
                    .ok()
                    .is_some_and(|st| st.iter().next().is_some())
                {
                    self.deferred_grab_paths.insert(path);
                    continue;
                }
                if let Ok(leds) = dev.get_led_state() {
                    if leds.contains(LedType::LED_CAPSL) {
                        self.router.capslock_led = true;
                    }
                }
                match dev.grab() {
                    Ok(()) => {
                        // Drain any stale pre-grab events already queued in the fd so the app never gets duplicates!
                        drain_raw_fd(dev.as_raw_fd());
                        let id = self.next_kb_id;
                        self.next_kb_id += 1;
                        self.router.register_keyboard(id);
                        tracing::info!(
                            path = %path.display(),
                            name = %name,
                            seat = %target_seat,
                            proxy_seat = %proxy_seat,
                            "grabbed physical keyboard"
                        );
                        self.keyboards.push(GrabbedKeyboard {
                            id,
                            path,
                            name,
                            device: dev,
                            dropping: false,
                        });
                    }
                    Err(e) if e.raw_os_error() == Some(libc::EBUSY) => {
                        tracing::warn!(
                            path = %path.display(),
                            name = %name,
                            "keyboard busy (EBUSY — possibly grabbed by keyd/kanata)"
                        );
                        self.busy_keyboards.push(name);
                    }
                    Err(e) => {
                        tracing::warn!(path = %path.display(), name = %name, err = %e, "grab failed");
                    }
                }
            } else if is_pointer && set_nonblocking(dev.as_raw_fd()).is_ok() {
                drain_raw_fd(dev.as_raw_fd());
                self.pointers.push(PassivePointer { path, device: dev });
            }
        }

        // Remove keyboards whose device nodes vanished and release any keys held only by them.
        let vanished_ids: Vec<u64> = self
            .keyboards
            .iter()
            .filter(|k| !seen_paths.contains(&k.path))
            .map(|k| k.id)
            .collect();
        if !vanished_ids.is_empty() {
            self.remove_keyboards(&vanished_ids);
        }
        self.pointers.retain(|p| seen_paths.contains(&p.path));
    }

    fn is_own_virtual_device(&self, event_path: &Path) -> bool {
        if self.proxy_sysname.is_empty() {
            return false;
        }
        let Some(fname) = event_path.file_name().and_then(|n| n.to_str()) else {
            return false;
        };
        let sys_link = format!("/sys/class/input/{fname}/device");
        if let Ok(target) = fs::canonicalize(&sys_link) {
            if target.file_name().and_then(|n| n.to_str()) == Some(self.proxy_sysname.as_str()) {
                return true;
            }
        }
        false
    }

    fn build_status(&self) -> HelperStatus {
        HelperStatus {
            proxy_sysname: self.proxy_sysname.clone(),
            proxy_name: PROXY_DEVICE_NAME.to_string(),
            seat: self.active_seat().unwrap_or_default().to_string(),
            grabbed_keyboards: self.keyboards.iter().map(|k| k.name.clone()).collect(),
            busy_keyboards: self.busy_keyboards.clone(),
            session_active: self.session.as_ref().is_some_and(|s| s.active),
            session_locked: self.session.as_ref().is_none_or(|s| s.locked),
        }
    }
}

fn drain_raw_fd(fd: i32) {
    let mut buf = [0u8; 512];
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
        if n <= 0 {
            break;
        }
    }
}

fn set_nonblocking(fd: i32) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    let ret = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    if ret < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn poll_in(fd: i32) -> libc::pollfd {
    libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    }
}

fn install_signal_handlers() {
    unsafe {
        libc::signal(
            libc::SIGINT,
            handle_stop_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGTERM,
            handle_stop_signal as *const () as libc::sighandler_t,
        );
    }
}

/// Probe `/dev/uinput` and `/run/rasklad/helper.sock` availability for `rasklad doctor`.
pub fn helper_diagnostics() -> HashMap<String, String> {
    let mut map = HashMap::new();
    map.insert(
        "uinput_exists".into(),
        Path::new("/dev/uinput").exists().to_string(),
    );
    map.insert(
        "helper_socket_exists".into(),
        Path::new(DEFAULT_HELPER_SOCKET).exists().to_string(),
    );
    map
}
