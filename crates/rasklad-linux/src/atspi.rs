//! Non-blocking AT-SPI2 focus monitor classifying the focused widget into `FieldState`
//! (`EditableNormal`, `Password`, `Unknown`) using exact constants verified from `atspi-constants.h`.

use rasklad_core::FieldState;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::thread;
use zbus::blocking::{Connection, MessageIterator, Proxy};
use zbus::zvariant::OwnedValue;
use zbus::MatchRule;

// Exact `AtspiRole` numeric values verified from `/usr/include/at-spi-2.0/atspi/atspi-constants.h`:
const ATSPI_ROLE_PASSWORD_TEXT: u32 = 40;
const ATSPI_ROLE_TERMINAL: u32 = 60;
const ATSPI_ROLE_TEXT: u32 = 61;
const ATSPI_ROLE_PARAGRAPH: u32 = 73;
const ATSPI_ROLE_ENTRY: u32 = 79;
const ATSPI_ROLE_DOCUMENT_TEXT: u32 = 94;
const ATSPI_ROLE_DOCUMENT_WEB: u32 = 95;

const ATSPI_DBUS_NAME_REGISTRY: &str = "org.a11y.atspi.Registry";
const ATSPI_DBUS_PATH_REGISTRY: &str = "/org/a11y/atspi/registry";
const ATSPI_DBUS_IFACE_REGISTRY: &str = "org.a11y.atspi.Registry";

fn encode_state(s: FieldState) -> u8 {
    match s {
        FieldState::Unknown => 0,
        FieldState::EditableNormal => 1,
        FieldState::Password => 2,
    }
}

fn decode_state(v: u8) -> FieldState {
    match v {
        1 => FieldState::EditableNormal,
        2 => FieldState::Password,
        _ => FieldState::Unknown,
    }
}

pub struct AtspiMonitor {
    state: Arc<AtomicU8>,
    available: bool,
}

impl AtspiMonitor {
    pub fn start() -> Self {
        let state = Arc::new(AtomicU8::new(encode_state(FieldState::Unknown)));
        let bus_addr = resolve_a11y_bus_address();
        let Some(addr) = bus_addr else {
            return Self {
                state,
                available: false,
            };
        };

        let shared = Arc::clone(&state);
        let _ = thread::Builder::new()
            .name("rasklad-atspi".into())
            .spawn(move || {
                if let Err(e) = run_atspi_loop(&addr, &shared) {
                    tracing::debug!("AT-SPI2 monitor ended: {e}");
                }
                // Fail safe: if AT-SPI2 monitor drops, immediately revert field state to Unknown!
                shared.store(encode_state(FieldState::Unknown), Ordering::Release);
            });

        Self {
            state,
            available: true,
        }
    }

    pub fn is_available(&self) -> bool {
        self.available
    }

    pub fn current_field_state(&self) -> FieldState {
        decode_state(self.state.load(Ordering::Acquire))
    }

