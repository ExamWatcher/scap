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
}

/// A single capturable display (monitor).
///
/// What `id` and `raw_handle` hold differs per platform:
///
/// - Windows: `id` is the `HMONITOR` truncated to `u32`, `raw_handle` is the
///   full `HMONITOR` as `isize` (fed back into `Monitor::from_raw_hmonitor`).
/// - macOS: both are the `CGDirectDisplayID`.
/// - Linux: never produced (see [`Window`]); `get_main_display` panics instead.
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

/// Returns a list of targets that can be captured.
///
/// Empty is a valid answer on every platform (no permission yet, headless
/// session, Linux where privacy-by-design forbids silent enumeration), so
/// callers must treat "no targets" as a state, not an error.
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
/// Only the win/mac capture paths consume this, so on Linux it is dead code that
/// we keep for API shape (removing it would churn every cfg arm).
#[cfg_attr(target_os = "linux", allow(dead_code))]
#[allow(unused_variables)]
pub fn get_scale_factor(target: &Target) -> f64 {
    #[cfg(target_os = "macos")]
    return mac::get_scale_factor(target);

    #[cfg(target_os = "windows")]
    return win::get_scale_factor(target);

    // Linux captures a single portal-selected stream whose scale is applied by
    // the compositor before we see it; there is nothing to infer, and 1.0 never
    // upscales (safe direction for the encoder).
    #[cfg(target_os = "linux")]
    return 1.0;
}

/// Returns the OS's primary display.
///
/// # Panics
///
/// Never on Windows or macOS: both fall back to another monitor or to a
/// clearly-labelled stub `Display` (whose `raw_handle` is `0` and therefore
/// cannot be captured).
///
/// It *always* panics on Linux, which has no silent display enumeration. This
/// function is exported from `lib.rs`, so the message is written for the caller
/// rather than for us.
pub fn get_main_display() -> Display {
    #[cfg(target_os = "macos")]
    return mac::get_main_display();

    #[cfg(target_os = "windows")]
    return win::get_main_display();

    #[cfg(target_os = "linux")]
    panic!(
        "Linux has no silent display enumeration; call Capturer::build with target: None and \
         use the portal picker"
    );
}

/// Physical pixel size of `target` as the OS reports it.
///
/// Returns `(0, 0)` when the size is unreadable (stub `Display` from
/// [`get_main_display`], a window/monitor that vanished between enumeration and
/// capture) and on Linux, where the size is whatever the portal-selected
/// `PipeWire` stream provides rather than something we can query. Callers guard
/// on `0` in the crop math, so this is a "no size" signal — not a usable size.
///
/// Like [`get_scale_factor`], this is only consumed by the win/mac engines.
#[cfg_attr(target_os = "linux", allow(dead_code))]
#[allow(unused_variables)]
pub fn get_target_dimensions(target: &Target) -> (u64, u64) {
    #[cfg(target_os = "macos")]
    return mac::get_target_dimensions(target);

    #[cfg(target_os = "windows")]
    return win::get_target_dimensions(target);

    #[cfg(target_os = "linux")]
    return (0, 0);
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

    /// Linux intentionally enumerates nothing: the portal only reveals a screen
    /// after the user picks one, so there is no list to hand out. This pins that
    /// contract so nobody "fixes" it into a panic or a fake entry.
    #[cfg(target_os = "linux")]
    #[test]
    fn get_all_targets_is_empty_on_linux() {
        assert!(super::get_all_targets().is_empty());
    }
}
