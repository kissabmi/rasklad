//! macOS Quartz `CGEvent` text replacement injector:
//! - Tags every synthetic event with `kCGEventSourceUserData = RASKLAD_MAGIC_USER_DATA`
//! - Uses `kCGEventSourceStatePrivate` so synthetic events never corrupt global physical modifier state
//! - Splits Unicode text into UTF-16 code-unit chunks (<= 16 units) WITHOUT splitting surrogate pairs
//! - Preserves trigger flags on Pass replay (e.g. `Shift+Space` stays `Shift+Space`)
//! - Never synthesizes fake global modifier key-ups for physically held Cmd/Ctrl/Option keys

use crate::ffi::{
    CFTypeRef, CGEventCreateKeyboardEvent, CGEventFlags, CGEventKeyboardSetUnicodeString,
    CGEventPost, CGEventRef, CGEventSetFlags, CGEventSetIntegerValueField, CGEventSourceCreate,
    CGEventSourceRef, CfOwned, K_CG_EVENT_FLAG_MASK_COMMAND, K_CG_EVENT_SOURCE_STATE_PRIVATE,
    K_CG_EVENT_SOURCE_USER_DATA, K_CG_SESSION_EVENT_TAP,
};
use rasklad_core::PhysicalKey;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Unique tag placed in `kCGEventSourceUserData` (`42`) so our `CGEventTap` passes our own
/// synthetic events immediately without recursion.
pub const RASKLAD_MAGIC_USER_DATA: i64 = 0x524B_4C44;

const KVK_BACKSPACE: u16 = 0x33;
const KVK_RETURN: u16 = 0x24;
const KVK_SPACE: u16 = 0x31;
const KVK_C: u16 = 0x08;
const KVK_V: u16 = 0x09;

#[derive(Debug, Clone, Copy)]
pub struct QueuedMacKey {
    pub hold_id: u64,
    pub focus_epoch: u64,
    pub keycode: u16,
    pub is_up: bool,
    pub flags: CGEventFlags,
}

pub fn trigger_to_macos_keycode(key: PhysicalKey) -> Option<u16> {
    match key {
        PhysicalKey::Space => Some(KVK_SPACE),
        PhysicalKey::Enter => Some(KVK_RETURN),
        _ => None,
    }
}

/// Wait up to `max_wait` for physically held Ctrl/Option/Cmd (and optionally Shift) flags to clear.
/// Returns `true` if modifiers are clear, `false` if still held after deadline (caller should abort).
pub fn wait_for_modifiers_clear(
    live_flags: &AtomicU64,
    blocking_mask: u64,
    max_wait: Duration,
) -> bool {
    let deadline = Instant::now() + max_wait;
    while (live_flags.load(Ordering::Acquire) & blocking_mask) != 0 {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    true
}

/// Re-emit a single held trigger key preserving its exact `CGEventFlags` (e.g. `Shift+Space`).
pub fn send_passthrough_key(keycode: u16, flags: CGEventFlags) -> bool {
    unsafe {
        let Some(src) =
            CfOwned::from_owned(CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_PRIVATE) as CFTypeRef)
        else {
            return false;
        };
        let src_ref = src.as_mut_ptr() as CGEventSourceRef;
        let Some(down) = make_key_event(src_ref, keycode, true, flags) else {
            return false;
        };
        let Some(up) = make_key_event(src_ref, keycode, false, flags) else {
            return false;
        };
        CGEventPost(K_CG_SESSION_EVENT_TAP, down.as_mut_ptr() as CGEventRef);
        CGEventPost(K_CG_SESSION_EVENT_TAP, up.as_mut_ptr() as CGEventRef);
    }
    true
}