    pub fn mark_unknown(&self) {
        // Downgrade EditableNormal -> Unknown on pointer clicks (preserving strict_password_guard),
        // but NEVER downgrade an active Password state on click (e.g. caret click inside the same
        // password field where AT-SPI2 emits no new focus signal).
        let _ = self.state.compare_exchange(
            encode_state(FieldState::EditableNormal),
            encode_state(FieldState::Unknown),
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
}

fn resolve_a11y_bus_address() -> Option<String> {
    let conn = Connection::session().ok()?;
    let proxy = Proxy::new(&conn, "org.a11y.Bus", "/org/a11y/bus", "org.a11y.Bus").ok()?;
    let addr: String = proxy.call("GetAddress", &()).ok()?;
    (!addr.is_empty()).then_some(addr)
}

fn run_atspi_loop(addr: &str, shared: &Arc<AtomicU8>) -> Result<(), String> {
    let conn = zbus::blocking::connection::Builder::address(addr)
        .map_err(|e| e.to_string())?
        .build()
        .map_err(|e| e.to_string())?;

    if let Ok(reg) = Proxy::new(
        &conn,
        ATSPI_DBUS_NAME_REGISTRY,
        ATSPI_DBUS_PATH_REGISTRY,
        ATSPI_DBUS_IFACE_REGISTRY,
    ) {
        let _: Result<(), _> = reg.call("RegisterEvent", &("object:state-changed:focused",));
    }

    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.a11y.atspi.Event.Object")
        .map_err(|e| e.to_string())?
        .member("StateChanged")
        .map_err(|e| e.to_string())?
        .build();

    let iter = MessageIterator::for_match_rule(rule, &conn, None).map_err(|e| e.to_string())?;
    let mut tracker = AtspiFocusTracker::default();
    for msg in iter.flatten() {
        let header = msg.header();
        let Some(sender) = header.sender() else {
            continue;
        };
        let Some(path) = header.path() else {
            continue;
        };
        type StateChangedBody = (String, i32, i32, OwnedValue, HashMap<String, OwnedValue>);
        // Full AT-SPI2 StateChanged signal signature: (s detail, i detail1, i detail2, v any_data, a{sv} properties)
        let parsed: Result<StateChangedBody, _> = msg.body().deserialize();
        let Ok((detail, detail1, _detail2, _any_data, _props)) = parsed else {
            continue;
        };
        if detail != "focused" {
            continue;
        }
        let sender_str = sender.as_str();
        let path_str = path.as_str();
        if detail1 == 1 {
            let next = query_accessible_role(&conn, sender_str, path_str)
                .map(role_to_field_state)
                .unwrap_or(FieldState::Unknown);
            tracker.on_focus_in(sender_str, path_str, next, shared);
        } else if detail1 == 0 {
            tracker.on_focus_out(sender_str, path_str, shared);
        }
    }
    Ok(())
}

#[derive(Default)]
struct AtspiFocusTracker {
    last_focused: Option<(String, String)>,
}

impl AtspiFocusTracker {
    fn on_focus_in(&mut self, sender: &str, path: &str, state: FieldState, shared: &AtomicU8) {
        self.last_focused = Some((sender.to_string(), path.to_string()));
        shared.store(encode_state(state), Ordering::Release);
    }

    fn on_focus_out(&mut self, sender: &str, path: &str, shared: &AtomicU8) {
        if self
            .last_focused
            .as_ref()
            .is_some_and(|(s, p)| s == sender && p == path)
        {
            self.last_focused = None;
            shared.store(encode_state(FieldState::Unknown), Ordering::Release);
        }
    }
}

fn query_accessible_role(conn: &Connection, dest: &str, path: &str) -> Option<u32> {
    let acc = Proxy::new(conn, dest, path, "org.a11y.atspi.Accessible").ok()?;
    let role: u32 = acc.call("GetRole", &()).ok()?;
    Some(role)
}

fn role_to_field_state(role: u32) -> FieldState {
    match role {
        ATSPI_ROLE_PASSWORD_TEXT => FieldState::Password,
        ATSPI_ROLE_ENTRY
        | ATSPI_ROLE_TEXT
        | ATSPI_ROLE_DOCUMENT_TEXT
        | ATSPI_ROLE_DOCUMENT_WEB
        | ATSPI_ROLE_PARAGRAPH => FieldState::EditableNormal,
        ATSPI_ROLE_TERMINAL => FieldState::Unknown,
        _ => FieldState::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointer_click_downgrades_editable_normal_but_preserves_password() {
        let state = Arc::new(AtomicU8::new(encode_state(FieldState::EditableNormal)));
        let monitor = AtspiMonitor {
            state: Arc::clone(&state),
            available: true,
        };
        monitor.mark_unknown();
        assert_eq!(monitor.current_field_state(), FieldState::Unknown);

        state.store(encode_state(FieldState::Password), Ordering::Release);
        monitor.mark_unknown();
        assert_eq!(
            monitor.current_field_state(),
            FieldState::Password,
            "pointer click inside a password field must not clear Password protection"
        );
    }

    #[test]
    fn focus_out_clears_matching_password_node_and_ignores_stale_blur() {
        let shared = AtomicU8::new(encode_state(FieldState::Unknown));
        let mut tracker = AtspiFocusTracker::default();

        tracker.on_focus_in(":1.10", "/obj/pwd", FieldState::Password, &shared);
        assert_eq!(
            decode_state(shared.load(Ordering::Acquire)),
            FieldState::Password
        );

        // Moving focus to a normal text box clears Password -> EditableNormal.
        tracker.on_focus_in(":1.10", "/obj/text", FieldState::EditableNormal, &shared);
        assert_eq!(
            decode_state(shared.load(Ordering::Acquire)),
            FieldState::EditableNormal
        );

        // Late/out-of-order focus-out from the old password node MUST NOT clobber EditableNormal.
        tracker.on_focus_out(":1.10", "/obj/pwd", &shared);
        assert_eq!(
            decode_state(shared.load(Ordering::Acquire)),
            FieldState::EditableNormal
        );

        // Focus back into password, then blur from the same password node -> Unknown.
        tracker.on_focus_in(":1.10", "/obj/pwd", FieldState::Password, &shared);
        tracker.on_focus_out(":1.10", "/obj/pwd", &shared);
        assert_eq!(
            decode_state(shared.load(Ordering::Acquire)),
            FieldState::Unknown
        );
    }
}
