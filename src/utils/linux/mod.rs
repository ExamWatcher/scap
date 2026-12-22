use std::ffi::OsString;
use std::path::Path;

/// True when this process can plausibly reach the portal + PipeWire transport.
///
/// Deliberately conservative in one direction only: every ambiguity resolves to
/// `true`. A false negative ("scap claims this machine is unsupported" when it
/// actually works) is a regression for the caller, while a false positive just
/// produces the same confusing build error the user would have seen anyway.
fn transport_present() -> bool {
    transport_present_in(|name| std::env::var_os(name))
}

/// [`transport_present`] over a given environment, so every case is testable.
fn transport_present_in(var: impl Fn(&str) -> Option<OsString>) -> bool {
    let runtime_dir = var("XDG_RUNTIME_DIR");

    // libdbus falls back to `$XDG_RUNTIME_DIR/bus` when the env var is absent, and
    // PipeWire always publishes `pipewire-0` in the same directory.
    let has_runtime_sockets = runtime_dir.as_ref().is_some_and(|dir| {
        let dir = Path::new(dir);
        dir.join("bus").exists() || dir.join("pipewire-0").exists()
    });

    let has_session_bus = var("DBUS_SESSION_BUS_ADDRESS").is_some();
    // X11 autolaunch (`dbus-launch`) also needs a display, so either display
    // variable is enough to keep us from claiming "impossible".
    let has_display = var("WAYLAND_DISPLAY").is_some() || var("DISPLAY").is_some();

    has_session_bus || has_runtime_sockets || has_display || runtime_dir.is_none()
}

/// Reports whether scap can capture on this system.
///
/// Why this shape: the Linux backend (`capturer/engine/linux`) has exactly one
/// path -- the xdg-desktop-portal ScreenCast D-Bus API for authorisation plus
/// PipeWire for the frames. There is no X11/XShm fallback, so "supported" really
/// means "portal and PipeWire are reachable". Proving that requires connecting to
/// the bus, which `Capturer::build` already does and reports through its own
/// error type; duplicating the round trip here would only double the failure
/// surface and make `is_supported` slow.
///
/// So the only `false` is the provable one: no session bus address, no standard
/// runtime-directory bus or PipeWire socket, and no display server. That is a
/// headless box where the portal cannot be reached by any route, and an honest
/// `false` there beats a confusing build error. Everything else returns `true`.
pub fn is_supported() -> bool {
    transport_present()
}

/// Reports whether this process may capture the screen.
///
/// Linux has no per-process screen-capture grant to query. X11 lets any client
/// read any window's pixels; under Wayland a client cannot even enumerate
/// windows or read the screen without the compositor's consent. Authorisation is
/// therefore a deliberate hand-off: scap asks the xdg-desktop-portal and the
/// user's own screen-share picker decides what this process may see, per session
/// and per request. Since that decision does not exist until the request is made,
/// there is nothing to block up front.
pub fn has_permission() -> bool {
    true
}

/// Reports success without prompting.
///
/// There is no permission to request ahead of time on Linux: the authorisation
/// *is* the xdg-desktop-portal picker, which appears on `Capturer::build` when the
/// ScreenCast session is opened (and again on restore-token re-negotiation). An
/// up-front request would either duplicate the picker or lie about a grant the
/// compositor can revoke as soon as the picker closes, so the real prompt is left
/// entirely to the build step.
pub fn request_permission() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An environment holding exactly `vars`.
    fn env(vars: &[(&str, &OsString)]) -> impl Fn(&str) -> Option<OsString> {
        let vars: Vec<(String, OsString)> = vars
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).clone()))
            .collect();
        move |name| {
            vars.iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        }
    }

    #[test]
    fn only_a_runtime_dir_with_no_bus_socket_or_display_is_unsupported() {
        let empty = tempfile_dir();
        let runtime: OsString = empty.as_os_str().to_owned();
        assert!(!transport_present_in(env(&[("XDG_RUNTIME_DIR", &runtime)])));

        let set = OsString::from("x");
        for name in ["DBUS_SESSION_BUS_ADDRESS", "WAYLAND_DISPLAY", "DISPLAY"] {
            assert!(
                transport_present_in(env(&[("XDG_RUNTIME_DIR", &runtime), (name, &set)])),
                "{name}"
            );
        }
        for socket in ["bus", "pipewire-0"] {
            let dir = tempfile_dir();
            std::fs::write(dir.join(socket), b"").expect("writes");
            let runtime: OsString = dir.as_os_str().to_owned();
            assert!(
                transport_present_in(env(&[("XDG_RUNTIME_DIR", &runtime)])),
                "{socket}"
            );
            let _ = std::fs::remove_dir_all(dir);
        }
        let _ = std::fs::remove_dir_all(empty);
    }

    #[test]
    fn an_unknown_runtime_dir_is_given_the_benefit_of_the_doubt() {
        assert!(transport_present_in(env(&[])));
    }

    #[test]
    fn linux_has_no_permission_to_ask_for_ahead_of_the_portal() {
        assert!(has_permission());
        assert!(request_permission());
    }

    /// A fresh empty directory (scap has no `tempfile` dependency).
    fn tempfile_dir() -> std::path::PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "scap-transport-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("creates");
        dir
    }
}
