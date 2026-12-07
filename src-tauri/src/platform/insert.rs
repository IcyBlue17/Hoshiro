//! Text insertion & clipboard.

/// Insert `text` at the caret of the frontmost app.
/// Linux: X11 clipboard + Ctrl+V typed on a uinput virtual keyboard (see `insert_linux.rs`).
/// Windows: same scheme with the Win32 clipboard (every format snapshotted, the text flagged so clipboard
/// history / cloud clipboard / clipboard managers skip it) and a synthetic Ctrl+V.
/// macOS: snapshot the general pasteboard (all items/types), write text (flagged transient so clipboard managers
/// ignore it), post Cmd+V via CGEvent, then restore the original pasteboard ~450 ms later (on a background thread)
/// unless the user copied something in the meantime.
///
/// Blocks for roughly 20-60 ms (pasteboard snapshot + key events); call from a blocking-friendly thread,
/// never from inside the hotkey callback.
pub fn insert_text(text: &str) -> anyhow::Result<()> {
    imp::insert_text(text)
}

/// Replace the current selection with `text` (same mechanism as insert — paste replaces selection).
pub fn replace_selection(text: &str) -> anyhow::Result<()> {
    insert_text(text)
}

/// Put text on the clipboard permanently (user-initiated copy).
pub fn copy_to_clipboard(text: &str) -> anyhow::Result<()> {
    imp::copy_to_clipboard(text)
}

#[cfg(target_os = "macos")]
pub(crate) use imp::{keycode_for_char, restore_snapshot, snapshot_pasteboard};
#[cfg(any(windows, target_os = "linux"))]
pub(crate) use imp::copy_selection_via_ctrl_c;

#[cfg_attr(target_os = "macos", path = "insert_mac.rs")]
#[cfg_attr(windows, path = "insert_win.rs")]
#[cfg_attr(target_os = "linux", path = "insert_linux.rs")]
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
mod imp;

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
mod imp {
    pub fn insert_text(_text: &str) -> anyhow::Result<()> {
        anyhow::bail!("insert_text is not implemented on this OS")
    }
    pub fn copy_to_clipboard(_text: &str) -> anyhow::Result<()> {
        anyhow::bail!("copy_to_clipboard is not implemented on this OS")
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::imp::*;
    use objc2_app_kit::NSPasteboard;
    use objc2_foundation::NSString;

    /// Touches the real clipboard (and restores it): run with `--ignored`.
    #[test]
    #[ignore = "touches the real clipboard"]
    fn snapshot_write_restore_roundtrip() {
        let pb = NSPasteboard::generalPasteboard();
        let ty = NSString::from_str("public.utf8-plain-text");
        let original = "hoshiro-test-original";
        super::copy_to_clipboard(original).unwrap();
        let snap = snapshot_pasteboard(&pb);

        super::copy_to_clipboard("something else").unwrap();
        assert_eq!(pb.stringForType(&ty).unwrap().to_string(), "something else");

        restore_snapshot(&pb, &snap);
        assert_eq!(pb.stringForType(&ty).unwrap().to_string(), original);
    }

    #[test]
    fn keycode_lookup_has_sane_fallback() {
        let v = keycode_for_char('v');
        let c = keycode_for_char('c');
        assert!(v < 128 && c < 128 && v != c);
    }
}
