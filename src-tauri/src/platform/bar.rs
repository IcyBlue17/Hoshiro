//! Floating bar window plumbing (macOS: NSPanel, `bar_mac.rs`; Windows: `bar_win.rs`; Linux: `bar_linux.rs`).
//! The "bar" webview window (label "bar", 560x460, transparent) is created from tauri.conf.json.
//! This module turns it into a non-activating, all-spaces, above-everything panel, positions it at the
//! bottom-center of the screen that contains the mouse / key window, and implements click-through for
//! everything outside the hit rects reported by the bar UI.
//!
//! Lifecycle expected from the controller: `setup` once at startup, then `show` once (the panel is fully
//! transparent and click-through when idle, so it can stay ordered-front forever), `set_hit_rects` whenever the
//! interactive parts of the UI move. `hide` is `orderOut`.

use crate::types::HitRect;
use tauri::AppHandle;

/// Called once at startup. Converts the bar window to a non-activating panel (NSPanel with
/// NSWindowStyleMaskNonactivatingPanel, level above status bar, canJoinAllSpaces + fullScreenAuxiliary),
/// makes it ignore mouse events by default and starts the hit-test poller.
///
/// Safe to call from any thread; the AppKit work happens on the main thread (inline when already there).
pub fn setup(app: &AppHandle) -> anyhow::Result<()> {
    imp::setup(app)
}

/// Show (without activating / stealing focus) and re-position on the active screen.
pub fn show(app: &AppHandle) {
    imp::show(app);
}

/// Hide the panel.
pub fn hide(app: &AppHandle) {
    imp::hide(app);
}

/// Update interactive regions (CSS px relative to the bar window's top-left).
pub fn set_hit_rects(app: &AppHandle, rects: Vec<HitRect>) {
    imp::set_hit_rects(app, rects);
}

/// Pure hit test: is the point (window coordinates, origin top-left) inside any rect (with a small slop)?
#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
pub(crate) fn point_in_rects(x: f64, y: f64, rects: &[HitRect], slop: f64) -> bool {
    rects
        .iter()
        .any(|r| x >= r.x - slop && x <= r.x + r.width + slop && y >= r.y - slop && y <= r.y + r.height + slop)
}

/// Pure placement math in AppKit coordinates (origin bottom-left):
/// bottom-center of `visible` (x, y, w, h) for a window of `win_w` x `win_h`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn bottom_center_origin(visible: (f64, f64, f64, f64), win_w: f64, gap: f64) -> (f64, f64) {
    let (vx, vy, vw, _vh) = visible;
    (vx + (vw - win_w) / 2.0, vy + gap)
}

#[cfg_attr(target_os = "macos", path = "bar_mac.rs")]
#[cfg_attr(windows, path = "bar_win.rs")]
#[cfg_attr(target_os = "linux", path = "bar_linux.rs")]
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
mod imp;

/// Other OSes: no floating panel; the bar window stays a plain webview window.
#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
mod imp {
    use crate::types::HitRect;
    use tauri::AppHandle;

    pub fn setup(_app: &AppHandle) -> anyhow::Result<()> {
        Ok(())
    }
    pub fn show(_app: &AppHandle) {}
    pub fn hide(_app: &AppHandle) {}
    pub fn set_hit_rects(_app: &AppHandle, _rects: Vec<HitRect>) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: f64, y: f64, w: f64, h: f64) -> HitRect {
        HitRect {
            x,
            y,
            width: w,
            height: h,
        }
    }

    #[test]
    fn hit_test() {
        let rects = [r(100.0, 400.0, 120.0, 30.0), r(10.0, 10.0, 50.0, 50.0)];
        assert!(point_in_rects(150.0, 410.0, &rects, 0.0));
        assert!(point_in_rects(30.0, 30.0, &rects, 0.0));
        assert!(!point_in_rects(150.0, 300.0, &rects, 0.0));
        assert!(!point_in_rects(99.5, 410.0, &rects, 0.0));
        assert!(point_in_rects(99.5, 410.0, &rects, 1.0));
        assert!(!point_in_rects(1.0, 1.0, &[], 1.0));
    }

    #[test]
    fn placement() {
        // 1440x900 screen with 25 px menu bar on top and 70 px Dock at the bottom
        let (x, y) = bottom_center_origin((0.0, 70.0, 1440.0, 805.0), 560.0, 0.0);
        assert_eq!((x, y), (440.0, 70.0));
        // secondary display to the left with negative origin
        let (x, y) = bottom_center_origin((-1920.0, 0.0, 1920.0, 1055.0), 560.0, 2.0);
        assert_eq!((x, y), (-1920.0 + 680.0, 2.0));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn panel_has_same_layout_as_window() {
        use objc2::ClassType;
        // The class swap (object_setClass) is only sound if NSPanel adds no instance storage.
        let window = objc2_app_kit::NSWindow::class().instance_size();
        let panel = objc2_app_kit::NSPanel::class().instance_size();
        assert_eq!(window, panel, "NSPanel instance size differs from NSWindow");
        assert!(super::imp::panel_class_for_test().is_some());
    }
}
