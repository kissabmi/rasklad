//! macOS focus, Secure Event Input, and Accessibility (AXUIElement) password-field guard.
//! - `IsSecureEventInputEnabled()` unconditionally forces `FieldState::Password`.
//! - `AXUIElementSetMessagingTimeout` (50 ms) guarantees an unresponsive app can never freeze the worker.
//! - Tracks exact `(pid, window_hash, element_hash)` so switching between a username and password
//!   field inside the SAME window immediately invalidates pending holds / Undo / clipboard ops!

use crate::ffi::{
    cf_string, cf_string_to_rust, AXIsProcessTrusted, AXUIElementCopyAttributeValue,
    AXUIElementCreateSystemWide, AXUIElementGetPid, AXUIElementRef, AXUIElementSetMessagingTimeout,
    CFHash, CFStringRef, CFTypeRef, CfOwned, IsSecureEventInputEnabled,
    K_AX_ERROR_ATTRIBUTE_UNSUPPORTED, K_AX_ERROR_NO_VALUE, K_AX_ERROR_SUCCESS,
};
use rasklad_core::FieldState;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacFocusSnapshot {
    pub pid: i32,
    pub bundle_id: Option<String>,
    pub window_hash: u64,
    pub element_hash: u64,
    pub secure_input: bool,
    pub ax_trusted: bool,
    pub field_state: FieldState,
}

impl Default for MacFocusSnapshot {
    fn default() -> Self {
        Self {
            pid: 0,
            bundle_id: None,
            window_hash: 0,
            element_hash: 0,
            secure_input: false,
            ax_trusted: false,
            field_state: FieldState::Unknown,
        }
    }
}

impl MacFocusSnapshot {
    /// Strict target equality across app, window, AND focused UI element inside the same window.
    pub fn same_target(&self, other: &Self) -> bool {
        self.pid != 0
            && self.pid == other.pid
            && self.window_hash == other.window_hash
            && self.element_hash == other.element_hash
            && self.bundle_id == other.bundle_id
    }
}

#[inline]
pub fn is_secure_input_enabled() -> bool {
    unsafe { IsSecureEventInputEnabled() != 0 }
}

#[inline]
pub fn is_ax_trusted() -> bool {
    unsafe { AXIsProcessTrusted() != 0 }
}

/// Probe live Secure Input + focused AXUIElement for the frontmost application.
/// Fail-closed: any AX timeout, trust loss, PID mismatch, or unrecognized role returns
/// `FieldState::Unknown` (which is blocked when `strict_password_guard = true`),
/// while `IsSecureEventInputEnabled()` or `AXSecureTextField` returns `FieldState::Password`.
pub fn probe_focus_ax(frontmost_pid: i32, bundle_id: Option<String>) -> MacFocusSnapshot {
    let secure_input = is_secure_input_enabled();
    let ax_trusted = is_ax_trusted();

    if secure_input {
        return MacFocusSnapshot {
            pid: frontmost_pid,
            bundle_id,
            window_hash: 0,
            element_hash: 0,
            secure_input: true,
            ax_trusted,
            field_state: FieldState::Password,
        };
    }

    if !ax_trusted || frontmost_pid <= 0 {
        return MacFocusSnapshot {
            pid: frontmost_pid,
            bundle_id,
            window_hash: 0,
            element_hash: 0,
            secure_input: false,
            ax_trusted,
            field_state: FieldState::Unknown,
        };
    }

    unsafe {
        let Some(sys) = CfOwned::from_owned(AXUIElementCreateSystemWide() as CFTypeRef) else {
            return MacFocusSnapshot {
                pid: frontmost_pid,
                bundle_id,
                ax_trusted,
                ..Default::default()
            };
        };
        let _ = AXUIElementSetMessagingTimeout(sys.as_mut_ptr() as AXUIElementRef, 0.05);

        let Some(k_focused) = cf_string("AXFocusedUIElement") else {
            return MacFocusSnapshot {
                pid: frontmost_pid,
                bundle_id,
                ax_trusted,
                ..Default::default()
            };
        };

        let mut focused_raw: CFTypeRef = std::ptr::null();
        let err = AXUIElementCopyAttributeValue(
            sys.as_mut_ptr() as AXUIElementRef,
            k_focused.as_ptr() as CFStringRef,
            &mut focused_raw,
        );
        if err != K_AX_ERROR_SUCCESS || focused_raw.is_null() {
            return MacFocusSnapshot {
                pid: frontmost_pid,
                bundle_id,
                ax_trusted,
                ..Default::default()
            };
        }
        let Some(elem) = CfOwned::from_owned(focused_raw) else {
            return MacFocusSnapshot {
                pid: frontmost_pid,
                bundle_id,
                ax_trusted,
                ..Default::default()
            };
        };
        let elem_ref = elem.as_mut_ptr() as AXUIElementRef;
        let _ = AXUIElementSetMessagingTimeout(elem_ref, 0.05);

        let mut elem_pid: i32 = 0;
        if AXUIElementGetPid(elem_ref, &mut elem_pid) != K_AX_ERROR_SUCCESS
            || elem_pid != frontmost_pid
        {
            return MacFocusSnapshot {
                pid: frontmost_pid,
                bundle_id,
                ax_trusted,
                ..Default::default()
            };
        }

        let element_hash = CFHash(elem.as_ptr()) as u64;
        let window_hash = copy_ax_window_hash(elem_ref);

        let role = copy_ax_string_attr(elem_ref, "AXRole");
        let subrole = copy_ax_string_attr(elem_ref, "AXSubrole");

        // Standard macOS password inputs use role=AXTextField and subrole=AXSecureTextField.
        if matches!(subrole, AxAttr::Value(ref s) if s == "AXSecureTextField")
            || matches!(role, AxAttr::Value(ref r) if r == "AXSecureTextField")
        {
            return MacFocusSnapshot {
                pid: frontmost_pid,
                bundle_id,
                window_hash,
                element_hash,
                secure_input: false,
                ax_trusted,
                field_state: FieldState::Password,
            };
        }

        // Fail-closed: if reading subrole failed with a real AX error (not NoValue/Unsupported),
        // treat field as Unknown rather than assuming it is non-password!
        if matches!(subrole, AxAttr::Error) {
            return MacFocusSnapshot {
                pid: frontmost_pid,
                bundle_id,
                window_hash,
                element_hash,
                secure_input: false,
                ax_trusted,
                field_state: FieldState::Unknown,
            };
        }

        let field_state = match role {
            AxAttr::Value(ref r)
                if matches!(
                    r.as_str(),
                    "AXTextField" | "AXTextArea" | "AXComboBox" | "AXSearchField" | "AXWebArea"
                ) =>
            {
                FieldState::EditableNormal
            }
            _ => FieldState::Unknown,
        };

        MacFocusSnapshot {
            pid: frontmost_pid,
            bundle_id,
            window_hash,
            element_hash,
            secure_input: false,
            ax_trusted,
            field_state,
        }
    }
}

