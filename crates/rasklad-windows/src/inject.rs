//! Win32 `SendInput` replacement injector with `dwExtraInfo` magic tagging,
//! full modifier isolation (Shift/Ctrl/Alt), `KEYEVENTF_UNICODE` default mode,
//! optional per-app scancode mode, and exact return-count reporting.

use rasklad_core::KeyStroke;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE, VIRTUAL_KEY, VK_BACK, VK_CAPITAL,
    VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_RCONTROL, VK_RETURN, VK_RMENU, VK_RSHIFT, VK_SPACE,
};

/// Unique tag placed in `KEYBDINPUT::dwExtraInfo` (paired with `LLKHF_INJECTED`) so
/// `WH_KEYBOARD_LL` recognizes our own synthetic events without recursion.
pub const RASKLAD_MAGIC_EXTRA_INFO: usize = 0x524B_4C44;

/// Physical key event captured while a replacement is in flight (`Replaying` queue).
#[derive(Debug, Clone, Copy)]
pub struct QueuedWinKey {
    pub vk: u16,
    pub scan: u16,
    pub extended: bool,
    pub is_up: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SendBatchResult {
    pub sent: usize,
    pub total: usize,
}

impl SendBatchResult {
    #[inline]
    pub const fn complete(self) -> bool {
        self.sent == self.total
    }
}

pub fn build_replacement_inputs(
    backspaces: usize,
    text: &str,
    strokes: &[KeyStroke],
    use_scancodes: bool,
    trigger_vk: Option<u16>,
    toggle_capslock: bool,
) -> Vec<INPUT> {
    let mut inputs: Vec<INPUT> = Vec::with_capacity(backspaces * 2 + text.len() * 2 + 24);

    // 1. Temporarily release ALL physically held Shift/Ctrl/Alt keys (both sides!) so e.g.
    //    `Ctrl+Shift+Z` Undo never emits `Ctrl+Backspace` (which deletes an entire word!).
    let all_mods = [
        VK_LSHIFT.0,
        VK_RSHIFT.0,
        VK_LCONTROL.0,
        VK_RCONTROL.0,
        VK_LMENU.0,
        VK_RMENU.0,
    ];
    let mut held_mods = Vec::new();
    for vk in all_mods {
        let down = unsafe { (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0 };
        if down {
            held_mods.push(vk);
            push_vk(&mut inputs, vk, true);
        }
    }

    // 2. Backspaces.
    for _ in 0..backspaces {
        push_vk(&mut inputs, VK_BACK.0, false);
        push_vk(&mut inputs, VK_BACK.0, true);
    }

    // 3. Toggle CapsLock OFF if requested.
    if toggle_capslock {
        push_vk(&mut inputs, VK_CAPITAL.0, false);
        push_vk(&mut inputs, VK_CAPITAL.0, true);
    }

    // 4. Replacement payload.
    if use_scancodes {
        let mut synth_shift = false;
        for s in strokes {
            if s.shift != synth_shift {
                push_vk(&mut inputs, VK_LSHIFT.0, !s.shift);
                synth_shift = s.shift;
            }
            if let Some(scan) = s.key.to_evdev() {
                push_scan(&mut inputs, scan, false, false);
                push_scan(&mut inputs, scan, false, true);
            }
        }
        if synth_shift {
            push_vk(&mut inputs, VK_LSHIFT.0, true);
        }
    } else {
        for unit in text.encode_utf16() {
            push_unicode(&mut inputs, unit, false);
            push_unicode(&mut inputs, unit, true);
        }
    }

    // 5. Trigger key (Space / Enter).
    if let Some(vk) = trigger_vk {
        push_vk(&mut inputs, vk, false);
        push_vk(&mut inputs, vk, true);
    }

    // 6. Restore modifiers that are STILL physically held right now.
    for &vk in &held_mods {
        let still_down = unsafe { (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0 };
        if still_down {
            push_vk(&mut inputs, vk, false);
        }
    }

    inputs
}

pub fn send_replacement(
    backspaces: usize,
    text: &str,
    strokes: &[KeyStroke],
    use_scancodes: bool,
    trigger_vk: Option<u16>,
    toggle_capslock: bool,
) -> SendBatchResult {
    let inputs = build_replacement_inputs(
        backspaces,
        text,
        strokes,
        use_scancodes,
        trigger_vk,
        toggle_capslock,
    );
    send_batch(&inputs)
}

/// Emit queued user keys captured during `Replaying` in exact chronological order.
pub fn send_queued_keys(queued: &[QueuedWinKey], drop_enter: bool) -> SendBatchResult {
    if queued.is_empty() {
        return SendBatchResult { sent: 0, total: 0 };
    }
    let mut inputs = Vec::with_capacity(queued.len());
    for &q in queued {
        if drop_enter && q.vk == VK_RETURN.0 {
            continue;
        }
        push_scan(&mut inputs, q.scan, q.extended, q.is_up);
    }
    send_batch(&inputs)
}

pub fn trigger_to_vk(key: rasklad_core::PhysicalKey) -> Option<u16> {
    match key {
        rasklad_core::PhysicalKey::Space => Some(VK_SPACE.0),
        rasklad_core::PhysicalKey::Enter => Some(VK_RETURN.0),
        _ => None,
    }
}

pub fn send_batch(inputs: &[INPUT]) -> SendBatchResult {
    if inputs.is_empty() {
        return SendBatchResult { sent: 0, total: 0 };
    }
    let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) } as usize;
    if sent != inputs.len() {
        tracing::warn!(
            expected = inputs.len(),
            sent = sent,
            "SendInput delivered partial batch (not retrying blindly)"
        );
    }
    SendBatchResult {
        sent,
        total: inputs.len(),
    }
}

fn push_vk(inputs: &mut Vec<INPUT>, vk: u16, is_up: bool) {
    let flags = if is_up {
        KEYEVENTF_KEYUP
    } else {
        Default::default()
    };
    inputs.push(INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: RASKLAD_MAGIC_EXTRA_INFO,
            },
        },
    });
}

fn push_unicode(inputs: &mut Vec<INPUT>, code_unit: u16, is_up: bool) {
    let flags = if is_up {
        KEYEVENTF_UNICODE | KEYEVENTF_KEYUP
    } else {
        KEYEVENTF_UNICODE
    };
    inputs.push(INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: code_unit,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: RASKLAD_MAGIC_EXTRA_INFO,
            },
        },
    });
}

fn push_scan(inputs: &mut Vec<INPUT>, scan: u16, extended: bool, is_up: bool) {
    let mut flags = KEYEVENTF_SCANCODE;
    if is_up {
        flags |= KEYEVENTF_KEYUP;
    }
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    inputs.push(INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: RASKLAD_MAGIC_EXTRA_INFO,
            },
        },
    });
}
