//! Mute other audio while dictating.

/// Restores the previous output mute state when dropped.
pub struct MuteGuard {
    state: imp::Muted,
}

impl Drop for MuteGuard {
    fn drop(&mut self) {
        imp::restore(&self.state);
    }
}

/// Mute the default output device (only if it is not already muted). Returns None if nothing was changed.
///
/// Uses the device's mute switch when it has one; otherwise sets the virtual main volume to 0.
/// The guard restores exactly what it changed (and only if nobody else changed it in the meantime).
pub fn mute_system_output() -> Option<MuteGuard> {
    imp::mute().map(|state| MuteGuard { state })
}

#[cfg_attr(target_os = "macos", path = "media_mac.rs")]
#[cfg_attr(windows, path = "media_win.rs")]
#[cfg_attr(target_os = "linux", path = "media_linux.rs")]
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
mod imp;

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
mod imp {
    pub struct Muted;

    pub fn mute() -> Option<Muted> {
        None
    }
    pub fn restore(_state: &Muted) {}
}

#[cfg(all(test, target_os = "macos"))]
mod live_tests {
    /// Briefly mutes the real output device: run with `--ignored`.
    #[test]
    #[ignore = "changes the real system volume/mute for a moment"]
    fn mute_and_restore() {
        let before = super::imp::mute();
        eprintln!("mute applied: {}", before.is_some());
        if let Some(state) = before {
            std::thread::sleep(std::time::Duration::from_millis(300));
            super::imp::restore(&state);
            // a second mute must work again after restoring
            let again = super::imp::mute().expect("mutable again");
            super::imp::restore(&again);
        }
    }
}
