//! macOS Carbon Text Input Sources (TIS) layout reading and switching.
//! IMPORTANT: All functions in this module MUST be called on the main thread (Apple TIS requirement)!
//! Supports both Russian layouts on macOS:
//! - `com.apple.keylayout.RussianWin` -> `RuVariant::RussianPc`
//! - `com.apple.keylayout.Russian`    -> `RuVariant::RussianApple`
//!
//! Resolves the effective `RuVariant` from the installed/preferred Russian TIS ID even when
//! currently typing in US/ABC so `EN -> RU` conversion matches the exact Russian layout enabled!

use crate::ffi::{
    cf_string_to_rust, kTISCategoryKeyboardInputSource, kTISPropertyInputSourceCategory,
    kTISPropertyInputSourceID, kTISPropertyInputSourceIsEnabled,
    kTISPropertyInputSourceIsSelectCapable, CFArrayGetCount, CFArrayGetValueAtIndex,
    CFBooleanGetValue, CFBooleanRef, CFTypeRef, CfOwned, TISCopyCurrentKeyboardInputSource,
    TISCreateInputSourceList, TISGetInputSourceProperty, TISInputSourceRef, TISSelectInputSource,
};
use rasklad_core::{Layout, RuVariant};
use std::time::{Duration, Instant};

pub const ID_US: &str = "com.apple.keylayout.US";
pub const ID_ABC: &str = "com.apple.keylayout.ABC";
pub const ID_RUSSIAN_WIN: &str = "com.apple.keylayout.RussianWin";
pub const ID_RUSSIAN_APPLE: &str = "com.apple.keylayout.Russian";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActiveLayoutSource {
    Supported {
        layout: Layout,
        ru_variant: RuVariant,
        source_id: String,
    },
    Unsupported {
        source_id: String,
    },
    Unknown,
}

