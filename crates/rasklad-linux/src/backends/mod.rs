pub mod cosmic;
pub mod fallback;
pub mod gnome;
pub mod hyprland;
pub mod kde;
pub mod niri;
pub mod sway;
pub mod x11;

use rasklad_core::Layout;
use std::os::unix::io::RawFd;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendCaps {
    pub can_read_layout: bool,
    pub can_set_layout: bool,
    pub can_watch_focus: bool,
    pub verified_live: bool,
    pub degraded_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInfo {
    pub app_id: Option<String>,
    pub window_id: Option<String>,
    pub is_password_hint: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendEvent {
    LayoutChanged(Layout),
    FocusChanged(WindowInfo),
}

/// Unified desktop/compositor adapter for reading/switching XKB groups and observing focus.
pub trait DesktopBackend: Send {
    fn name(&self) -> &'static str;
    fn capabilities(&self) -> BackendCaps;
    fn current_layout(&mut self) -> Option<Layout>;
    /// Request absolute layout group and wait (bounded <= 80ms) for confirmed switch.
    fn set_layout(&mut self, target: Layout, proxy_device: Option<&str>) -> Result<bool, String>;
    fn active_window(&mut self) -> Option<WindowInfo>;
    /// Non-blocking drain of compositor/X11 layout and focus events.
    fn poll_events(&mut self) -> Vec<BackendEvent>;
    /// Optional non-blocking event socket fd for zero-latency `poll()` wakeup in the agent loop.
    fn event_fd(&self) -> Option<RawFd> {
        None
    }
}

/// Identify EN/RU layout indices from XKB layout names or short codes (handles both `us,ru` and `ru,us`!).
pub fn map_layout_names(names: &[String]) -> (Option<usize>, Option<usize>) {
    let mut en = None;
    let mut ru = None;
    for (idx, raw) in names.iter().enumerate() {
        let lower = raw.trim().to_ascii_lowercase();
        if en.is_none()
            && (lower == "us"
                || lower == "en"
                || lower.starts_with("us(")
                || lower.starts_with("english")
                || lower.contains("english (us)"))
        {
            en = Some(idx);
        } else if ru.is_none()
            && (lower == "ru"
                || lower.starts_with("ru(")
                || lower.starts_with("russian")
                || lower.contains("russian"))
        {
            ru = Some(idx);
        }
    }
    (en, ru)
}

/// Auto-detect the best `DesktopBackend` for the active Linux session.
pub fn detect_backend() -> Box<dyn DesktopBackend> {
    let session_type = std::env::var("XDG_SESSION_TYPE")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let desktop = std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .to_ascii_lowercase();

    // 1. Hyprland Wayland
    if std::env::var("HYPRLAND_INSTANCE_SIGNATURE").is_ok() {
        if let Ok(b) = hyprland::HyprlandBackend::connect() {
            return Box::new(b);
        }
    }
    // 2. Sway Wayland
    if std::env::var("SWAYSOCK").is_ok() {
        if let Ok(b) = sway::SwayBackend::connect() {
            return Box::new(b);
        }
    }
    // 3. Niri Wayland
    if std::env::var("NIRI_SOCKET").is_ok() {
        if let Ok(b) = niri::NiriBackend::connect() {
            return Box::new(b);
        }
    }
    // 4. KDE Plasma Wayland
    if session_type == "wayland" && desktop.contains("kde") {
        if let Ok(b) = kde::KdeBackend::connect() {
            return Box::new(b);
        }
    }
    // 5. GNOME Shell Wayland (45-51 via optional bundled extension)
    if session_type == "wayland" && desktop.contains("gnome") {
        return Box::new(gnome::GnomeBackend::connect());
    }
    // 6. COSMIC Wayland (`zcosmic_keyboard_layout_manager_v1`)
    if session_type == "wayland" && desktop.contains("cosmic") {
        if let Ok(b) = cosmic::CosmicBackend::connect() {
            return Box::new(b);
        }
    }
    // 7. Pure X11 session (XFCE, Cinnamon, MATE, i3, LXQt, KDE/GNOME on X11)
    if session_type != "wayland" && std::env::var("DISPLAY").is_ok() {
        if let Ok(b) = x11::X11Backend::connect() {
            return Box::new(b);
        }
    }
    // 8. Honest fallback (River, LabWC, unknown Wayland)
    Box::new(fallback::FallbackBackend::new(session_type, desktop))
}
