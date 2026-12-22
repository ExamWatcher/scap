//! Cross Platform, Performant and High Quality screen recordings

pub mod capturer;
pub mod frame;
mod targets;
mod utils;

// Helper Methods
pub use targets::{Display, Target};
// `Window` is only nameable by callers through `Target::Window(..)` today, but
// `Window::portal_window()` is the documented way to request window capture on
// Wayland, so it has to be reachable.
pub use targets::Window;
#[cfg(target_os = "linux")]
pub use targets::{LinuxBackend, LinuxEnumeration, enumeration};
pub use targets::{get_all_targets, get_display_targets, get_main_display};
pub use utils::has_permission;
pub use utils::is_supported;
pub use utils::request_permission;

#[cfg(target_os = "macos")]
pub mod engine {
    pub use crate::capturer::engine::mac;
}
