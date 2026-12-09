#[cfg(target_os = "macos")]
mod mac;

#[cfg(target_os = "windows")]
mod win;

#[cfg(target_os = "linux")]
mod linux;

// NOTE: there used to be `unsafe impl Send for Window {}` / `for Display {}` here
// under `cfg(windows)`. Both types only hold `u32`/`String`/`isize` on Windows, so
// they are `Send + Sync` automatically; the hand-written impls were a hazard: they
// would have silently kept the types crossable across threads after a future
// non-`Send` field was added. The guarantee is now pinned by the compile-time
// assertion in `tests::targets_are_send_sync` below.

/// A single capturable window.
///
/// What `id` and `raw_handle` hold differs per platform (only the host cfg is
/// compile-verified; the other two are written from the platform code in
/// `win/` and `mac/`):
///
/// - Windows: `id` is the `HWND` truncated to `u32`, `raw_handle` is the full
///   `HWND` as `isize` (fed back into `Window::from_raw_hwnd` at capture time).
/// - macOS: both are the `CGWindowID`; `raw_handle` is what ScreenCaptureKit is
///   asked for.
/// - Linux: never produced — [`get_all_targets`] is empty there (the portal
///   picker hands back pixels, not a handle).
///
/// Both values are only meaningful for the lifetime of one enumeration: the OS
/// recycles window ids, so a `Target` kept across a close/re-open can address a
/// different window. Re-enumerate instead of caching targets indefinitely.
/// How a Linux target is captured.
///
/// Linux has two unrelated capture stacks. Picking one is not an implementation
/// detail the caller should have to reason about, so each enumerated
/// [`Window`]/[`Display`] records the backend that can actually capture it and
/// the engine dispatches on that instead of sniffing environment variables at
/// capture time.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum LinuxBackend {
    /// XDG desktop portal + PipeWire. The only option on Wayland, where the
    /// compositor never reveals window contents or addresses: the portal shows
    /// its picker and hands back an opaque stream.
    ///
    /// Because a portal target names no window, requesting *window* capture there
    /// is expressed with [`Window::portal_window`] as `Options::target`, which
    /// asks the portal picker to list windows instead of screens.
    #[default]
    Portal,
    /// Native X11/XCB: Xorg, or XWayland windows from another X11 client.
    X11,
}

/// Which enumeration mechanism this Linux session offers.
///
/// Wayland exposes no portable way to list other applications' windows: a client
/// only sees toplevels if the compositor advertises a protocol that exposes them,
/// and many do not (KWin, at the time of writing, advertises neither of the two
/// supported ones). This type makes that distinction visible instead of letting
/// an empty [`get_all_targets`] be misread as "the user has no windows".
///
/// Enumeration and capture are independent: capture always works through the
/// portal picker, whatever this reports.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinuxEnumeration {
    /// `ext-foreign-toplevel-list-v1` (standardised). Window metadata is
    /// available; capture still goes through the portal picker.
    ForeignToplevelList,
    /// `zwlr-foreign-toplevel-management-v1` (wlroots: sway, Hyprland, niri,
    /// labwc, ...). Same capture caveat as [`LinuxEnumeration::ForeignToplevelList`].
    WlrForeignToplevel,
    /// X11 only: windows and monitors, each capturable natively by id.
    X11Only,
    /// Nothing is enumerable. Capture is still possible, but only by letting the
    /// portal picker choose: set `Options::target` to `None`, or to a
    /// [`Window::portal_window`], and the user decides what is captured.
    PortalOnly,
}

#[derive(Debug, Clone)]
pub struct Window {
    pub id: u32,
    pub title: String,

    /// Raw HWND as `isize` — no `windows` crate needed. Converted at the
    /// single use site (`engine::win`) via `from_raw_hwnd`.
    #[cfg(target_os = "windows")]
    pub raw_handle: isize,

    #[cfg(target_os = "macos")]
    pub raw_handle: cidre::cg::WindowId,

    /// Linux: the X11 window id (`XID`) when [`Window::backend`] is
    /// [`LinuxBackend::X11`]. `0` for portal targets, which name no window —
    /// the portal picker decides what gets captured.
    #[cfg(target_os = "linux")]
    pub raw_handle: u32,

    /// Linux: which capture stack can capture this window.
    #[cfg(target_os = "linux")]
    pub backend: LinuxBackend,
}

