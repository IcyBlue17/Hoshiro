//! Application icons for the usage page.

/// PNG of the app's icon (square, `px` pixels), or None if the app isn't installed.
/// `bundle_id` is the macOS bundle id, on Windows the executable name (`code.exe`), on Linux the lowercased
/// WM_CLASS (`code`).
pub fn app_icon_png(bundle_id: &str, px: u32) -> Option<Vec<u8>> {
    imp::app_icon_png(bundle_id, px)
}

#[cfg_attr(target_os = "macos", path = "icons_mac.rs")]
#[cfg_attr(windows, path = "icons_win.rs")]
#[cfg_attr(target_os = "linux", path = "icons_linux.rs")]
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
mod imp;

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
mod imp {
    pub fn app_icon_png(_bundle_id: &str, _px: u32) -> Option<Vec<u8>> {
        None
    }
}
