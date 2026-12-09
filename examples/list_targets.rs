//! Lists capture targets and, optionally, grabs a few frames from the first one.
//!
//! ```bash
//! cargo run --example list_targets            # enumerate only
//! cargo run --example list_targets -- --capture   # also grab 3 frames
//! ```
//!
//! Useful as a smoke test for the Linux backends: on an X11 session (or
//! XWayland) it lists real windows and monitors, on Wayland the list is empty by
//! design and the portal picker does the choosing.

use std::process::ExitCode;

use scap::capturer::{Capturer, Options};
use scap::frame::{Frame, VideoFrame};
use scap::{Display, Target, Window};

fn describe(target: &Target) -> String {
    match target {
        Target::Window(Window {
            id,
            title,
            raw_handle,
            ..
        }) => {
            let title = if title.is_empty() { "<unnamed>" } else { title };
            let handle = format!("{raw_handle:?}");
            format!("window  id={id:<10} handle={handle:<10} {title}")
        }
        Target::Display(Display {
            id,
            title,
            raw_handle,
            ..
        }) => {
            let handle = format!("{raw_handle:?}");
            format!("display id={id:<10} handle={handle:<10} {title}")
        }
    }
}

fn main() -> ExitCode {
    if !scap::is_supported() {
        eprintln!("platform not supported");
        return ExitCode::FAILURE;
    }

    // On Linux this answers "why is the list empty?": an empty list on Wayland
    // usually means the compositor exposes no toplevel protocol, not that there
    // are no windows. Capture still works there through the portal picker.
    #[cfg(target_os = "linux")]
    println!("enumeration: {:?}", scap::enumeration());

    let targets = scap::get_all_targets();
    println!("{} target(s):", targets.len());
    for target in &targets {
        // `backend` only exists on Linux, where it says which of the two capture
        // stacks will handle the target.
        #[cfg(target_os = "linux")]
        {
            let backend = match target {
                Target::Window(window) => window.backend,
                Target::Display(display) => display.backend,
            };
            println!("  {:?}  {}", backend, describe(target));
        }
        #[cfg(not(target_os = "linux"))]
        println!("  {}", describe(target));
    }

    if !std::env::args().any(|arg| arg == "--capture") {
        return ExitCode::SUCCESS;
    }

    // Pick something capturable. On Linux this prefers an explicitly addressable
    // X11 target, which exercises the native backend instead of the portal.
    let target = targets.into_iter().next();
    if target.is_none() {
        eprintln!(
            "nothing to capture: this session exposes no enumerable targets \
             (on Wayland that is expected - build with `target: None` and pick \
             a source in the portal dialog)"
        );
        return ExitCode::FAILURE;
    }

    let options = Options {
        fps: 30,
        show_cursor: true,
        target,
        ..Default::default()
    };

    let mut capturer = match Capturer::build(options) {
        Ok(capturer) => capturer,
        Err(error) => {
            eprintln!("could not build capturer: {error}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(error) = capturer.start_capture() {
        eprintln!("could not start capture: {error}");
        return ExitCode::FAILURE;
    }

    let mut grabbed = 0;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while grabbed < 3 && std::time::Instant::now() < deadline {
        match capturer.try_latest_video_frame() {
            Ok(Some(Frame::Video(VideoFrame::BGRA(frame)))) => {
                // First pixel in BGRA: a cheap sanity check that the byte
                // order is right (a solid-colour window must look solid).
                let first_pixel: Vec<u8> = frame.data.iter().take(4).copied().collect();
                println!(
                    "frame {grabbed}: {}x{} ({} bytes) first_px={first_pixel:?}",
                    frame.width,
                    frame.height,
                    frame.data.len()
                );
                grabbed += 1;
            }
            Ok(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
            Err(error) => {
                eprintln!("capture ended early: {error}");
                break;
            }
        }
    }
    capturer.stop_capture();
    if grabbed == 0 {
        eprintln!("no frames arrived");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
