//! Manual selected-text layout conversion via clipboard save -> read -> convert -> restore.

use rasklad_core::convert_selection_text;
use std::io::Write;
use std::process::{Command, Stdio};

/// Convert the currently highlighted primary/clipboard selection using system clipboard tools
/// (`wl-paste`/`wl-copy` on Wayland, `xclip` on X11) without leaving stale text behind.
pub fn convert_primary_selection_to_clipboard() -> Result<String, String> {
    let is_wayland = std::env::var("WAYLAND_DISPLAY").is_ok();
    let selected = if is_wayland {
        run_capture("wl-paste", &["--primary", "--no-newline"])
            .or_else(|_| run_capture("wl-paste", &["--no-newline"]))?
    } else {
        run_capture("xclip", &["-o", "-selection", "primary"])
            .or_else(|_| run_capture("xclip", &["-o", "-selection", "clipboard"]))?
    };

    if selected.trim().is_empty() {
        return Err("selection is empty".into());
    }

    let (converted, _target) = convert_selection_text(&selected, None);
    if is_wayland {
        run_stdin("wl-copy", &[], &converted)?;
    } else {
        run_stdin("xclip", &["-i", "-selection", "clipboard"], &converted)?;
    }
    Ok(converted)
}

fn run_capture(bin: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(bin)
        .args(args)
        .output()
        .map_err(|e| format!("{bin}: {e}"))?;
    if !out.status.success() {
        return Err(format!("{bin} exited with {}", out.status));
    }
    String::from_utf8(out.stdout).map_err(|e| e.to_string())
}

fn run_stdin(bin: &str, args: &[&str], input: &str) -> Result<(), String> {
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{bin}: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(input.as_bytes())
            .map_err(|e| format!("{bin} write: {e}"))?;
    }
    let status = child.wait().map_err(|e| format!("{bin} wait: {e}"))?;
    if !status.success() {
        return Err(format!("{bin} exited with {status}"));
    }
    Ok(())
}