impl ActiveLayoutSource {
    pub fn source_id(&self) -> Option<&str> {
        match self {
            Self::Supported { source_id, .. } | Self::Unsupported { source_id } => Some(source_id),
            Self::Unknown => None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct InstalledSources {
    pub en_ids: Vec<String>,
    pub ru_ids: Vec<String>,
}

impl InstalledSources {
    /// Determine which `RuVariant` will be used when targeting Russian, taking into account
    /// the user's preferred RU source ID (or preferring `RussianWin` if both are enabled).
    pub fn effective_ru_variant(&self, preferred_ru_id: Option<&str>) -> RuVariant {
        let chosen = preferred_ru_id
            .and_then(|pref| self.ru_ids.iter().find(|c| c.as_str() == pref))
            .or_else(|| self.ru_ids.iter().find(|c| c.as_str() == ID_RUSSIAN_WIN))
            .or_else(|| self.ru_ids.first());
        match chosen.map(String::as_str) {
            Some(ID_RUSSIAN_APPLE) => RuVariant::RussianApple,
            _ => RuVariant::RussianPc,
        }
    }
}

/// Classify a TIS input source ID into a supported `(Layout, RuVariant)` pair.
pub fn classify_tis_id(id: &str) -> Option<(Layout, RuVariant)> {
    match id {
        ID_US | ID_ABC => Some((Layout::En, RuVariant::RussianPc)),
        ID_RUSSIAN_WIN => Some((Layout::Ru, RuVariant::RussianPc)),
        ID_RUSSIAN_APPLE => Some((Layout::Ru, RuVariant::RussianApple)),
        _ => None,
    }
}

/// Determine the preferred `RuVariant` for `rasklad doctor --test` on macOS (MUST run on main thread).
pub fn preferred_ru_variant_main() -> RuVariant {
    if let ActiveLayoutSource::Supported {
        layout: Layout::Ru,
        ru_variant,
        ..
    } = current_input_source_main()
    {
        return ru_variant;
    }
    list_supported_sources_main().effective_ru_variant(None)
}

/// Read the currently active keyboard input source (MUST run on main thread).
pub fn current_input_source_main() -> ActiveLayoutSource {
    unsafe {
        let Some(src) = CfOwned::from_owned(TISCopyCurrentKeyboardInputSource() as *const _) else {
            return ActiveLayoutSource::Unknown;
        };
        let id_ptr = TISGetInputSourceProperty(
            src.as_mut_ptr() as TISInputSourceRef,
            kTISPropertyInputSourceID,
        ) as CFTypeRef;
        let Some(source_id) = cf_string_to_rust(id_ptr) else {
            return ActiveLayoutSource::Unknown;
        };
        if let Some((layout, ru_variant)) = classify_tis_id(&source_id) {
            ActiveLayoutSource::Supported {
                layout,
                ru_variant,
                source_id,
            }
        } else {
            ActiveLayoutSource::Unsupported { source_id }
        }
    }
}

/// Enumerate enabled, select-capable supported EN and RU keyboard input sources (MUST run on main thread).
pub fn list_supported_sources_main() -> InstalledSources {
    let mut out = InstalledSources::default();
    unsafe {
        let Some(arr) = CfOwned::from_owned(TISCreateInputSourceList(std::ptr::null(), 0)) else {
            return out;
        };
        let count = CFArrayGetCount(arr.as_ptr());
        let expected_cat = cf_string_to_rust(kTISCategoryKeyboardInputSource as CFTypeRef);

        for i in 0..count {
            let item = CFArrayGetValueAtIndex(arr.as_ptr(), i) as TISInputSourceRef;
            if item.is_null() {
                continue;
            }
            let enabled =
                TISGetInputSourceProperty(item, kTISPropertyInputSourceIsEnabled) as CFBooleanRef;
            let selectable = TISGetInputSourceProperty(item, kTISPropertyInputSourceIsSelectCapable)
                as CFBooleanRef;
            if enabled.is_null()
                || selectable.is_null()
                || CFBooleanGetValue(enabled) == 0
                || CFBooleanGetValue(selectable) == 0
            {
                continue;
            }
            let cat_ptr =
                TISGetInputSourceProperty(item, kTISPropertyInputSourceCategory) as CFTypeRef;
            if cf_string_to_rust(cat_ptr) != expected_cat {
                continue;
            }
            let id_ptr = TISGetInputSourceProperty(item, kTISPropertyInputSourceID) as CFTypeRef;
            let Some(id) = cf_string_to_rust(id_ptr) else {
                continue;
            };
            match classify_tis_id(&id) {
                Some((Layout::En, _)) => out.en_ids.push(id),
                Some((Layout::Ru, _)) => out.ru_ids.push(id),
                None => {}
            }
        }
    }
    out
}

/// Select the preferred input source for `target` layout (MUST run on main thread),
/// verify `OSStatus == 0`, and confirm the exact active TIS ID within <= 80 ms.
/// Returns `Ok(Some(selected_id))` on confirmed switch, `Ok(None)` if not confirmed or unavailable.
pub fn select_layout_main(
    target: Layout,
    preferred_id: Option<&str>,
) -> Result<Option<String>, String> {
    let installed = list_supported_sources_main();
    let candidates = match target {
        Layout::En => &installed.en_ids,
        Layout::Ru => &installed.ru_ids,
    };
    if candidates.is_empty() {
        return Err(format!(
            "no supported macOS keyboard input source enabled for {target:?}"
        ));
    }

    let chosen_id = preferred_id
        .and_then(|pref| candidates.iter().find(|c| c.as_str() == pref))
        .or_else(|| match target {
            Layout::En => candidates
                .iter()
                .find(|c| c.as_str() == ID_US)
                .or_else(|| candidates.first()),
            Layout::Ru => candidates
                .iter()
                .find(|c| c.as_str() == ID_RUSSIAN_WIN)
                .or_else(|| candidates.first()),
        })
        .cloned()
        .ok_or_else(|| format!("no selectable input source for {target:?}"))?;

    unsafe {
        let Some(arr) = CfOwned::from_owned(TISCreateInputSourceList(std::ptr::null(), 0)) else {
            return Err("TISCreateInputSourceList returned null".into());
        };
        let count = CFArrayGetCount(arr.as_ptr());
        let mut found_ref: TISInputSourceRef = std::ptr::null_mut();
        for i in 0..count {
            let item = CFArrayGetValueAtIndex(arr.as_ptr(), i) as TISInputSourceRef;
            if item.is_null() {
                continue;
            }
            let id_ptr = TISGetInputSourceProperty(item, kTISPropertyInputSourceID) as CFTypeRef;
            if cf_string_to_rust(id_ptr).as_deref() == Some(chosen_id.as_str()) {
                found_ref = item;
                break;
            }
        }
        if found_ref.is_null() {
            return Ok(None);
        }

        let status = TISSelectInputSource(found_ref);
        if status != 0 {
            return Err(format!(
                "TISSelectInputSource({chosen_id}) failed: OSStatus={status}"
            ));
        }
    }

    let deadline = Instant::now() + Duration::from_millis(80);
    while Instant::now() < deadline {
        if let ActiveLayoutSource::Supported { source_id, .. } = current_input_source_main() {
            if source_id == chosen_id {
                return Ok(Some(chosen_id));
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    Ok(None)
}
