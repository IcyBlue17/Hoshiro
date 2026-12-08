//! Captures context about where the user is typing.

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct AppContext {
    pub app_name: Option<String>,
    pub bundle_id: Option<String>,
    pub window_title: Option<String>,
    /// Browser URL when cheaply available (optional).
    pub url: Option<String>,
    /// Currently selected text in the focused element (via Accessibility).
    pub selected_text: Option<String>,
    /// Some(true) if the focused element is an editable text input, Some(false) if we are confident
    /// nothing editable is focused, None if unknown (AX not supported by the app).
    pub focused_editable: Option<bool>,
    /// Up to ~1500 chars of text around the caret in the focused field (for style/context), if available.
    pub surrounding_text: Option<String>,
    /// Pid of the frontmost app (used later to verify focus didn't change before pasting).
    pub pid: Option<i32>,
}

/// Fast (< ~50 ms) snapshot of the frontmost app and focused element.
/// `want_selection`: also read selected text (via AX / UI Automation; falls back to a Cmd+C / Ctrl+C round-trip that restores the
/// clipboard, only when `allow_copy_fallback` is true — that fallback can add up to ~200 ms, so call this
/// from a worker thread, never from the hotkey callback).
pub fn capture(want_selection: bool, allow_copy_fallback: bool) -> AppContext {
    imp::capture(want_selection, allow_copy_fallback)
}

/// Read the current value of the focused text element (for auto-dictionary learning), if available.
pub fn focused_text_value() -> Option<String> {
    imp::focused_text_value()
}

/// Pure helper: up to `max_chars` UTF-16 units around `caret` (a UTF-16 offset), with a bias towards the text before the caret.
/// Never splits surrogate pairs.
#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
pub(crate) fn window_around(text: &str, caret_utf16: usize, max_chars: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() <= max_chars {
        return text.to_string();
    }
    let caret = caret_utf16.min(units.len());
    let mut start = caret.saturating_sub(max_chars * 2 / 3);
    let mut end = start + max_chars;
    if end > units.len() {
        end = units.len();
        start = end - max_chars;
    }
    // do not start on a low surrogate or end after a lone high surrogate
    if start < units.len() && (0xDC00..0xE000).contains(&units[start]) {
        start += 1;
    }
    if end > start && (0xD800..0xDC00).contains(&units[end - 1]) {
        end -= 1;
    }
    String::from_utf16_lossy(&units[start..end])
}

#[cfg_attr(target_os = "macos", path = "context_mac.rs")]
#[cfg_attr(windows, path = "context_win.rs")]
#[cfg_attr(target_os = "linux", path = "context_linux.rs")]
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
mod imp;

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
mod imp {
    use super::AppContext;

    pub fn capture(_want_selection: bool, _allow_copy_fallback: bool) -> AppContext {
        AppContext::default()
    }
    pub fn focused_text_value() -> Option<String> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::window_around;

    #[test]
    fn short_text_is_untouched() {
        assert_eq!(window_around("hello", 2, 1500), "hello");
    }

    #[test]
    fn window_is_bounded_and_contains_caret_context() {
        let text: String = (0..5000).map(|i| char::from(b'a' + (i % 26) as u8)).collect();
        let w = window_around(&text, 2500, 1500);
        assert_eq!(w.chars().count(), 1500);
        let start = 2500 - 1000;
        assert!(w.starts_with(&text[start..start + 10]));
    }

    #[test]
    fn window_at_edges() {
        let text = "x".repeat(4000);
        assert_eq!(window_around(&text, 0, 1500).len(), 1500);
        assert_eq!(window_around(&text, 4000, 1500).len(), 1500);
        assert_eq!(window_around(&text, usize::MAX, 1500).len(), 1500);
    }

    #[test]
    fn window_never_splits_surrogates() {
        let text = "😀".repeat(2000); // 4000 UTF-16 units
        for caret in [0usize, 1, 999, 1000, 1001, 3999] {
            let w = window_around(&text, caret, 1501);
            assert!(!w.contains('\u{FFFD}'), "caret {caret}");
            assert!(w.chars().all(|c| c == '😀'));
        }
    }
}