#[cfg(target_os = "linux")]
impl Window {
    /// Target that means "capture a window, let the portal picker choose it".
    ///
    /// Wayland gives a client no way to name another application's window, so
    /// window capture there is necessarily a user choice made in the portal's
    /// own picker. Pass this as `Options::target` to make the picker offer
    /// *windows* instead of screens:
    ///
    /// ```no_run
    /// # #[cfg(target_os = "linux")] {
    /// use scap::capturer::{Capturer, Options};
    /// use scap::Target;
    ///
    /// let options = Options {
    ///     target: Some(Target::Window(scap::Window::portal_window())),
    ///     ..Default::default()
    /// };
    /// // Blocks while the portal picker is on screen; `Err` if it is cancelled.
    /// let capturer = Capturer::build(options)?;
    /// # }
    /// # Ok::<(), scap::capturer::CapturerBuildError>(())
    /// ```
    ///
    /// The returned window has `raw_handle == 0` and the [`LinuxBackend::Portal`]
    /// backend, so it can never be mistaken for an addressable X11 window.
    pub fn portal_window() -> Window {
        Window {
            id: 0,
            title: String::new(),
            raw_handle: 0,
            backend: LinuxBackend::Portal,
        }
    }
}

/// A single capturable display (monitor).
///
/// What `id` and `raw_handle` hold differs per platform:
///
/// - Windows: `id` is the `HMONITOR` truncated to `u32`, `raw_handle` is the
///   full `HMONITOR` as `isize` (fed back into `Monitor::from_raw_hmonitor`).
/// - macOS: both are the `CGDirectDisplayID`.
/// - Linux (`X11`): `id` is the RandR monitor name atom, `raw_handle` the same
///   atom (the capture backend re-resolves the monitor rect from it); `0` as a
///   handle means "the whole root window".
/// - Linux (`Portal`): not produced — the picker chooses, and a portal target
///   carries `raw_handle == 0`.
///
/// As with [`Window`], the values are stable only for one enumeration — display
/// ids are reassigned when monitors are plugged in, rotated or rearranged.
#[derive(Debug, Clone)]
pub struct Display {
    pub id: u32,
    pub title: String,

    /// Raw HMONITOR as `isize` — no `windows` crate needed. Converted at the
    /// single use site (`engine::win`) via `from_raw_hmonitor`.
    ///
    /// A `raw_handle` of `0` is the "enumeration unavailable" stub produced by
    /// [`get_main_display`]; it is not a valid handle and cannot be captured.
    #[cfg(target_os = "windows")]
    pub raw_handle: isize,

    #[cfg(target_os = "macos")]
    pub raw_handle: cidre::cg::DirectDisplayId,

    /// Linux: the RandR monitor id when [`Display::backend`] is
    /// [`LinuxBackend::X11`], `0` for portal targets.
    #[cfg(target_os = "linux")]
    pub raw_handle: u32,

    /// Linux: which capture stack can capture this display.
    #[cfg(target_os = "linux")]
    pub backend: LinuxBackend,
}

/// An item the user can pick to capture.
///
/// Carries no pixel format or stream state — see [`Window`]/[`Display`] for the
/// per-platform meaning of `id`/`raw_handle` and their lifetime caveat.
#[derive(Debug, Clone)]
pub enum Target {
    Window(Window),
    Display(Display),
}

/// Backend to use when the caller named no target (Linux only; the other
/// platforms have exactly one capture stack).
#[cfg(target_os = "linux")]
pub(crate) fn default_backend() -> LinuxBackend {
    linux::default_backend()
}

/// Reports which enumeration mechanism is available on this Linux session.
///
/// Check this before concluding that [`get_all_targets`] returning an empty list
/// means "there are no windows": [`LinuxEnumeration::PortalOnly`] means the
/// compositor exposes no toplevel protocol, so the portal picker is the only way
/// to choose a source. Capture itself is unaffected.
#[cfg(target_os = "linux")]
pub fn enumeration() -> LinuxEnumeration {
    linux::enumeration()
}

/// Returns only capturable displays, without enumerating top-level windows.
///
/// Avoids scanning every open window's title on every capture tick when callers
/// only record screens.
pub fn get_display_targets() -> Vec<Display> {
    #[cfg(target_os = "macos")]
    return mac::get_display_targets();

    #[cfg(target_os = "windows")]
    return win::get_display_targets();

    #[cfg(target_os = "linux")]
    return linux::get_all_targets()
        .into_iter()
        .filter_map(|target| match target {
            Target::Display(display) => Some(display),
            Target::Window(_) => None,
        })
        .collect();
}

/// Returns a list of targets that can be captured.
///
/// Empty is a valid answer on every platform (no permission yet, headless
/// session, or a Wayland session whose compositor exposes no toplevel protocol
/// — see [`enumeration`]), so callers must treat "no targets" as a state, not an
/// error. On Linux the list can mix X11 targets (capturable by id) with Wayland
/// toplevels (metadata only; capture goes through the portal picker), so read
/// each target's `backend` instead of assuming one stack.
pub fn get_all_targets() -> Vec<Target> {
    #[cfg(target_os = "macos")]
    return mac::get_all_targets();

    #[cfg(target_os = "windows")]
    return win::get_all_targets();

    #[cfg(target_os = "linux")]
    return linux::get_all_targets();
}

