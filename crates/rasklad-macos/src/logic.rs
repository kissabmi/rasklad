//! Cross-platform testable macOS agent/tap helpers:
//! - Injection planning for Inverted-CapsLock (`toggle_capslock == true` performs text/layout
//!   replacement while skipping hardware CapsLock toggle, matching README.md)
//! - Pure double-Shift tap detector for `manual_hotkey = "double_shift"`

use rasklad_core::{ModifierState, PhysicalKey, ReplacementPlan, UndoPlan};
use std::time::{Duration, Instant};

const DOUBLE_SHIFT_WINDOW: Duration = Duration::from_millis(350);

pub const KVK_LSHIFT_CODE: u16 = 0x38;
pub const KVK_RSHIFT_CODE: u16 = 0x3C;

/// Injection parameters derived from a core `ReplacementPlan` or `UndoPlan` for macOS.
/// Hardware CapsLock toggling is intentionally skipped on macOS while still applying the
/// Unicode text fix and layout switch cleanly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacInjectionPlan<'a> {
    pub backspaces: usize,
    pub text: &'a str,
    pub trigger: Option<PhysicalKey>,
    pub skipped_hardware_capslock_toggle: bool,
}

pub fn prepare_macos_replace_injection(plan: &ReplacementPlan) -> MacInjectionPlan<'_> {
    MacInjectionPlan {
        backspaces: plan.backspaces,
        text: &plan.replacement_text,
        trigger: plan.trigger,
        skipped_hardware_capslock_toggle: plan.toggle_capslock,
    }
}

pub fn prepare_macos_undo_injection(plan: &UndoPlan) -> MacInjectionPlan<'_> {
    MacInjectionPlan {
        backspaces: plan.backspaces,
        text: &plan.restore_text,
        trigger: plan.trigger,
        skipped_hardware_capslock_toggle: plan.toggle_capslock,
    }
}

/// Pure double-Shift tap detector used by `CGEventTap` to arm a hold on the second Shift release
/// within 350 ms without delaying Shift itself.
#[derive(Debug, Default, Clone, Copy)]
pub struct MacDoubleShiftDetector {
    armed_kc: Option<u16>,
    last_tap: Option<(u16, Instant)>,
}

impl MacDoubleShiftDetector {
    pub fn reset(&mut self) {
        self.armed_kc = None;
        self.last_tap = None;
    }

    pub fn on_key_down(&mut self, keycode: u16, mods: ModifierState, other_shift_down: bool) {
        if (keycode == KVK_LSHIFT_CODE || keycode == KVK_RSHIFT_CODE)
            && !mods.ctrl
            && !mods.alt
            && !mods.meta
            && !other_shift_down
        {
            self.armed_kc = Some(keycode);
        } else {
            self.reset();
        }
    }

    pub fn on_key_up(&mut self, keycode: u16, now: Instant) -> bool {
        if (keycode == KVK_LSHIFT_CODE || keycode == KVK_RSHIFT_CODE)
            && self.armed_kc == Some(keycode)
        {
            self.armed_kc = None;
            if let Some((prev_kc, prev_time)) = self.last_tap {
                if prev_kc == keycode
                    && now.saturating_duration_since(prev_time) <= DOUBLE_SHIFT_WINDOW
                {
                    self.last_tap = None;
                    return true;
                }
            }
            self.last_tap = Some((keycode, now));
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rasklad_core::{Engine, EngineAction, FieldState, Layout, RaskladConfig};

    #[test]
    fn inverted_capslock_replace_and_undo_still_apply_on_macos_without_hardware_toggle() {
        let cfg = RaskladConfig {
            strict_password_guard: false,
            fix_inverted_capslock: true,
            ..Default::default()
        };
        let mut engine = Engine::new(cfg, Layout::En, false);
        engine.set_focus(Some("com.apple.Notes"), FieldState::EditableNormal);
        let now = Instant::now();
        let caps_only = ModifierState {
            capslock: true,
            ..Default::default()
        };
        let caps_and_shift = ModifierState {
            shift: true,
            capslock: true,
            ..Default::default()
        };

        // Type `gHBDTN` with CapsLock ON (first letter Shift+G -> lowercase `g`, rest uppercase).
        assert_eq!(
            engine.on_key_down(PhysicalKey::G, caps_and_shift, now),
            EngineAction::Pass
        );
        for key in [
            PhysicalKey::H,
            PhysicalKey::B,
            PhysicalKey::D,
            PhysicalKey::T,
            PhysicalKey::N,
        ] {
            assert_eq!(engine.on_key_down(key, caps_only, now), EngineAction::Pass);
        }
        let plan = match engine.on_key_down(PhysicalKey::Space, caps_only, now) {
            EngineAction::Replace(p) => p,
            other => panic!("expected Replace for inverted CapsLock gHBDTN, got {other:?}"),
        };
        assert!(plan.toggle_capslock, "core must request toggle_capslock");
        assert_eq!(plan.replacement_text, "Привет");

        let mac_rep = prepare_macos_replace_injection(&plan);
        assert_eq!(mac_rep.backspaces, 6);
        assert_eq!(mac_rep.text, "Привет");
        assert_eq!(mac_rep.trigger, Some(PhysicalKey::Space));
        assert!(mac_rep.skipped_hardware_capslock_toggle);

        // Immediate Backspace Undo must ALSO apply on macOS even though plan.toggle_capslock == true!
        let undo = match engine.on_key_down(PhysicalKey::Backspace, caps_only, now) {
            EngineAction::Undo(u) => u,
            other => panic!("expected Undo after inverted CapsLock Replace, got {other:?}"),
        };
        assert!(undo.toggle_capslock);
        let mac_undo = prepare_macos_undo_injection(&undo);
        assert_eq!(mac_undo.backspaces, 7);
        assert_eq!(mac_undo.text, "gHBDTN");
        assert_eq!(mac_undo.trigger, Some(PhysicalKey::Space));
        assert!(mac_undo.skipped_hardware_capslock_toggle);
    }

    #[test]
    fn mac_double_shift_detector_handles_pure_taps_and_rejects_interleaved_keys() {
        let mut det = MacDoubleShiftDetector::default();
        let plain = ModifierState::default();
        let t0 = Instant::now();

        // Shift -> letter -> Shift must NOT trigger.
        det.on_key_down(KVK_LSHIFT_CODE, plain, false);
        det.on_key_down(
            0x00,
            ModifierState {
                shift: true,
                ..plain
            },
            false,
        );
        assert!(!det.on_key_up(KVK_LSHIFT_CODE, t0 + Duration::from_millis(25)));

        // Two pure LeftShift taps within 350ms trigger on the second release.
        det.on_key_down(KVK_LSHIFT_CODE, plain, false);
        assert!(!det.on_key_up(KVK_LSHIFT_CODE, t0 + Duration::from_millis(100)));
        det.on_key_down(KVK_LSHIFT_CODE, plain, false);
        assert!(det.on_key_up(KVK_LSHIFT_CODE, t0 + Duration::from_millis(250)));

        // Different sides (LeftShift then RightShift) must NOT trigger.
        det.on_key_down(KVK_LSHIFT_CODE, plain, false);
        assert!(!det.on_key_up(KVK_LSHIFT_CODE, t0 + Duration::from_millis(400)));
        det.on_key_down(KVK_RSHIFT_CODE, plain, false);
        assert!(!det.on_key_up(KVK_RSHIFT_CODE, t0 + Duration::from_millis(500)));
    }
}
