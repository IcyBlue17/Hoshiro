//! Global hotkey engine (macOS: CGEventTap, see `hotkey_mac.rs`; Windows: low-level keyboard/mouse hooks, see `hotkey_win.rs`;
//! Linux: evdev, see `hotkey_linux.rs`).
//!
//! Turns raw key events into high-level `HotkeyAction`s using Typeless semantics.
//! Runs its own thread with a CFRunLoop. Must be cheap: never block inside the tap callback.
//!
//! Layout: `gesture.rs` holds the pure, unit-tested state machine; the `hotkey_*.rs` drivers wire it to the OS.
//! tap thread (callback: normalize event -> machine -> swallow?) --channel--> worker thread (timers + `on_action`).

use crate::types::{Mode, ShortcutBindings};
use std::sync::Arc;

pub use super::gesture::{
    canonical_combo, normalize_binding, parse_binding, CaptureMachine, GestureMachine, KeyEvent, Outcome,
    DOUBLE_PRESS_WINDOW_MS, HOLD_THRESHOLD_MS, OTHER_KEY_WINDOW_MS,
};

/// Phase of the dictation session, written by the controller, read by the engine to interpret keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionPhase {
    Idle,
    /// Recording while the dictation key is held (push-to-talk).
    RecordingPtt,
    /// Recording in hands-free / toggle mode (translation & ask are always locked).
    RecordingLocked,
    /// Audio captured, waiting for ASR/LLM.
    Processing,
}

#[derive(Clone, Debug, PartialEq)]
pub enum HotkeyAction {
    /// Begin recording. `locked=false` => push-to-talk (release finishes).
    Start { mode: Mode, locked: bool },
    /// Active recording switches to another mode and becomes locked (e.g. Fn held, then Space => Ask).
    SwitchMode { mode: Mode },
    /// Double-press detected: current push-to-talk recording becomes hands-free.
    Lock,
    /// Stop recording and process.
    Finish,
    /// Discard without trace (dictation key used as a modifier for another key, e.g. Fn+Arrow).
    CancelSilently,
    /// Single short tap (< hold threshold, no second tap): discard and show a hint.
    TapTooShort,
    /// Esc while recording/processing: cancel with "undo" alert.
    Cancel,
    /// Paste last transcript shortcut.
    PasteLast,
}

pub type ActionCallback = Arc<dyn Fn(HotkeyAction) + Send + Sync>;
pub type PhaseReader = Arc<dyn Fn() -> SessionPhase + Send + Sync>;
/// (keys, done) — e.g. ("Fn+LeftShift", false) while held, then (final, true) on release.
pub type CaptureCallback = Arc<dyn Fn(String, bool) + Send + Sync>;

pub struct HotkeyEngine {
    #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
    inner: driver::Driver,
    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    inner: (),
}

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
impl HotkeyEngine {
    /// Install the global event tap and start delivering actions to `on_action`.
    /// Returns Err if the tap could not be created (missing Accessibility / Input Monitoring permission);
    /// the caller retries later (e.g. after permissions are granted).
    ///
    /// `phase` is called on the tap thread for every key event, so it must be a cheap non-blocking read.
    /// `on_action` is invoked on a dedicated worker thread (never inside the tap callback), in order.
    pub fn start(bindings: ShortcutBindings, phase: PhaseReader, on_action: ActionCallback) -> anyhow::Result<Self> {
        Ok(Self {
            inner: driver::Driver::start(bindings, phase, on_action)?,
        })
    }

    /// Replace the active bindings (after settings change).
    pub fn update_bindings(&self, bindings: ShortcutBindings) {
        self.inner.update_bindings(bindings);
    }

    /// Enter shortcut-capture mode: hotkeys are suspended, every key combination is reported to `cb`
    /// (and swallowed) until `stop_capture` is called.
    pub fn start_capture(&self, cb: CaptureCallback) {
        self.inner.start_capture(cb);
    }

    pub fn stop_capture(&self) {
        self.inner.stop_capture();
    }

    /// True if the tap is installed and enabled.
    pub fn is_active(&self) -> bool {
        self.inner.is_active()
    }
}

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
impl HotkeyEngine {
    pub fn start(bindings: ShortcutBindings, phase: PhaseReader, on_action: ActionCallback) -> anyhow::Result<Self> {
        let _ = (bindings, phase, on_action);
        anyhow::bail!("global hotkeys are not implemented on this OS")
    }
    pub fn update_bindings(&self, bindings: ShortcutBindings) {
        let _ = bindings;
    }
    pub fn start_capture(&self, cb: CaptureCallback) {
        let _ = cb;
    }
    pub fn stop_capture(&self) {}
    pub fn is_active(&self) -> bool {
        false
    }
}

#[cfg_attr(target_os = "macos", path = "hotkey_mac.rs")]
#[cfg_attr(windows, path = "hotkey_win.rs")]
#[cfg_attr(target_os = "linux", path = "hotkey_linux.rs")]
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
mod driver;
