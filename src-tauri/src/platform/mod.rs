//! OS integration layer.
//! Everything OS-specific lives below this module; the rest of the app only uses these public APIs.
//! macOS, Windows and Linux are implemented; other OSes get compiling stubs (cfg-gated).

pub mod bar;
pub mod context;
mod gesture;
pub mod hotkey;
pub mod icons;
pub mod insert;
#[cfg(target_os = "linux")]
pub(crate) mod linux;
#[cfg(target_os = "macos")]
mod mac;
pub mod media;
pub mod permissions;
#[cfg(windows)]
pub(crate) mod win;

pub use context::AppContext;
