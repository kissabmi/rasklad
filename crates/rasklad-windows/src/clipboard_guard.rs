//! Platform-independent clipboard UTF-16 size guard used by the Win32 selection converter.
//! Compiled on all targets so boundary tests execute on Linux CI as well as Windows.

/// Maximum UTF-16 code units (excluding NUL terminator) accepted for selection conversion
/// and clipboard snapshot/restore on Windows. Selections or existing clipboard text exceeding
/// this limit MUST fail cleanly instead of silently truncating!
pub const MAX_CLIPBOARD_UTF16_UNITS: usize = 65_536;

/// Standard Windows clipboard plain-text formats synthesized automatically from `CF_UNICODETEXT`.
pub const CF_TEXT_U32: u32 = 1;
pub const CF_OEMTEXT_U32: u32 = 7;
pub const CF_UNICODETEXT_U32: u32 = 13;
pub const CF_LOCALE_U32: u32 = 16;

/// Returns `true` iff every clipboard format in `formats` is a standard plain-text format
/// (`CF_TEXT`, `CF_OEMTEXT`, `CF_UNICODETEXT`, `CF_LOCALE`) that Windows synthesizes from
/// `CF_UNICODETEXT` on restore. Any rich/binary/custom format (HTML, RTF, images, `CF_HDROP`,
/// etc.) returns `false` so `EmptyClipboard()` never destroys un-restorable clipboard content!
pub fn all_formats_restorable_plain_text(formats: &[u32]) -> bool {
    formats.iter().all(|&fmt| {
        matches!(
            fmt,
            CF_TEXT_U32 | CF_OEMTEXT_U32 | CF_UNICODETEXT_U32 | CF_LOCALE_U32
        )
    })
}

/// Result of post-`Ctrl+C` clipboard ownership and format validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostCopyCheck {
    /// Clipboard is safe to read, replace with converted plain text, and restore.
    Allow,
    /// A non-null clipboard owner belongs to a different window/process than the foreground target.
    ForeignOwner,
    /// Clipboard now contains rich/binary/custom formats outside plain text; refusing to overwrite.
    NonPlainTextFormats,
}

/// Validate clipboard owner and formats observed after sending `Ctrl+C`.
///
/// - If `clip_owner_hwnd != 0` and differs from `fg_hwnd_before`, the owner's PID must match a
///   non-zero `fg_pid_before`; otherwise another process wrote to the clipboard concurrently.
/// - Every present clipboard format must still be a restorable plain-text format.
pub fn validate_post_copy_clipboard(
    fg_hwnd_before: usize,
    fg_pid_before: u32,
    clip_owner_hwnd: usize,
    clip_owner_pid: u32,
    formats: &[u32],
) -> PostCopyCheck {
    if clip_owner_hwnd != 0
        && clip_owner_hwnd != fg_hwnd_before
        && (fg_pid_before == 0 || clip_owner_pid == 0 || clip_owner_pid != fg_pid_before)
    {
        return PostCopyCheck::ForeignOwner;
    }
    if !all_formats_restorable_plain_text(formats) {
        return PostCopyCheck::NonPlainTextFormats;
    }
    PostCopyCheck::Allow
}

/// Decode a `GlobalSize`-bounded UTF-16 slice (`inspected.len() == total_units_in_alloc.min(max_text_units + 1)`)
/// without ever silently truncating text that exceeds `max_text_units`.
///
/// - If a NUL terminator (`0x0000`) appears at index `<= max_text_units`, decodes `&inspected[..nul_pos]`.
///   (Handles over-allocated `HGLOBAL` blocks containing a short NUL-terminated string cleanly.)
/// - If NO NUL appears within `inspected`:
///   - When `total_units_in_alloc > max_text_units` (or `total_units_in_alloc > inspected.len()`),
///     returns `Err` so the caller NEVER replaces a large selection with a truncated prefix!
///   - When the entire allocation fits within `max_text_units` (no truncation possible), decodes all units.
pub fn decode_bounded_utf16(
    inspected: &[u16],
    total_units_in_alloc: usize,
    max_text_units: usize,
) -> Result<String, &'static str> {
    if total_units_in_alloc == 0 {
        return Ok(String::new());
    }
    if let Some(nul_pos) = inspected.iter().position(|&c| c == 0) {
        if nul_pos > max_text_units {
            return Err("clipboard text exceeds safe size limit (65536 UTF-16 code units)");
        }
        return Ok(String::from_utf16_lossy(&inspected[..nul_pos]));
    }
    if total_units_in_alloc > max_text_units || total_units_in_alloc > inspected.len() {
        return Err("clipboard text exceeds safe size limit (65536 UTF-16 code units)");
    }
    Ok(String::from_utf16_lossy(inspected))
}

