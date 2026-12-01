//! macOS focus, Secure Event Input, and Accessibility (`AXUIElement`) password-field guard.
//! - `IsSecureEventInputEnabled()` unconditionally forces `FieldState::Password`.
//! - `AXUIElementSetMessagingTimeout` (50 ms) guarantees an unresponsive app can never freeze the worker.
//! - Retains actual `AXUIElementRef` and `AXWindow` CF handles and compares them via `CFEqual`
//!   (never relying on `CFHash` collisions or treating two failed zero probes as equal!).
//! - Treats `AXWebArea` containers conservatively as `FieldState::Unknown` (never `EditableNormal`).
//! - Provides AX-native `AXSelectedText` read/write so selection conversion works without touching
//!   `NSPasteboard` whenever the target control supports settable `AXSelectedText`.

use crate::ffi::{
    cf_string, cf_string_to_rust, AXIsProcessTrusted, AXUIElementCopyAttributeValue,
    AXUIElementCreateSystemWide, AXUIElementGetPid, AXUIElementIsAttributeSettable, AXUIElementRef,
    AXUIElementSetAttributeValue, AXUIElementSetMessagingTimeout, CFStringRef, CFTypeRef, CfOwned,
    IsSecureEventInputEnabled, K_AX_ERROR_ATTRIBUTE_UNSUPPORTED, K_AX_ERROR_NO_VALUE,
    K_AX_ERROR_SUCCESS,
};
use rasklad_core::FieldState;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct MacFocusSnapshot {
    pub pid: i32,
    pub bundle_id: Option<String>,
    pub element: Option<Arc<CfOwned>>,
    pub window: Option<Arc<CfOwned>>,
    pub secure_input: bool,
    pub ax_trusted: bool,
    pub field_state: FieldState,
}

impl Default for MacFocusSnapshot {
    fn default() -> Self {
        Self {
            pid: 0,
            bundle_id: None,
            element: None,
            window: None,
            secure_input: false,
            ax_trusted: false,
            field_state: FieldState::Unknown,
        }
    }
}

impl MacFocusSnapshot {
    /// Strict target equality across PID, bundle ID, retained `AXUIElementRef` (`CFEqual`),
    /// and retained `AXWindow` (`CFEqual`). Two snapshots with failed/missing AX elements are
    /// NEVER considered equal!
    pub fn same_target(&self, other: &Self) -> bool {
        if self.pid <= 0 || self.pid != other.pid || self.bundle_id != other.bundle_id {
            return false;
        }
        let (Some(ref e1), Some(ref e2)) = (&self.element, &other.element) else {
            return false;
        };
        if !e1.cf_equal(e2) {
            return false;
        }
        match (&self.window, &other.window) {
            (Some(w1), Some(w2)) => w1.cf_equal(w2),
            (None, None) => true,
            _ => false,
        }
    }