/// Read the currently selected text from the focused AXUIElement (if supported by target app),
/// used to cross-check clipboard selection conversion without leaking content to logs.
pub fn read_ax_selected_text(expected_pid: i32) -> Option<String> {
    if is_secure_input_enabled() || !is_ax_trusted() || expected_pid <= 0 {
        return None;
    }
    unsafe {
        let sys = CfOwned::from_owned(AXUIElementCreateSystemWide() as CFTypeRef)?;
        let _ = AXUIElementSetMessagingTimeout(sys.as_mut_ptr() as AXUIElementRef, 0.05);
        let k_focused = cf_string("AXFocusedUIElement")?;
        let mut raw: CFTypeRef = std::ptr::null();
        if AXUIElementCopyAttributeValue(
            sys.as_mut_ptr() as AXUIElementRef,
            k_focused.as_ptr() as CFStringRef,
            &mut raw,
        ) != K_AX_ERROR_SUCCESS
        {
            return None;
        }
        let elem = CfOwned::from_owned(raw)?;
        let elem_ref = elem.as_mut_ptr() as AXUIElementRef;
        let _ = AXUIElementSetMessagingTimeout(elem_ref, 0.05);
        let mut pid = 0;
        if AXUIElementGetPid(elem_ref, &mut pid) != K_AX_ERROR_SUCCESS || pid != expected_pid {
            return None;
        }
        match copy_ax_string_attr(elem_ref, "AXSelectedText") {
            AxAttr::Value(s) if !s.is_empty() => Some(s),
            _ => None,
        }
    }
}

enum AxAttr {
    Value(String),
    Missing,
    Error,
}

unsafe fn copy_ax_string_attr(elem: AXUIElementRef, name: &str) -> AxAttr {
    let Some(key) = cf_string(name) else {
        return AxAttr::Error;
    };
    let mut raw: CFTypeRef = std::ptr::null();
    let err = AXUIElementCopyAttributeValue(elem, key.as_ptr() as CFStringRef, &mut raw);
    match err {
        K_AX_ERROR_SUCCESS => {
            let Some(owned) = CfOwned::from_owned(raw) else {
                return AxAttr::Missing;
            };
            match cf_string_to_rust(owned.as_ptr() as CFStringRef) {
                Some(s) => AxAttr::Value(s),
                None => AxAttr::Error,
            }
        }
        K_AX_ERROR_NO_VALUE | K_AX_ERROR_ATTRIBUTE_UNSUPPORTED => AxAttr::Missing,
        _ => AxAttr::Error,
    }
}

unsafe fn copy_ax_window_hash(elem: AXUIElementRef) -> u64 {
    let Some(key) = cf_string("AXWindow") else {
        return 0;
    };
    let mut raw: CFTypeRef = std::ptr::null();
    if AXUIElementCopyAttributeValue(elem, key.as_ptr() as CFStringRef, &mut raw)
        != K_AX_ERROR_SUCCESS
    {
        return 0;
    }
    CfOwned::from_owned(raw)
        .map(|w| CFHash(w.as_ptr()) as u64)
        .unwrap_or(0)
}
