# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Linux: native X11 window and monitor capture (`x11rb`, no portal, no picker). `get_all_targets()` now returns real X11 windows and RandR monitors, and `Options::target` accepts a specific window, which is captured through XComposite so obscured or partly offscreen windows still yield their contents.
- Linux on Wayland: window capture through the XDG desktop portal picker, requested with `Target::Window(Window::portal_window())`; `SelectSources` now asks for window sources instead of advertising every available type.
- Linux on Wayland: window enumeration where the compositor exposes a toplevel protocol — `ext-foreign-toplevel-list-v1` (standard, preferred) or `zwlr-foreign-toplevel-management-v1` (wlroots) — behind the `wayland-enum` feature (on by default; `--no-default-features` drops the wayland crates and the `libwayland` build dependency). Mixed X11+Wayland target lists on an XWayland session.
- Added `scap::enumeration()` and `scap::LinuxEnumeration` so callers can tell "no windows" from "this compositor cannot tell you", instead of inferring it from an empty list. `LinuxEnumeration::PortalOnly` is the documented fallback on compositors that expose no toplevel protocol (KWin today): enumeration is unavailable, capture still works through the portal picker.
- Added `scap::LinuxBackend` (`X11` / `Portal`) and a `backend`/`raw_handle` field on Linux `Window`/`Display`, so the capture stack is decided from the target itself rather than from environment sniffing at capture time.
- Added a CI pipeline that runs formatting, clippy, nextest and doc tests on Linux, Windows and macOS, plus an MSRV check and a dependency audit.
- Added `examples/profile_frames.rs`, a display-free harness that measures the per-frame conversion and crop helpers (ms/frame and GB/s) with no capture permission, portal prompt or display attached.
- Added optional [`hotpath`](https://hotpath.rs) profiling behind a `hotpath` feature: `#[hotpath::measure]` on the per-frame entry points of all three engines and on the bounded frame queue, plus `hotpath-alloc`/`hotpath-cpu` sub-features. `cargo run --release --example profile_frames --features hotpath,hotpath-alloc` prints a per-function timing, allocation and thread report. With the feature off the dependency is not compiled at all.
- Added a CI job that compiles every target with the profiling feature enabled and runs the unprofiled harness, so the profiling path cannot rot silently.

### Changed

- Bumped the crate edition to 2024.
- Changed the macOS-only `block_on` path to depend on `futures-executor` instead of the full `futures` facade.
- Replaced the macOS version probe in `is_supported()` with `sw_vers`, dropping the `sysinfo` dependency.
- Dropped `rand`: the portal handle tokens are now `scap_{pid}_{counter}` instead of a random 16-bit value.
- Made `hotpath` an optional dependency, so default builds keep the previous dependency graph.

### Performance

- Rewrote the color-conversion and crop helpers as single-pass, row-wise `copy_from_slice`/vectorisable loops.
- Negotiated PipeWire frames as BGRA and converted them off the PipeWire main loop.
- Preallocated macOS frame extraction and collapsed three full-frame copies into one.
- Cached the macOS mach timebase instead of querying it per frame.
- Dropped a discarded per-frame clock syscall on Windows.

### Fixed

- Read the macOS YUV chrominance plane from plane 0, which duplicated luminance.
- Made `stop_capture`/`stop` no-ops instead of panics when called twice or after a failed start.
- Stopped capture when a `Capturer` is dropped.
- Removed the `unwrap` from the Windows audio callback that could panic inside the realtime callback.
- Prevented the portal handle token from colliding.
- Returned an error for unexpected portal response codes instead of hitting `unreachable!()`.
- Compared macOS version numbers numerically in `is_supported()` instead of lexicographically.
- Linux: read the PipeWire node id from the right level of the portal's `Start` reply; every portal capture failed with "no usable stream" after the parser rewrite.
- Linux: stopped offering RGBA to PipeWire. It has no conversion, so a compositor that picked it had every frame dropped.
- Linux: no longer hand a null buffer back to PipeWire when it has none to give.

## [0.0.8](https://github.com/CapSoftware/scap/compare/v0.0.7...v0.0.8) - 2024-12-10

### Other

- rewind version
- Update mod.rs
- Bump version (backwards compatible bug fix)
- Change as_raw_nopadding_buffer to as_nopadding_buffer
- Make GraphicsCaptureApiHandler's fn `new` implementation for Capturer have the correct signature
- handle macos stream errors with error flag
- expose CMSampleBuffer

## [0.0.7](https://github.com/CapSoftware/scap/compare/v0.0.6...v0.0.7) - 2024-11-07

### Features

- Adds `RawCapturer::get_next_pixel_buffer`, a macOS-specific method to get the next frame as its raw pixel buffer, allowing allocations from pixel format conversion to be avoided.

### Fixed

- `windows` crate versions updated (#120)

## [0.0.6](https://github.com/CapSoftware/scap/compare/v0.0.5...v0.0.6) - 2024-11-05

### Added

- adds correct crop_area
- get_crop_area for specific targets
- adds scale_factor support for windows and displays on mac
- get_main_display func improved
- add unique identifier to unknown displays on mac
- adds correct name of displays on macos
- make scale_factor f64
- exclude windows without title
- adds windows as targets on mac
- restructure util functions and add display name windows

### Fixed

- Revert to DrawBorderSettings::Default on Windows
- modified get_crop_area to include scale_factor for windows
- minor change for scale factor
- use cg types from sckit_sys
- output frame size target
- windows tweaks
- macos imports after restructure

### Other

- backwards compatability + enum error
- vendor apple-sys bindings
- Merge pull request [#95](https://github.com/CapSoftware/scap/pull/95) from MAlba124/main
- Make STREAM_STATE_CHANGED_TO_ERROR reset on stop_capture
- Fix restart on pipewire capturer
- Merge pull request [#89](https://github.com/CapSoftware/scap/pull/89) from MAlba124/main
- update .all-contributorsrc
- update README.md
- cleanup deps and remove cgtype in favor of area
- update readme and add todo for windows
- Merge branch 'feat/solo-target' into feat/use-targets-mac
- Merge branch 'feat/solo-target' into feat/mac-targets-scale-factor
- Merge pull request [#81](https://github.com/CapSoftware/scap/pull/81) from helmerapp/feat/windows-improvements
- Merge branch 'main' into feat/windows-targets
- Merge branch 'feat/windows-targets' of https://github.com/helmerapp/scap into feat/windows-targets
- extract pixelformat conversions to different file
- source rect simplifier
- shorten width, height
- windows engine
- tweak example app
- updates readme

## [0.0.5](https://github.com/helmerapp/scap/compare/v0.0.4...v0.0.5) - 2024-05-25

### Other
- don't build before releasing
- remove CHANGELOG
