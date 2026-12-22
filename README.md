![Github banner](./.github/banner.gif)

[![Discord](https://img.shields.io/badge/Discord-%235865F2.svg?style=for-the-badge&logo=discord&logoColor=white)](https://cap.link/discord)
[![Twitter](https://img.shields.io/badge/twitter-blue?style=for-the-badge&logo=twitter&logoColor=white&labelColor=%231DA1F2&color=%231DA1F2)](https://www.x.com/cap)
![GitHub Repo stars](https://img.shields.io/github/stars/capsoftware/scap?style=for-the-badge&logo=github&label=Github%20Stars&labelColor=black)
![docs.rs](https://img.shields.io/docsrs/scap?style=for-the-badge&logo=rust&logoColor=white&labelColor=black)
![Crates.io MSRV](https://img.shields.io/crates/msrv/scap?style=for-the-badge&logo=rust&logoColor=white&labelColor=black)

A Rust library for high-quality screen capture that leverages native OS APIs for optimal performance!

1. macOS: [ScreenCaptureKit](https://developer.apple.com/documentation/screencapturekit)
2. Windows: [Windows.Graphics.Capture](https://learn.microsoft.com/en-us/uwp/api/windows.graphics.capture?view=winrt-22621)
3. Linux: [Pipewire](https://pipewire.org)

---

## Features

1. Cross-platform across Windows, Mac and Linux — see [Platform support](#platform-support) for the per-OS gaps.
2. Checks for support and recording permissions.
3. Queries the list of capturable targets (displays and windows) on macOS and Windows.
4. Excludes targets from being captured on macOS.
5. Bounded frame queue that drops the newest frame under backpressure (see [Performance](#performance)).

## Platform support

Linux has two capture stacks and picks one per request; every enumerated target
records the backend that can actually capture it (`scap::LinuxBackend`).

| Feature | Windows | macOS | Linux — X11 (Xorg, XWayland) | Linux — Wayland |
| --- | --- | --- | --- | --- |
| Display capture | ✅ | ✅ | ✅ native (`x11rb`, no portal) | ✅ via the XDG desktop portal |
| Window capture | ✅ | ✅ | ✅ native, by window id | ✅ via the portal picker |
| `get_all_targets()` | ✅ displays and windows | ✅ displays and windows | ✅ windows and monitors | ⚠️ windows only if the compositor exposes a toplevel protocol (see [Wayland enumeration](#wayland-enumeration-and-its-fallback)) |
| `crop_area` | ✅ | ✅ | ✅ | ❌ not honoured |
| `output_resolution` | ✅ | ✅ | ❌ no server-side scaler | ❌ not honoured |
| `show_cursor` | ✅ | ✅ | ❌ a window grab cannot include the cursor | ✅ |
| `excluded_targets` | ❌ not implemented (enumeration works, exclusion is ignored) | ✅ window targets only; display entries are ignored | ❌ nothing to exclude | ❌ nothing to exclude |
| `captures_audio` | ✅ | ✅ | ❌ not implemented | ❌ not implemented |
| `exclude_current_process_audio` | ❌ declared, not implemented | ❌ declared, not implemented | ❌ declared, not implemented | ❌ declared, not implemented |

Linux specifics:

1. **X11** (an Xorg session, or XWayland): `get_all_targets()` returns real
   windows and monitors, and capture is native — no picker, no portal, no
   PipeWire. A `Target::Display` grabs that RandR monitor as a rectangle of the
   root window; a `Target::Window` grabs that window through XComposite, so it
   keeps working when the window is partly offscreen or behind another one.
   `target: None` grabs the whole virtual desktop (narrow it with `crop_area`).
2. **Wayland**: a Wayland client cannot read another toplevel's pixels without
   the compositor's consent — that is the security model, not a missing feature.
   Window capture therefore means asking the portal for a window:
   `Options::target = Some(Target::Window(Window::portal_window()))`. The portal
   shows its own picker on `Capturer::build`, and a cancelled or denied picker
   comes back as an `Err`, never a panic. Listing windows is possible only where
   the compositor exposes a toplevel protocol — see below.
3. Only one *portal* capturer can run per process — the session object is global.
   X11 capturers are independent and can run side by side.
4. X11 frames are delivered as BGRA regardless of `output_type`; the portal path
   negotiates BGRA with the compositor and converts when it hands over something
   else.

### Wayland enumeration and its fallback

Wayland has no portable way to list other applications' windows. A client sees
toplevels only if the compositor advertises a protocol for it, so scap probes for
the two that exist, standard first:

1. `ext-foreign-toplevel-list-v1` (standardised) → `LinuxEnumeration::ForeignToplevelList`
2. `zwlr-foreign-toplevel-management-v1` (wlroots: sway, Hyprland, niri, labwc) → `LinuxEnumeration::WlrForeignToplevel`

If neither is present — which is the case for **KWin at the time of writing** —
enumeration is impossible and `get_all_targets()` returns an empty `Vec`. Query
the capability rather than inferring it from the empty list:

```rust
match scap::enumeration() {
    // Windows are listed; each target says how it will be captured.
    scap::LinuxEnumeration::ForeignToplevelList
    | scap::LinuxEnumeration::WlrForeignToplevel => {
        for target in scap::get_all_targets() { /* show a picker of our own */ }
    }
    // X11 only: windows and monitors, capturable by id.
    scap::LinuxEnumeration::X11Only => { /* ... */ }
    // No enumeration: let the portal choose. Capture still works.
    scap::LinuxEnumeration::PortalOnly => {
        // Options { target: Some(Target::Window(Window::portal_window())) , .. }
    }
}
```

**Enumeration and capture are independent.** Losing enumeration never loses the
ability to capture a window: the portal's own picker enumerates privileged, on
the compositor's behalf, and hands back a stream of whatever the user picks. What
you lose is *targeting* — you can no longer name the window, so you cannot verify
that what was captured is what was requested. Treat a picker result as
unverified, not as confirmation.

Wayland entries from `get_all_targets()` carry `backend: LinuxBackend::Portal`
and `raw_handle: 0`: `title`/`app_id` are metadata for your own UI, and capture
goes through the picker. Their `id` is a hash of the toplevel identifier, stable
only within a session and never usable to request a capture.

Wayland enumeration needs the three wayland crates and a `libwayland` build
dependency; it is behind the `wayland-enum` feature (on by default). Disable it
with `--no-default-features` on systems without Wayland headers — capture is
unaffected.

Capturing a specific window on Linux:

```rust
use scap::capturer::{Capturer, Options};
use scap::{LinuxBackend, Target};

// X11: pick a window out of the enumeration and capture exactly that one.
let window = scap::get_all_targets()
    .into_iter()
    .find_map(|target| match target {
        Target::Window(window) if window.backend == LinuxBackend::X11 => Some(window),
        _ => None,
    });

// Wayland: no window can be named, so ask the portal picker for one instead.
let target = match window {
    Some(window) => Target::Window(window),
    None => Target::Window(scap::Window::portal_window()),
};

let capturer = Capturer::build(Options { target: Some(target), ..Default::default() })?;
```

Windows dirty-region capture is not enabled yet.

## Performance

1. Every engine pushes into a small fixed-size queue and drops the newest frame when it is full, so a consumer slower than the frame rate cannot grow memory without limit (worst case is a couple of frames, ~17 MB at 1080p BGRA).
2. Slow consumers should call `try_latest_video_frame()`, which drains the queue and returns only the newest video frame instead of working through a backlog.
3. Frames are normalised to BGRA inside each platform's capture path, and the work is done off the OS callback thread where the platform allows it.
4. `Options.fps == 0` means "unthrottled / OS default" on all three engines.

## Profiling

The frame hot path (color conversion and cropping) is pure CPU work on every
captured frame, so it has a display-free harness you can run anywhere:

```bash
# ms/frame and GB/s per converter, no extra dependencies
cargo run --release --example profile_frames

# the same workload with a per-function hotpath report (calls, avg, P95,
# allocation bytes, threads, RSS) printed on exit
cargo run --release --example profile_frames --features hotpath,hotpath-alloc
```

[`hotpath`](https://hotpath.rs) is an optional dependency: with the feature off
it is not compiled at all, so library consumers pay nothing. The per-frame entry
points of all three engines (`on_frame_arrived`, `process_sample_buffer`,
`process_callback`) and the bounded frame queue are instrumented behind it, so
`cargo run --release --features hotpath` on the demo binary profiles a real
capture session — including queue depth and send-to-receive latency, which is
what tells you whether `FRAME_QUEUE_CAP` is the right bound.

## Contributing

We found most of Rust's tooling around screen capture either very outdated, non-performant or platform-specific. This project is our attempt to change that. Contributions, PRs and Issues are most welcome!

If you want to contribute code, here's a quick primer:

1. Clone the repo and run it with `cargo run`.
2. Explore the API and library code in [lib.rs](./src/lib.rs).
3. Platform-specific code lives in the `win`, `mac` and `linux` modules.
4. The [main.rs](./src/main.rs) is a small program that "consumes" the library, for easy testing.

## Usage

```rust
use scap::{
    capturer::{Area, Capturer, Options, Point, Resolution, Size},
    frame::{Frame, FrameType, VideoFrame},
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Check if the platform is supported
    if !scap::is_supported() {
        println!("❌ Platform not supported");
        return Ok(());
    }

    // Check if we have permission to capture screen
    // If we don't, request it.
    if !scap::has_permission() {
        println!("❌ Permission not granted. Requesting permission...");
        if !scap::request_permission() {
            println!("❌ Permission denied");
            return Ok(());
        }
    }

    // Get recording targets.
    // macOS and Windows only: Linux has no enumeration and returns an empty
    // `Vec` here (the display is chosen in the portal picker at build time),
    // and macOS returns nothing until screen recording has been granted.
    let targets = scap::get_all_targets();
    println!("Targets: {:?}", targets);

    // All your displays and windows are targets
    // You can filter this and capture the one you need.

    // Create Options
    let options = Options {
        fps: 60,      // 0 means "unthrottled / OS default" on every engine
        target: None, // None captures the primary display
        show_cursor: true,
        show_highlight: true,
        // macOS only, and only window targets are matched today
        excluded_targets: None,
        output_type: FrameType::BGRAFrame,
        // Accepted but not honoured on Linux yet
        output_resolution: Resolution::_720p,
        // Accepted but not honoured on Linux yet
        crop_area: Some(Area {
            origin: Point { x: 0.0, y: 0.0 },
            size: Size {
                width: 2000.0,
                height: 1000.0,
            },
        }),
        captures_audio: false,
        // Declared but not implemented: nothing is excluded today
        exclude_current_process_audio: false,
        ..Default::default()
    };

    // Create Capturer.
    // On Linux this is what opens the xdg-desktop-portal screen picker; a
    // cancelled picker comes back as an `Err`.
    let mut capturer = Capturer::build(options)?;

    // Start Capture. A denied permission is reported here as an `Err`, not a
    // panic.
    capturer.start_capture()?;

    // Frames arrive on a bounded queue: consume them as fast as you can, or
    // use `capturer.try_latest_video_frame()` to always take the newest one.
    for _ in 0..10 {
        match capturer.get_next_frame()? {
            Frame::Video(VideoFrame::BGRA(frame)) => {
                println!("BGRA frame {}x{}", frame.width, frame.height);
            }
            Frame::Video(_) => println!("Non-BGRA frame"),
            Frame::Audio(_) => continue,
        }
    }

    // Stop Capture. Stopping twice is a no-op, and dropping the capturer also
    // stops capture.
    capturer.stop_capture();

    Ok(())
}
```

## License

The code in this repository is open-sourced under the MIT license, though it may be relying on dependencies that are licensed differently. Please consult their documentation for exact terms.

## Contributors

<!-- ALL-CONTRIBUTORS-LIST:START - Do not remove or modify this section -->
<!-- prettier-ignore-start -->
<!-- markdownlint-disable -->
<table>
  <tbody>
    <tr>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/Pranav2612000"><img src="https://avatars.githubusercontent.com/u/20909078?v=4?s=100" width="100px;" alt="Pranav Joglekar"/><br /><sub><b>Pranav Joglekar</b></sub></a><br /><a href="#code-Pranav2612000" title="Code">💻</a></td>
      <td align="center" valign="top" width="14.28%"><a href="https://www.sid.me"><img src="https://avatars.githubusercontent.com/u/30227512?v=4?s=100" width="100px;" alt="Siddharth"/><br /><sub><b>Siddharth</b></sub></a><br /><a href="#code-clearlysid" title="Code">💻</a></td>
      <td align="center" valign="top" width="14.28%"><a href="http://dev-rohan.in"><img src="https://avatars.githubusercontent.com/u/48467821?v=4?s=100" width="100px;" alt="Rohan Punjani"/><br /><sub><b>Rohan Punjani</b></sub></a><br /><a href="#code-RohanPunjani" title="Code">💻</a></td>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/NiiightmareXD"><img src="https://avatars.githubusercontent.com/u/90005793?v=4?s=100" width="100px;" alt="NiiightmareXD"/><br /><sub><b>NiiightmareXD</b></sub></a><br /><a href="#code-NiiightmareXD" title="Code">💻</a></td>
      <td align="center" valign="top" width="14.28%"><a href="http://bringeber.dev"><img src="https://avatars.githubusercontent.com/u/83474682?v=4?s=100" width="100px;" alt="MAlba124"/><br /><sub><b>MAlba124</b></sub></a><br /><a href="#code-MAlba124" title="Code">💻</a></td>
      <td align="center" valign="top" width="14.28%"><a href="https://peerlist.io/anubhavitis"><img src="https://avatars.githubusercontent.com/u/26124625?v=4?s=100" width="100px;" alt="Anubhav Singhal"/><br /><sub><b>Anubhav Singhal</b></sub></a><br /><a href="#code-anubhavitis" title="Code">💻</a></td>
      <td align="center" valign="top" width="14.28%"><a href="http://linkedin.com/in/vasusharma7"><img src="https://avatars.githubusercontent.com/u/40715071?v=4?s=100" width="100px;" alt="Vasu Sharma"/><br /><sub><b>Vasu Sharma</b></sub></a><br /><a href="#code-vasusharma7" title="Code">💻</a></td>
    </tr>
  </tbody>
</table>

<!-- markdownlint-restore -->
<!-- prettier-ignore-end -->

<!-- ALL-CONTRIBUTORS-LIST:END -->

## Credits

This project builds on top of the fabulous work done by:

-   [@MAlba124](https://github.com/MAlba124) for Linux support via Pipewire
-   [@svtlabs](https://github.com/svtlabs) for [screencapturekit-rs](https://github.com/svtlabs/screencapturekit-rs)
-   [@NiiightmareXD](https://github.com/NiiightmareXD) for [windows-capture](https://github.com/NiiightmareXD/windows-capture)
