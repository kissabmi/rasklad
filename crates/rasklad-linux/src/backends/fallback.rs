//! Honest fallback backend for compositors without a layout get/set API (River, LabWC, unknown Wayland).

use crate::backends::{BackendCaps, BackendEvent, DesktopBackend, WindowInfo};
use rasklad_core::Layout;

pub struct FallbackBackend {
    reason: String,
}

impl FallbackBackend {
    pub fn new(session_type: String, desktop: String) -> Self {
        let reason = format!(
            "unsupported or restricted compositor (session={session_type:?}, desktop={desktop:?}): automatic layout sync disabled; manual selection conversion remains available"
        );
        Self { reason }
    }
}

impl DesktopBackend for FallbackBackend {
    fn name(&self) -> &'static str {
        "fallback"
    }

    fn capabilities(&self) -> BackendCaps {
        BackendCaps {
            can_read_layout: false,
            can_set_layout: false,
            can_watch_focus: false,
            verified_live: false,
            degraded_reason: Some(self.reason.clone()),
        }
    }

    fn current_layout(&mut self) -> Option<Layout> {
        None
    }

    fn set_layout(&mut self, _target: Layout, _proxy_device: Option<&str>) -> Result<bool, String> {
        Err(self.reason.clone())
    }

    fn active_window(&mut self) -> Option<WindowInfo> {
        None
    }

    fn poll_events(&mut self) -> Vec<BackendEvent> {
        Vec::new()
    }
}
