use cidre::{cg, sc};
// Allowed here; rationale documented on `get_display_name` below.
#[allow(deprecated)]
use cocoa::{
    appkit::NSScreen,
    base::{id, nil},
    foundation::NSString,
};
use futures_executor::block_on;
use objc::{msg_send, sel, sel_impl};

use crate::engine::mac::ext::DirectDisplayIdExt;

use super::{Display, Target};

// NOTE: the `cocoa`/`objc` crates are deprecated upstream in favour of `objc2`,
// but they remain the simplest version-compatible way to map an `NSScreen` to its
// `CGDirectDisplayID` (`deviceDescription`/`NSScreenNumber`) across our supported
// range (macOS 12.3+). `cidre::ns::Screen` doesn't bind `deviceDescription`, and
// `NSScreen.CGDirectDisplayID` only exists on macOS 26+. Migrating to `objc2`
// is future work; until then the deprecation warnings are intentionally allowed.
#[allow(deprecated)]
// The legacy `objc` crate's `msg_send!` expansion checks for a `cargo-clippy` cfg
// that doesn't exist in this crate. That lint fires inside the external macro
// and can't be fixed from here, so it is allowed at the use site.
#[allow(unexpected_cfgs)]
fn get_display_name(display_id: cg::DirectDisplayId) -> String {
    unsafe {
        // Get all screens
        let screens: id = NSScreen::screens(nil);
        let count: u64 = msg_send![screens, count];

        for i in 0..count {
            let screen: id = msg_send![screens, objectAtIndex: i];
            let device_description: id = msg_send![screen, deviceDescription];

            // `alloc` + `init_str` return a +1 owned NSString. Building it inside
            // the loop leaked one string per screen per call, so it is released
            // right after the lookup (no autorelease pool is involved, so the
            // retain/release counts balance exactly). Caching it in a `OnceLock`
            // would be the other option, but a raw `id` is not `Send` and would
            // need the very `unsafe impl Send` we just deleted.
            let key: id = NSString::alloc(nil).init_str("NSScreenNumber");
            let display_id_number: id = msg_send![device_description, objectForKey: key];
            let display_id_number: u32 = msg_send![display_id_number, unsignedIntValue];
            let _: () = msg_send![key, release];

            if display_id_number == display_id.0 {
                let localized_name: id = msg_send![screen, localizedName];
                let name: *const i8 = msg_send![localized_name, UTF8String];
                // `localizedName` may be nil and `UTF8String` is nullable, so a
                // null pointer must never reach `CStr::from_ptr` (that is UB, not
                // a panic we would notice). Fall back to the documented label.
                if !name.is_null() {
                    return std::ffi::CStr::from_ptr(name)
                        .to_string_lossy()
                        .into_owned();
                }
                return format!("Unknown Display {}", display_id.0);
            }
        }

        format!("Unknown Display {}", display_id.0)
    }
}

/// Enumerates displays only, skipping window inspection.
pub fn get_display_targets() -> Vec<Display> {
    let content = match block_on(sc::ShareableContent::current()) {
        Ok(content) => content,
        Err(_) => return Vec::new(),
    };

    content
        .displays()
        .iter()
        .map(|display| {
            let id = display.display_id();
            super::Display {
                id: id.0,
                title: get_display_name(id),
                raw_handle: id,
            }
        })
        .collect()
}

/// Enumerates displays then windows.
///
/// Never panics: no permission yet, or a stale entry, is an ordinary state for a
/// picker — the capture attempt (not the enumeration) is what summons the
/// system's allow prompt.
pub fn get_all_targets() -> Vec<Target> {
    let mut targets: Vec<Target> = Vec::new();

    // Without a screen-recording grant this fails (or yields nothing), which is
    // an ordinary pre-consent state rather than a programming error: callers
    // enumerate first and capture second, and the capture attempt is what
    // summons the system's allow prompt. Never panic here.
    let content = match block_on(sc::ShareableContent::current()) {
        Ok(content) => content,
        Err(_) => return targets,
    };

    // Add displays to targets
    for display in content.displays().iter() {
        let id = display.display_id();

        // Falls back to "Unknown Display <id>" instead of panicking when the
        // NSScreen->display mapping or the localized name is unavailable.
        let title = get_display_name(id);

        let target = Target::Display(super::Display {
            id: id.0,
            title,
            raw_handle: id,
        });

        targets.push(target);
    }

    // Add windows to targets
    for window in content.windows().iter() {
        let id = window.id();
        let title = window
            .title()
            // on intel chips we can have Some but also a null pointer for some reason
            .filter(|v| !unsafe { v.utf8_chars_ar().is_null() });

        // Untitled windows stay in the list (unlike Windows, where an empty title
        // means the picker cannot label the entry at all): dismissing one on the
        // strength of a missing title would drop capturable surfaces.
        let target = Target::Window(super::Window {
            id,
            title: title.map(|v| v.to_string()).unwrap_or_default(),
            raw_handle: id,
        });
        targets.push(target);
    }

    targets
}

