//! Linux target discovery.
//!
//! Linux has two unrelated capture stacks and which one applies depends on the
//! session, so every enumerated target records the backend that can actually
//! capture it (see [`super::LinuxBackend`]) instead of leaving the engine to
//! sniff environment variables later.
//!
//! - **X11** ([`LinuxBackend::X11`]): `x11rb` talks to the X server directly, so
//!   windows and monitors can be enumerated without asking anybody, and one
//!   specific window can be captured. This covers Xorg sessions, and XWayland
//!   windows from X11 clients.
//! - **Wayland** ([`LinuxBackend::Portal`]): a Wayland client cannot enumerate
//!   other toplevels, learn their titles, or read their pixels without the
//!   compositor's consent. That is the security model, not a missing feature, so
//!   the portal is the only supported path: it shows its own picker on
//!   [`crate::capturer::Capturer::build`] and hands back an opaque PipeWire
//!   stream of the window the user chose.
//!
//! Consequently `get_all_targets()` is legitimately empty on a Wayland session,
//! and "capture a window on Wayland" means asking the portal for a window
//! (`Options::target` set to any `Target::Window`, whose `backend` is `Portal`).

use super::{Display, LinuxBackend, LinuxEnumeration, Target};

mod wayland;
mod x11;

/// Whether this process runs under a Wayland compositor.
pub(crate) fn is_wayland_session() -> bool {
    names_a_display(std::env::var_os("WAYLAND_DISPLAY"))
}

/// Whether a usable X11 display is reachable.
pub(crate) fn is_x11_session() -> bool {
    names_a_display(std::env::var_os("DISPLAY")) && x11::is_available()
}

/// A display variable counts only when it is set to something: an empty one names no server.
fn names_a_display(value: Option<std::ffi::OsString>) -> bool {
    value.is_some_and(|value| !value.is_empty())
}

/// Backend to use when the caller named no target.
///
/// Wayland wins when both are set: that is an XWayland session, where `DISPLAY`
/// exists only for legacy clients and the X server sees a partial view of the
/// desktop. Preferring X11 there would quietly capture the wrong thing.
pub(crate) fn default_backend() -> LinuxBackend {
    backend_for(is_wayland_session(), is_x11_session)
}

/// [`default_backend`]'s rule; the X11 probe runs only when Wayland did not already decide.
fn backend_for(wayland: bool, x11: impl FnOnce() -> bool) -> LinuxBackend {
    if wayland || !x11() {
        LinuxBackend::Portal
    } else {
        LinuxBackend::X11
    }
}

/// Which enumeration mechanism this session offers.
///
/// A Wayland toplevel protocol wins over X11 because it is the only way to see
/// Wayland-native windows; X11 clients remain listable either way (see
/// [`get_all_targets`]).
pub fn enumeration() -> LinuxEnumeration {
    match wayland::protocol() {
        Some(wayland::Protocol::ForeignToplevelList) => LinuxEnumeration::ForeignToplevelList,
        Some(wayland::Protocol::WlrToplevel) => LinuxEnumeration::WlrForeignToplevel,
        None if is_x11_session() => LinuxEnumeration::X11Only,
        None => LinuxEnumeration::PortalOnly,
    }
}

/// Lists capturable windows and monitors.
///
/// Empty is a valid, expected answer: no X11 server, no Wayland toplevel
/// protocol, an X server that refuses the connection, or a compositor that
/// simply hides its windows. Callers must treat "no targets" as a state, not an
/// error, and can ask [`enumeration`] which case they are in.
///
/// On a Wayland session with XWayland the result mixes both kinds, so read each
/// target's `backend`: X11 entries are capturable by id, Wayland entries are
/// metadata only and are captured by the portal picker.
pub fn get_all_targets() -> Vec<Target> {
    let mut targets = Vec::new();

    if is_x11_session() {
        targets.extend(x11::get_all_targets());
    }
    if is_wayland_session() {
        // Wayland-native windows. Empty unless the compositor advertises a
        // toplevel protocol, so this is best-effort by definition.
        targets.extend(wayland::get_all_targets());
    }

    targets
}

/// The primary display, when the session can be enumerated at all.
pub fn get_main_display() -> Option<Display> {
    if is_wayland_session() && !is_x11_session() {
        return None;
    }
    x11::get_main_display()
}

/// Physical pixel size of `target`.
///
/// `(0, 0)` means "not knowable": a portal target (the size is whatever the
/// composed stream delivers) or a window that vanished. Callers guard on `0` in
/// the crop math instead of treating it as a real size.
pub fn get_target_dimensions(target: &Target) -> (u64, u64) {
    match target {
        Target::Window(window) if window.backend == LinuxBackend::X11 => {
            x11::window_dimensions(window.raw_handle).unwrap_or((0, 0))
        }
        Target::Display(display) if display.backend == LinuxBackend::X11 => {
            x11::monitor_dimensions(display.raw_handle).unwrap_or((0, 0))
        }
        _ => (0, 0),
    }
}

/// Physical-pixels-per-point scale.
///
/// The portal hands over an already-scaled stream and X11 reports geometry in
/// physical pixels, so there is nothing to infer; `1.0` is also the safe
/// direction because it never upscales the output.
#[allow(unused_variables)]
pub fn get_scale_factor(target: &Target) -> f64 {
    1.0
}

#[cfg(test)]
mod session_tests {
    use super::*;

    #[test]
    fn an_empty_display_variable_names_no_server() {
        assert!(!names_a_display(None));
        assert!(!names_a_display(Some("".into())));
        assert!(names_a_display(Some("wayland-0".into())));
    }

    #[test]
    fn wayland_wins_and_x11_is_chosen_only_when_it_is_alone_and_reachable() {
        assert_eq!(backend_for(true, || true), LinuxBackend::Portal, "XWayland");
        assert_eq!(backend_for(true, || false), LinuxBackend::Portal);
        assert_eq!(backend_for(false, || true), LinuxBackend::X11);
        assert_eq!(
            backend_for(false, || false),
            LinuxBackend::Portal,
            "headless"
        );
    }
}