/// Physical-pixels-per-point scale for `target`, used to size the output frame.
///
/// Only the Windows/macOS engines consume this: X11 reports geometry in physical
/// pixels and the portal stream arrives pre-scaled, so on Linux the answer is a
/// constant that nothing needs to call.
#[cfg_attr(target_os = "linux", allow(dead_code))]
#[allow(unused_variables)]
pub fn get_scale_factor(target: &Target) -> f64 {
    #[cfg(target_os = "macos")]
    return mac::get_scale_factor(target);

    #[cfg(target_os = "windows")]
    return win::get_scale_factor(target);

    // The portal delivers an already-scaled stream, and X11 reports geometry in
    // physical pixels, so 1.0 is both correct here and the safe direction (it
    // never upscales).
    #[cfg(target_os = "linux")]
    return linux::get_scale_factor(target);
}

/// Returns the OS's primary display.
///
/// # Panics
///
/// Never on Windows or macOS: both fall back to another monitor or to a
/// clearly-labelled stub `Display` (whose `raw_handle` is `0` and therefore
/// cannot be captured).
///
/// On Linux this only panics when X11 enumeration is unavailable, i.e. on a
/// Wayland session: there the compositor reveals no displays until the portal
/// picker runs, so capture with `target: None` instead.
pub fn get_main_display() -> Display {
    #[cfg(target_os = "macos")]
    return mac::get_main_display();

    #[cfg(target_os = "windows")]
    return win::get_main_display();

    #[cfg(target_os = "linux")]
    match linux::get_main_display() {
        Some(display) => display,
        None => panic!(
            "no X11 display to enumerate (Wayland session?); call Capturer::build with \
             target: None and let the portal picker choose a screen"
        ),
    }
}

/// Same as [`get_main_display`] but reports absence instead of panicking.
///
/// Linux only: the X11 dispatch needs a fallback (capture the root window) when
/// no primary monitor can be resolved, where the public function deliberately
/// panics with caller-facing guidance. Windows and macOS always synthesize a
/// `Display`, so they have nothing to report absence about.
#[cfg(target_os = "linux")]
pub(crate) fn try_get_main_display() -> Option<Display> {
    linux::get_main_display()
}

/// Physical pixel size of `target` as the OS reports it.
///
/// Returns `(0, 0)` when the size is unreadable (stub `Display` from
/// [`get_main_display`], a window/monitor that vanished between enumeration and
/// capture, or a portal target, whose size is whatever the `PipeWire` stream
/// provides). Callers guard on `0` in the crop math, so this is a "no size"
/// signal — not a usable size.
///
/// Consumed by the Windows/macOS engines' crop math. On Linux a portal target has
/// no queryable size (the stream decides) and the X11 backend reads geometry from
/// the server directly, so this is API-shape-only there.
#[cfg_attr(target_os = "linux", allow(dead_code))]
#[allow(unused_variables)]
pub fn get_target_dimensions(target: &Target) -> (u64, u64) {
    #[cfg(target_os = "macos")]
    return mac::get_target_dimensions(target);

    #[cfg(target_os = "windows")]
    return win::get_target_dimensions(target);

    #[cfg(target_os = "linux")]
    return linux::get_target_dimensions(target);
}

#[cfg(test)]
mod tests {
    use super::{Display, Target, Window};

    /// Compile-time proof that the target types stay `Send + Sync` without any
    /// hand-written `unsafe impl`. If a future field breaks this, the build of
    /// this test fails — which is the point: it must be a compile error, not a
    /// silently wrong `unsafe` promise.
    #[test]
    fn targets_are_send_sync() {
        fn assert<T: Send + Sync>() {}
        assert::<Target>();
        assert::<Window>();
        assert::<Display>();
    }

    /// Enumeration must never panic, whatever the session looks like: no X11
    /// display, no window manager, an X server that refuses the connection, or
    /// a Wayland session where the answer is legitimately empty. An empty list
    /// is a state, not an error.
    #[cfg(target_os = "linux")]
    #[test]
    fn enumeration_never_panics_on_linux() {
        let targets = super::get_all_targets();
        for target in &targets {
            // Whatever we hand out must at least be self-consistent: a target
            // that claims the X11 backend must name a real handle.
            let (backend, handle) = match target {
                Target::Window(w) => (w.backend, w.raw_handle),
                Target::Display(d) => (d.backend, d.raw_handle),
            };
            if backend == super::LinuxBackend::X11 {
                assert_ne!(handle, 0, "X11 target with a null handle: {target:?}");
            }
        }
    }
}