/// Verify a UTF-8 string's UTF-16 representation fits within `max_text_units`.
pub fn check_utf16_within_limit(text: &str, max_text_units: usize) -> Result<(), &'static str> {
    if text.encode_utf16().count() > max_text_units {
        return Err("text exceeds safe clipboard size limit (65536 UTF-16 code units)");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_70000_char_selection_instead_of_silently_truncating() {
        let mut buf = vec![b'a' as u16; 70_000];
        buf.push(0);
        let inspect = buf.len().min(MAX_CLIPBOARD_UTF16_UNITS + 1);
        let err = decode_bounded_utf16(&buf[..inspect], buf.len(), MAX_CLIPBOARD_UTF16_UNITS)
            .unwrap_err();
        assert!(err.contains("size limit"));
    }

    #[test]
    fn rejects_65537_chars_and_accepts_exact_65536_chars() {
        // 65,537 chars + NUL -> rejected.
        let mut too_big = vec![b'x' as u16; MAX_CLIPBOARD_UTF16_UNITS + 1];
        too_big.push(0);
        let inspect_big = too_big.len().min(MAX_CLIPBOARD_UTF16_UNITS + 1);
        assert!(decode_bounded_utf16(
            &too_big[..inspect_big],
            too_big.len(),
            MAX_CLIPBOARD_UTF16_UNITS
        )
        .is_err());

        // Exact 65,536 chars + NUL -> accepted in full with zero loss.
        let mut exact = vec![b'z' as u16; MAX_CLIPBOARD_UTF16_UNITS];
        exact.push(0);
        let inspect_exact = exact.len().min(MAX_CLIPBOARD_UTF16_UNITS + 1);
        let decoded = decode_bounded_utf16(
            &exact[..inspect_exact],
            exact.len(),
            MAX_CLIPBOARD_UTF16_UNITS,
        )
        .unwrap();
        assert_eq!(decoded.len(), MAX_CLIPBOARD_UTF16_UNITS);
    }

    #[test]
    fn handles_overallocated_hglobal_with_short_nul_terminated_string() {
        let mut buf = vec![b'A' as u16; 100_000];
        let hello: Vec<u16> = "привет".encode_utf16().collect();
        buf[..hello.len()].copy_from_slice(&hello);
        buf[hello.len()] = 0;
        let inspect = buf.len().min(MAX_CLIPBOARD_UTF16_UNITS + 1);
        let decoded =
            decode_bounded_utf16(&buf[..inspect], buf.len(), MAX_CLIPBOARD_UTF16_UNITS).unwrap();
        assert_eq!(decoded, "привет");
    }

    #[test]
    fn handles_empty_and_unterminated_within_limit_vs_over_limit() {
        assert_eq!(
            decode_bounded_utf16(&[], 0, MAX_CLIPBOARD_UTF16_UNITS).unwrap(),
            ""
        );
        assert_eq!(
            decode_bounded_utf16(&[0], 1, MAX_CLIPBOARD_UTF16_UNITS).unwrap(),
            ""
        );
        let small_no_nul: Vec<u16> = "ok".encode_utf16().collect();
        assert_eq!(
            decode_bounded_utf16(&small_no_nul, small_no_nul.len(), MAX_CLIPBOARD_UTF16_UNITS)
                .unwrap(),
            "ok"
        );
        let big_no_nul = vec![b'q' as u16; MAX_CLIPBOARD_UTF16_UNITS + 1];
        assert!(
            decode_bounded_utf16(&big_no_nul, big_no_nul.len(), MAX_CLIPBOARD_UTF16_UNITS).is_err()
        );
    }

    #[test]
    fn check_utf16_limit_counts_surrogate_pairs() {
        assert!(check_utf16_within_limit("hello", 5).is_ok());
        // Emoji U+1F600 takes 2 UTF-16 code units.
        assert!(check_utf16_within_limit("😀", 1).is_err());
        assert!(check_utf16_within_limit("😀", 2).is_ok());
    }

    #[test]
    fn plain_text_format_filter_rejects_rich_html_rtf_and_binary_formats() {
        assert!(all_formats_restorable_plain_text(&[]));
        assert!(all_formats_restorable_plain_text(&[
            CF_UNICODETEXT_U32,
            CF_TEXT_U32,
            CF_OEMTEXT_U32,
            CF_LOCALE_U32,
        ]));
        // CF_DIB (8), CF_HDROP (15), registered HTML/RTF format (>= 0xC000) MUST be rejected!
        assert!(!all_formats_restorable_plain_text(&[CF_UNICODETEXT_U32, 8]));
        assert!(!all_formats_restorable_plain_text(&[
            CF_UNICODETEXT_U32,
            15
        ]));
        assert!(!all_formats_restorable_plain_text(&[
            CF_UNICODETEXT_U32,
            0xC099
        ]));
    }

    #[test]
    fn post_copy_validator_rejects_foreign_owner_and_non_plain_text_formats() {
        let plain = [CF_UNICODETEXT_U32, CF_TEXT_U32, CF_LOCALE_U32];
        // Same foreground HWND + plain text -> allowed.
        assert_eq!(
            validate_post_copy_clipboard(0x1000, 42, 0x1000, 42, &plain),
            PostCopyCheck::Allow
        );
        // Same process (e.g. hidden message window owned by target app) + plain text -> allowed.
        assert_eq!(
            validate_post_copy_clipboard(0x1000, 42, 0x2000, 42, &plain),
            PostCopyCheck::Allow
        );
        // Null clipboard owner + plain text -> allowed.
        assert_eq!(
            validate_post_copy_clipboard(0x1000, 42, 0, 0, &plain),
            PostCopyCheck::Allow
        );
        // Different HWND belonging to a DIFFERENT process -> rejected as foreign!
        assert_eq!(
            validate_post_copy_clipboard(0x1000, 42, 0x3000, 99, &plain),
            PostCopyCheck::ForeignOwner
        );
        // Different HWND with unknown PID -> rejected as foreign!
        assert_eq!(
            validate_post_copy_clipboard(0x1000, 42, 0x3000, 0, &plain),
            PostCopyCheck::ForeignOwner
        );
        // Same process or null owner, but rich/binary formats (HTML/image) -> rejected!
        assert_eq!(
            validate_post_copy_clipboard(0x1000, 42, 0x1000, 42, &[CF_UNICODETEXT_U32, 0xC099]),
            PostCopyCheck::NonPlainTextFormats
        );
        assert_eq!(
            validate_post_copy_clipboard(0x1000, 42, 0, 0, &[CF_UNICODETEXT_U32, 8]),
            PostCopyCheck::NonPlainTextFormats
        );
    }
}
