use super::{Display, Target};
use windows_capture::{monitor::Monitor, window::Window};

/// Enumerates monitors then top-level windows.
///
/// Nothing in here is allowed to panic: this runs inside the caller's target
/// picker, and one odd entry (a monitor whose `DeviceString` is unavailable, a
/// window whose title cannot be read) must not take the picker down with it. A
/// wholesale enumeration failure (no interactive desktop) yields an empty list,
/// which callers already treat as "nothing to pick right now".
pub fn get_all_targets() -> Vec<Target> {
    let mut targets: Vec<Target> = Vec::new();

    // Add displays to targets
    if let Ok(displays) = Monitor::enumerate() {
        targets.extend(displays.into_iter().map(|display| {
            // A missing DeviceString (common for virtual/remote adapters) is not
            // a reason to drop the monitor: the handle is still capturable, so
            // synthesise a label instead of unwrapping.
            let title = display
                .device_name()
                .unwrap_or_else(|_| format!("Display {}", display.as_raw_hmonitor() as usize));

            Target::Display(super::Display {
                id: display.as_raw_hmonitor() as u32,
                title,
                raw_handle: display.as_raw_hmonitor() as isize,
            })
        }));
    }

    // Add windows to targets
    if let Ok(windows) = Window::enumerate() {
        targets.extend(windows.into_iter().filter_map(|window| {
            // An empty title means the window cannot be identified in the picker
            // (out-of-process/elevated windows report none). The macOS path skips
            // these too, so the two platforms behave the same.
            // `to_string()` because `windows-capture` has shipped both `&str` and
            // `String` return types across 2.x patch releases.
            let title = window
                .title()
                .map(|title| title.to_string())
                .unwrap_or_default();
            if title.is_empty() {
                return None;
            }

            Some(Target::Window(super::Window {
                id: window.as_raw_hwnd() as u32,
                title,
                raw_handle: window.as_raw_hwnd() as isize,
            }))
        }));
    }

    targets
}

/// Returns the OS primary monitor, falling back to the first enumerated one.
///
/// `Monitor::primary()` can fail on session-0 / headless setups where the
/// "primary" concept does not exist; the first monitor is then just as good a
/// default. If enumeration itself fails we return a stub instead of panicking,
/// because this is reachable from the public `get_main_display()`.
///
/// # Stub `Display`
///
/// The stub has `raw_handle: 0`, which is not a valid `HMONITOR`:
/// `Monitor::from_raw_hmonitor(0)` cannot be captured, so a caller that gets a
/// `raw_handle == 0` display must surface "no display available" rather than
/// start a capture session.
pub fn get_main_display() -> Display {
    let monitor = Monitor::primary()
        .ok()
        .or_else(|| Monitor::enumerate().ok().and_then(|m| m.into_iter().next()));

    match monitor {
        Some(display) => {
            let raw_handle = display.as_raw_hmonitor();
            Display {
                id: raw_handle as u32,
                title: display
                    .device_name()
                    .unwrap_or_else(|_| "Primary display".to_string()),
                raw_handle: raw_handle as isize,
            }
        }
        // Clearly-labelled stub: `title` says what happened and `id`/`raw_handle`
        // stay at 0 so nothing downstream mistakes it for a real monitor.
        None => Display {
            id: 0,
            title: "Primary display (unavailable)".to_string(),
            raw_handle: 0,
        },
    }
}

/// Scale factor via `windows-capture`'s own monitor size vs reported size.
///
/// Replaces the `GetDpiForMonitor`/`GetDpiForWindow` calls that needed the
/// `windows` crate: physical pixels come from the capture monitor itself,
/// logical size from `get_target_dimensions`. Falls back to 1.0 when either
/// is unreadable — same safe direction as the old `BASE_DPI` fallback (which was
/// a hard-coded `96/96`, i.e. literally 1.0, so the constant is gone).
pub fn get_scale_factor(target: &Target) -> f64 {
    match target {
        Target::Window(_) => {
            // Per-window DPI needs the OS handle; the capture path only uses
            // the scale for the logo-free screenshot sizing, where 1.0 is the
            // safe fallback (no upscaling, encode works on any size).
            1.0
        }
        Target::Display(display) => {
            // `raw_handle == 0` is the get_main_display stub: no monitor to ask.
            if display.raw_handle == 0 {
                return 1.0;
            }

            let monitor = Monitor::from_raw_hmonitor(display.raw_handle as *mut _);
            let (w, h) = get_target_dimensions(target);
            let phys_w = monitor.width().unwrap_or(0);
            let phys_h = monitor.height().unwrap_or(0);
            if w > 0 && h > 0 && phys_w > 0 && phys_h > 0 {
                ((phys_w as f64 / w as f64) + (phys_h as f64 / h as f64)) / 2.0
            } else {
                1.0
            }
        }
    }
}

/// Returns `(0, 0)` when the OS reports no geometry.
///
/// The callers' crop math guards on `0`, so a zero is a "unknown size" signal;
/// panicking here would abort a capture over a monitor that was unplugged
/// between enumeration and build.
pub fn get_target_dimensions(target: &Target) -> (u64, u64) {
    match target {
        Target::Window(window) => {
            // `raw_handle == 0` never came from enumeration, so don't hand a bogus
            // handle to `from_raw_hwnd`.
            if window.raw_handle == 0 {
                return (0, 0);
            }

            let win = Window::from_raw_hwnd(window.raw_handle as *mut _);
            // `windows-capture` Window exposes width/height via the inner
            // monitor geometry; fall back to 0 when unreadable.
            (
                win.width().unwrap_or(0) as u64,
                win.height().unwrap_or(0) as u64,
            )
        }
        Target::Display(display) => {
            // Stub display from `get_main_display`: nothing to measure.
            if display.raw_handle == 0 {
                return (0, 0);
            }

            let monitor = Monitor::from_raw_hmonitor(display.raw_handle as *mut _);

            (
                monitor.width().unwrap_or(0) as u64,
                monitor.height().unwrap_or(0) as u64,
            )
        }
    }
}
