//! COSMIC Wayland backend detecting `zcosmic_keyboard_layout_manager_v1` in the Wayland registry.

use crate::backends::{BackendCaps, BackendEvent, DesktopBackend, WindowInfo};
use rasklad_core::Layout;
use wayland_client::{protocol::wl_registry, Connection, Dispatch, QueueHandle};

struct RegistryProbe {
    has_cosmic_layout: bool,
}

impl Dispatch<wl_registry::WlRegistry, ()> for RegistryProbe {
    fn event(
        state: &mut Self,
        _proxy: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { interface, .. } = event {
            if interface == "zcosmic_keyboard_layout_manager_v1" {
                state.has_cosmic_layout = true;
            }
        }
    }
}

pub struct CosmicBackend {
    has_protocol: bool,
}

impl CosmicBackend {
    pub fn connect() -> Result<Self, String> {
        let conn = Connection::connect_to_env()
            .map_err(|e| format!("Wayland display connection failed: {e}"))?;
        let display = conn.display();
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        let _registry = display.get_registry(&qh, ());
        let mut probe = RegistryProbe {
            has_cosmic_layout: false,
        };
        queue
            .roundtrip(&mut probe)
            .map_err(|e| format!("Wayland registry roundtrip failed: {e}"))?;
        Ok(Self {
            has_protocol: probe.has_cosmic_layout,
        })
    }
}

impl DesktopBackend for CosmicBackend {
    fn name(&self) -> &'static str {
        "cosmic-wayland"
    }

    fn capabilities(&self) -> BackendCaps {
        let reason = if self.has_protocol {
            Some(
                "COSMIC `zcosmic_keyboard_layout_manager_v1` detected; full protocol binding awaits live COSMIC session verification"
                    .into(),
            )
        } else {
            Some(
                "COSMIC compositor did not expose `zcosmic_keyboard_layout_manager_v1` to this client (possibly sandboxed)"
                    .into(),
            )
        };
        BackendCaps {
            can_read_layout: false,
            can_set_layout: false,
            can_watch_focus: false,
            verified_live: false,
            degraded_reason: reason,
        }
    }

    fn current_layout(&mut self) -> Option<Layout> {
        None
    }

    fn set_layout(&mut self, _target: Layout, _proxy_device: Option<&str>) -> Result<bool, String> {
        Err("COSMIC layout protocol client binding is pending live verification".into())
    }

    fn active_window(&mut self) -> Option<WindowInfo> {
        None
    }

    fn poll_events(&mut self) -> Vec<BackendEvent> {
        Vec::new()
    }
}