/// Returns the main display, with an "unknown" title if its name can't be read.
///
/// `cg::direct_display::Id::main()` always yields an id (it is a plain C call),
/// and [`get_display_name`] has a fallback, so there is no panic path here.
pub fn get_main_display() -> Display {
    let id = cg::direct_display::Id::main();
    let title = get_display_name(id);

    Display {
        id: id.0,
        title,
        raw_handle: id,
    }
}

/// Physical-pixels-per-point scale for `target`.
///
/// Falls back to 1.0 (no upscaling — the safe direction for the encoder) whenever
/// ScreenCaptureKit, the window's display or its current mode can't be read.
pub fn get_scale_factor(target: &Target) -> f64 {
    match target {
        Target::Window(window) => {
            // Get the window's frame to determine which display it's on
            let content = match block_on(sc::ShareableContent::current()) {
                Ok(c) => c,
                Err(_) => return 1.0, // fallback on SC failures to avoid panic
            };

            // Find the window in ScreenCaptureKit
            if let Some(sc_window) = content
                .windows()
                .iter()
                .find(|w| w.id() == window.raw_handle)
            {
                let window_frame = sc_window.frame();
                let window_center_x = window_frame.origin.x + window_frame.size.width / 2.0;
                let window_center_y = window_frame.origin.y + window_frame.size.height / 2.0;

                // Find which display contains the center of the window
                for display in content.displays().iter() {
                    let display_id = display.display_id();
                    let bounds = display_id.bounds();

                    if window_center_x >= bounds.origin.x
                        && window_center_x < bounds.origin.x + bounds.size.width
                        && window_center_y >= bounds.origin.y
                        && window_center_y < bounds.origin.y + bounds.size.height
                    {
                        // Found the display containing the window's center
                        if let Some(mode) = display_id.display_mode() {
                            // Guard the point width: a 0 there would divide to
                            // inf/NaN and poison every later output size.
                            if mode.width() == 0 {
                                return 1.0;
                            }
                            return (mode.pixel_width() as f64) / (mode.width() as f64);
                        }
                    }
                }
            }

            // Fallback: if we can't determine the display or get scale factor, use 1.0
            1.0
        }
        Target::Display(display) => {
            // `display_mode()` is None while the display sleeps or is
            // reconfigured (display hot-plug, resolution change mid-session).
            let Some(mode) = display.raw_handle.display_mode() else {
                return 1.0;
            };
            if mode.width() == 0 {
                return 1.0;
            }
            // Divide as f64: the previous integer division truncated 1.5x/2x
            // HiDPI ratios to 1.
            (mode.pixel_width() as f64) / (mode.width() as f64)
        }
    }
}

/// Physical pixel size of `target`, or `(0, 0)` when ScreenCaptureKit reports no
/// current display mode (nothing measurable; callers guard on `0`).
pub fn get_target_dimensions(target: &Target) -> (u64, u64) {
    match target {
        Target::Window(window) => {
            let cg_win_id = window.raw_handle;

            // Use ScreenCaptureKit directly to get window dimensions
            let content = match block_on(sc::ShareableContent::current()) {
                Ok(c) => c,
                Err(_) => return (800, 600), // conservative fallback on SC failures
            };
            if let Some(sc_window) = content.windows().iter().find(|w| w.id() == cg_win_id) {
                let frame = sc_window.frame(); // points
                let scale = get_scale_factor(target); // uses SC as well; safe to reuse
                let w_px = (frame.size.width * scale).round() as u64;
                let h_px = (frame.size.height * scale).round() as u64;
                return (w_px, h_px);
            }
            // Fallback to default dimensions if window not found
            // (kept from the original code: a zero-width stream config is rejected
            // by ScreenCaptureKit, so a made-up size fails later and cleaner).
            (800, 600)
        }
        Target::Display(display) => match display.raw_handle.display_mode() {
            Some(mode) => (mode.width(), mode.height()),
            // Unreadable mode: report "no size" rather than panicking, matching
            // the Windows side.
            None => (0, 0),
        },
    }
}