    /// Compare two snapshots for change detection when updating worker focus state.
    pub fn same_identity_for_poll(&self, other: &Self) -> bool {
        if self.pid != other.pid
            || self.bundle_id != other.bundle_id
            || self.secure_input != other.secure_input
            || self.ax_trusted != other.ax_trusted
        {
            return false;
        }
        let elem_eq = match (&self.element, &other.element) {
            (Some(e1), Some(e2)) => e1.cf_equal(e2),
            (None, None) => true,
            _ => false,
        };
        let win_eq = match (&self.window, &other.window) {
            (Some(w1), Some(w2)) => w1.cf_equal(w2),
            (None, None) => true,
            _ => false,
        };
        elem_eq && win_eq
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

/// Probe live Secure Input + focused `AXUIElement` for the frontmost application.
/// Fail-closed: any AX timeout, trust loss, PID mismatch, non-string type, or container role
/// (`AXWebArea`) returns `FieldState::Unknown`, while `IsSecureEventInputEnabled()` or
/// `AXSecureTextField` returns `FieldState::Password`.
pub fn probe_focus_ax(frontmost_pid: i32, bundle_id: Option<String>) -> MacFocusSnapshot {
    let secure_input = is_secure_input_enabled();
    let ax_trusted = is_ax_trusted();

    if secure_input {
        return MacFocusSnapshot {
            pid: frontmost_pid,
            bundle_id,
            element: None,
            window: None,
            secure_input: true,
            ax_trusted,
            field_state: FieldState::Password,
        };
    }

    if !ax_trusted || frontmost_pid <= 0 {
        return MacFocusSnapshot {
            pid: frontmost_pid,
            bundle_id,
            element: None,
            window: None,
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

        let window = copy_ax_window(elem_ref).map(Arc::new);
        let role = copy_ax_string_attr(elem_ref, "AXRole");
        let subrole = copy_ax_string_attr(elem_ref, "AXSubrole");
        let elem_arc = Some(Arc::new(elem));

        // Standard macOS password inputs use role=AXTextField and subrole=AXSecureTextField.
        if matches!(subrole, AxAttr::Value(ref s) if s == "AXSecureTextField")
            || matches!(role, AxAttr::Value(ref r) if r == "AXSecureTextField")
        {
            return MacFocusSnapshot {
                pid: frontmost_pid,
                bundle_id,
                element: elem_arc,
                window,
                secure_input: false,
                ax_trusted,
                field_state: FieldState::Password,
            };
        }

        // Fail-closed: if reading subrole failed with a real AX error (not NoValue/Unsupported),
        // treat field as Unknown rather than assuming it is non-password.
        if matches!(subrole, AxAttr::Error) {
            return MacFocusSnapshot {
                pid: frontmost_pid,
                bundle_id,
                element: elem_arc,
                window,
                secure_input: false,
                ax_trusted,
                field_state: FieldState::Unknown,
            };
        }

        // Only confirmed leaf text-editing controls map to `EditableNormal`; container roles
        // like `AXWebArea` stay `Unknown` so password inputs inside web pages are never misclassified.
        let field_state = match role {
            AxAttr::Value(ref r)
                if matches!(
                    r.as_str(),
                    "AXTextField" | "AXTextArea" | "AXComboBox" | "AXSearchField"
                ) =>
            {
                FieldState::EditableNormal
            }
            _ => FieldState::Unknown,
        };

        MacFocusSnapshot {
            pid: frontmost_pid,
            bundle_id,
            element: elem_arc,
            window,
            secure_input: false,
            ax_trusted,
            field_state,
        }
    }
}

/// Result of probing `AXSelectedText` on a retained focused control.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AxSelectionState {
    Selected(String),
    Empty,
    /// Attribute unsupported, AX error, Secure Input active, or untrusted process.
    Unknown,
}

/// Probe `AXSelectedText` distinguishing confirmed empty selection (`Empty`),
/// non-empty selection (`Selected`), and unsupported/failed AX queries (`Unknown`).
pub fn read_ax_selection_state(snapshot: &MacFocusSnapshot) -> AxSelectionState {
    if snapshot.secure_input || !snapshot.ax_trusted {
        return AxSelectionState::Unknown;
    }
    let Some(ref elem) = snapshot.element else {
        return AxSelectionState::Unknown;
    };
    let elem_ref = elem.as_mut_ptr() as AXUIElementRef;
    unsafe {
        match copy_ax_string_attr(elem_ref, "AXSelectedText") {
            AxAttr::Value(s) if !s.is_empty() => AxSelectionState::Selected(s),
            AxAttr::Value(_) | AxAttr::NoValue => AxSelectionState::Empty,
            AxAttr::Unsupported | AxAttr::Error => AxSelectionState::Unknown,
        }
    }
}

/// Check whether the retained focused element currently has a non-empty text selection.
/// Returns `Some(true)` if text is selected, `Some(false)` ONLY if `AXSelectedText` is supported
/// and confirmed empty, and `None` if unsupported or AX failed (fail-closed!).
pub fn has_non_empty_ax_selection(snapshot: &MacFocusSnapshot) -> Option<bool> {
    match read_ax_selection_state(snapshot) {
        AxSelectionState::Selected(_) => Some(true),
        AxSelectionState::Empty => Some(false),
        AxSelectionState::Unknown => None,
    }
}

/// Read non-empty `AXSelectedText` directly from a verified `MacFocusSnapshot`'s retained `AXUIElement`.
pub fn read_ax_selected_text(snapshot: &MacFocusSnapshot) -> Option<String> {
    match read_ax_selection_state(snapshot) {
        AxSelectionState::Selected(s) => Some(s),
        AxSelectionState::Empty | AxSelectionState::Unknown => None,
    }
}

/// Read-only check whether `AXSelectedText` is settable on the verified element.
/// Returns `Some(true)` if settable, `Some(false)` if explicitly read-only (`K_AX_ERROR_SUCCESS`
/// with `settable == 0`), and `None` on AX errors, Secure Input, or untrusted state (fail-closed!).
pub fn ax_selected_text_settable(snapshot: &MacFocusSnapshot) -> Option<bool> {
    if snapshot.secure_input || !snapshot.ax_trusted {
        return None;
    }
    let elem = snapshot.element.as_ref()?;
    let elem_ref = elem.as_mut_ptr() as AXUIElementRef;
    unsafe {
        let k_sel = cf_string("AXSelectedText")?;
        let mut settable: u8 = 0;
        if AXUIElementIsAttributeSettable(elem_ref, k_sel.as_ptr() as CFStringRef, &mut settable)
            == K_AX_ERROR_SUCCESS
        {
            Some(settable != 0)
        } else {
            None
        }
    }
}

/// Write `AXSelectedText` directly on the verified element (without touching `NSPasteboard`).
/// Caller should verify `is_ax_selected_text_settable` and commit IPC cancellation state first!
pub fn set_ax_selected_text(snapshot: &MacFocusSnapshot, replacement: &str) -> bool {
    if snapshot.secure_input || !snapshot.ax_trusted {
        return false;
    }
    let Some(ref elem) = snapshot.element else {
        return false;
    };
    let elem_ref = elem.as_mut_ptr() as AXUIElementRef;
    unsafe {
        let Some(k_sel) = cf_string("AXSelectedText") else {
            return false;
        };
        let Some(val) = cf_string(replacement) else {
            return false;
        };
        AXUIElementSetAttributeValue(elem_ref, k_sel.as_ptr() as CFStringRef, val.as_ptr())
            == K_AX_ERROR_SUCCESS
    }
}

enum AxAttr {
    Value(String),
    NoValue,
    Unsupported,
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
                return AxAttr::NoValue;
            };
            match cf_string_to_rust(owned.as_ptr()) {
                Some(s) => AxAttr::Value(s),
                None => AxAttr::Error,
            }
        }
        K_AX_ERROR_NO_VALUE => AxAttr::NoValue,
        K_AX_ERROR_ATTRIBUTE_UNSUPPORTED => AxAttr::Unsupported,
        _ => AxAttr::Error,
    }
}

unsafe fn copy_ax_window(elem: AXUIElementRef) -> Option<CfOwned> {
    let key = cf_string("AXWindow")?;
    let mut raw: CFTypeRef = std::ptr::null();
    if AXUIElementCopyAttributeValue(elem, key.as_ptr() as CFStringRef, &mut raw)
        != K_AX_ERROR_SUCCESS
    {
        return None;
    }
    CfOwned::from_owned(raw)
}
