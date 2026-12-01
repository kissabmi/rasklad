//! Windows keyboard layout inspection and foreground window switching (`WM_INPUTLANGCHANGEREQUEST`).

use rasklad_core::Layout;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyboardLayout, GetKeyboardLayoutList, HKL};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, PostMessageW, WM_INPUTLANGCHANGEREQUEST,
};

const PRIMARY_LANG_ENGLISH: u16 = 0x09;
const PRIMARY_LANG_RUSSIAN: u16 = 0x19;
const LAYOUT_US_QWERTY: u16 = 0x0409;
const LAYOUT_RU_JCUKEN: u16 = 0x0419;

#[inline]
pub fn layout_from_hkl(hkl: HKL) -> Option<Layout> {
    let lang_id = (hkl.0 as usize) & 0xFFFF;
    let primary = (lang_id & 0x03FF) as u16;
    match primary {
        PRIMARY_LANG_ENGLISH => Some(Layout::En),
        PRIMARY_LANG_RUSSIAN => Some(Layout::Ru),
        _ => None,
    }
}

/// Check whether `hkl` specifically uses standard US QWERTY or RU ЙЦУКЕН device layout
/// (needed when scancode replay mode is active so US Dvorak isn't mistaken for US QWERTY!).
#[inline]
pub fn is_standard_qwerty_or_jcuken(hkl: HKL, expected: Layout) -> bool {
    let raw = hkl.0 as usize;
    let device_id = ((raw >> 16) & 0xFFFF) as u16;
    let lang_id = (raw & 0xFFFF) as u16;
    match expected {
        Layout::En => {
            device_id == LAYOUT_US_QWERTY || (device_id == 0 && lang_id == LAYOUT_US_QWERTY)
        }
        Layout::Ru => {
            device_id == LAYOUT_RU_JCUKEN || (device_id == 0 && lang_id == LAYOUT_RU_JCUKEN)
        }
    }
}

pub fn current_hkl_for_thread(thread_id: u32) -> HKL {
    unsafe { GetKeyboardLayout(thread_id) }
}

pub fn current_layout_for_thread(thread_id: u32) -> Option<Layout> {
    layout_from_hkl(current_hkl_for_thread(thread_id))
}

/// Find installed English and Russian `HKL` handles in the current session,
/// preferring standard US QWERTY (`0x0409`) and Russian ЙЦУКЕН (`0x0419`).
pub fn find_installed_hkls() -> (Option<HKL>, Option<HKL>) {
    let mut list = [HKL::default(); 32];
    let count = unsafe { GetKeyboardLayoutList(Some(&mut list)) };
    if count <= 0 {
        return (None, None);
    }
    let slice = &list[..(count as usize).min(list.len())];
    let mut en = slice
        .iter()
        .copied()
        .find(|&h| is_standard_qwerty_or_jcuken(h, Layout::En));
    let mut ru = slice
        .iter()
        .copied()
        .find(|&h| is_standard_qwerty_or_jcuken(h, Layout::Ru));
    for &hkl in slice {
        match layout_from_hkl(hkl) {
            Some(Layout::En) if en.is_none() => en = Some(hkl),
            Some(Layout::Ru) if ru.is_none() => ru = Some(hkl),
            _ => {}
        }
    }
    (en, ru)
}

/// Request foreground window layout change via `WM_INPUTLANGCHANGEREQUEST` and wait bounded <= 80 ms
/// verifying foreground HWND has not changed and thread HKL matches `target`
/// (exact HKL match when `require_exact_hkl` is true for scancode mode).
pub fn switch_window_layout(
    hwnd_fg: HWND,
    hwnd_focus: HWND,
    thread_id: u32,
    target: Layout,
    require_exact_hkl: bool,
) -> Result<bool, String> {
    let (en, ru) = find_installed_hkls();
    let target_hkl = match target {
        Layout::En => en,
        Layout::Ru => ru,
    }
    .ok_or_else(|| format!("layout {target:?} is not installed in Windows keyboard layouts"))?;

    if require_exact_hkl && !is_standard_qwerty_or_jcuken(target_hkl, target) {
        return Ok(false);
    }

    let post_target = if !hwnd_focus.0.is_null() {
        hwnd_focus
    } else {
        hwnd_fg
    };
    unsafe {
        let _ = PostMessageW(
            post_target,
            WM_INPUTLANGCHANGEREQUEST,
            WPARAM(0),
            LPARAM(target_hkl.0 as isize),
        );
        if post_target != hwnd_fg && !hwnd_fg.0.is_null() {
            let _ = PostMessageW(
                hwnd_fg,
                WM_INPUTLANGCHANGEREQUEST,
                WPARAM(0),
                LPARAM(target_hkl.0 as isize),
            );
        }
    }

    let deadline = Instant::now() + Duration::from_millis(80);
    while Instant::now() < deadline {
        let curr_fg = unsafe { GetForegroundWindow() };
        if curr_fg != hwnd_fg {
            return Ok(false);
        }
        let curr_hkl = current_hkl_for_thread(thread_id);
        let matched = if require_exact_hkl {
            curr_hkl == target_hkl
        } else {
            layout_from_hkl(curr_hkl) == Some(target)
        };
        if matched {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    Ok(false)
}