/// Emit `backspaces` x Backspace (`0x33`), Unicode `text` via `CGEventKeyboardSetUnicodeString`,
/// and optional `trigger_keycode` (e.g. Space `0x31`).
/// Pre-builds all `CGEvent` objects before posting to minimize inter-event race windows.
pub fn send_replacement(backspaces: usize, text: &str, trigger_keycode: Option<u16>) -> bool {
    unsafe {
        let Some(src) =
            CfOwned::from_owned(CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_PRIVATE) as CFTypeRef)
        else {
            return false;
        };
        let src_ref = src.as_mut_ptr() as CGEventSourceRef;

        let mut bs_events: Vec<CfOwned> = Vec::with_capacity(backspaces * 2);
        for _ in 0..backspaces {
            let Some(down) = make_key_event(src_ref, KVK_BACKSPACE, true, 0) else {
                return false;
            };
            let Some(up) = make_key_event(src_ref, KVK_BACKSPACE, false, 0) else {
                return false;
            };
            bs_events.push(down);
            bs_events.push(up);
        }

        // Encode text into UTF-16 chunks (<= 16 units) without ever splitting a surrogate pair!
        let utf16: Vec<u16> = text.encode_utf16().collect();
        let mut text_events: Vec<CfOwned> = Vec::new();
        let mut idx = 0usize;
        while idx < utf16.len() {
            let mut end = (idx + 16).min(utf16.len());
            if end < utf16.len() && (0xD800..=0xDBFF).contains(&utf16[end - 1]) {
                end = end.saturating_sub(1);
                if end == idx {
                    end = (idx + 2).min(utf16.len());
                }
            }
            let chunk = &utf16[idx..end];
            let Some(down) = make_unicode_event(src_ref, chunk, true) else {
                return false;
            };
            let Some(up) = make_unicode_event(src_ref, chunk, false) else {
                return false;
            };
            text_events.push(down);
            text_events.push(up);
            idx = end;
        }

        let mut trig_events: Vec<CfOwned> = Vec::new();
        if let Some(kc) = trigger_keycode {
            let Some(down) = make_key_event(src_ref, kc, true, 0) else {
                return false;
            };
            let Some(up) = make_key_event(src_ref, kc, false, 0) else {
                return false;
            };
            trig_events.push(down);
            trig_events.push(up);
        }

        for ev in &bs_events {
            CGEventPost(K_CG_SESSION_EVENT_TAP, ev.as_mut_ptr() as CGEventRef);
        }
        if !bs_events.is_empty() && (!text_events.is_empty() || !trig_events.is_empty()) {
            std::thread::sleep(Duration::from_millis(1));
        }
        for ev in &text_events {
            CGEventPost(K_CG_SESSION_EVENT_TAP, ev.as_mut_ptr() as CGEventRef);
        }
        for ev in &trig_events {
            CGEventPost(K_CG_SESSION_EVENT_TAP, ev.as_mut_ptr() as CGEventRef);
        }
    }
    true
}

/// Replay queued physical keys captured during an active hold in exact FIFO order.
/// Caller MUST verify the target focus still matches before invoking this!
pub fn send_queued_keys(queued: &[QueuedMacKey], drop_enter: bool) {
    if queued.is_empty() {
        return;
    }
    unsafe {
        let Some(src) =
            CfOwned::from_owned(CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_PRIVATE) as CFTypeRef)
        else {
            return;
        };
        let src_ref = src.as_mut_ptr() as CGEventSourceRef;
        for &q in queued {
            if drop_enter && q.keycode == KVK_RETURN {
                continue;
            }
            if let Some(ev) = make_key_event(src_ref, q.keycode, !q.is_up, q.flags) {
                CGEventPost(K_CG_SESSION_EVENT_TAP, ev.as_mut_ptr() as CGEventRef);
            }
        }
    }
}

/// Post tagged `Cmd+C` (`copy = true`) or `Cmd+V` (`copy = false`).
pub fn send_cmd_copy_or_paste(copy: bool) -> bool {
    let kc = if copy { KVK_C } else { KVK_V };
    unsafe {
        let Some(src) =
            CfOwned::from_owned(CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_PRIVATE) as CFTypeRef)
        else {
            return false;
        };
        let src_ref = src.as_mut_ptr() as CGEventSourceRef;
        let Some(down) = make_key_event(src_ref, kc, true, K_CG_EVENT_FLAG_MASK_COMMAND) else {
            return false;
        };
        let Some(up) = make_key_event(src_ref, kc, false, K_CG_EVENT_FLAG_MASK_COMMAND) else {
            return false;
        };
        CGEventPost(K_CG_SESSION_EVENT_TAP, down.as_mut_ptr() as CGEventRef);
        CGEventPost(K_CG_SESSION_EVENT_TAP, up.as_mut_ptr() as CGEventRef);
    }
    true
}

unsafe fn make_key_event(
    src: CGEventSourceRef,
    keycode: u16,
    key_down: bool,
    flags: CGEventFlags,
) -> Option<CfOwned> {
    let ev = CfOwned::from_owned(
        CGEventCreateKeyboardEvent(src, keycode, u8::from(key_down)) as CFTypeRef
    )?;
    let ptr = ev.as_mut_ptr() as CGEventRef;
    CGEventSetFlags(ptr, flags);
    CGEventSetIntegerValueField(ptr, K_CG_EVENT_SOURCE_USER_DATA, RASKLAD_MAGIC_USER_DATA);
    Some(ev)
}

unsafe fn make_unicode_event(
    src: CGEventSourceRef,
    utf16_chunk: &[u16],
    key_down: bool,
) -> Option<CfOwned> {
    let ev =
        CfOwned::from_owned(CGEventCreateKeyboardEvent(src, 0, u8::from(key_down)) as CFTypeRef)?;
    let ptr = ev.as_mut_ptr() as CGEventRef;
    CGEventSetFlags(ptr, 0);
    CGEventKeyboardSetUnicodeString(ptr, utf16_chunk.len(), utf16_chunk.as_ptr());
    CGEventSetIntegerValueField(ptr, K_CG_EVENT_SOURCE_USER_DATA, RASKLAD_MAGIC_USER_DATA);
    Some(ev)
}
