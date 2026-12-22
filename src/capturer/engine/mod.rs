use super::{CapturerBuildError, FrameSender, Options};
use crate::frame::Frame;

#[cfg(target_os = "macos")]
pub mod mac;

#[cfg(target_os = "windows")]
mod win;

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "macos")]
pub type ChannelItem = (
    cidre::arc::R<cidre::cm::SampleBuf>,
    cidre::sc::stream::OutputType,
);
#[cfg(not(target_os = "macos"))]
pub type ChannelItem = Frame;

/// Dimensions (in pixels) the engine will deliver frames in for `options`.
///
/// Pure: it only reads `options`, so it can be called before/after a capture
/// without disturbing engine state.
///
/// Linux has no equivalent calculation (the portal negotiates the buffer size),
/// so it always reports `[0, 0]` there instead of guessing.
#[allow(unused_variables)]
pub fn get_output_frame_size(options: &Options) -> [u32; 2] {
    #[cfg(target_os = "macos")]
    {
        mac::get_output_frame_size(options)
    }

    #[cfg(target_os = "windows")]
    {
        win::get_output_frame_size(options)
    }

    #[cfg(target_os = "linux")]
    {
        // TODO: How to calculate this on Linux?
        [0, 0]
    }
}

pub struct Engine {
    options: Options,

    #[cfg(target_os = "macos")]
    mac: (
        cidre::arc::R<mac::Capturer>,
        cidre::arc::R<mac::ErrorHandler>,
        cidre::arc::R<cidre::sc::Stream>,
    ),
    #[cfg(target_os = "macos")]
    error_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,

    #[cfg(target_os = "windows")]
    win: win::WCStream,
    #[cfg(target_os = "windows")]
    error_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,

    /// Either the portal/PipeWire backend or the native X11 one, resolved at
    /// build time from the requested target (see `linux::backend_for`).
    #[cfg(target_os = "linux")]
    linux: linux::LinuxEngine,
}

impl Engine {
    pub fn new(options: &Options, tx: FrameSender) -> Result<Engine, CapturerBuildError> {
        #[cfg(target_os = "macos")]
        {
            let error_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let mac = mac::create_capturer(options, tx, error_flag.clone())
                .map_err(|error| CapturerBuildError::Engine(error.to_string()))?;

            Ok(Engine {
                mac,
                error_flag,
                options: (*options).clone(),
            })
        }

        #[cfg(target_os = "windows")]
        {
            let error_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let win = win::create_capturer(options, tx, error_flag.clone())
                .map_err(|error| CapturerBuildError::Engine(error.to_string()))?;
            Ok(Engine {
                win,
                error_flag,
                options: (*options).clone(),
            })
        }

        #[cfg(target_os = "linux")]
        {
            // Portal denial/cancel surfaces here as an Engine error (never a panic),
            // so `Capturer::build` reports it and the caller decides when to re-prompt.
            let linux = linux::create_capturer(options, tx)
                .map_err(|error| CapturerBuildError::Engine(error.to_string()))?;
            Ok(Engine {
                linux,
                options: (*options).clone(),
            })
        }
    }

    pub fn start(&mut self) -> Result<(), CapturerBuildError> {
        #[cfg(target_os = "macos")]
        {
            use futures_executor::block_on;

            block_on(self.mac.2.start())
                .map_err(|error| CapturerBuildError::Engine(format!("{error:?}")))
        }

        #[cfg(target_os = "windows")]
        {
            // `WCStream::start_capture` reports capture/audio-thread start
            // failures; propagate instead of reporting a success that never
            // produces a frame (the caller's `running` latch depends on this).
            self.win.start_capture()?;
            Ok(())
        }

        #[cfg(target_os = "linux")]
        {
            self.linux.start_capture();
            Ok(())
        }
    }

    pub fn stop(&mut self) {
        #[cfg(target_os = "macos")]
        {
            use futures_executor::block_on;

            // A failed stop must not abort the caller's teardown: `stop` is
            // reached from `Capturer::stop_capture` and from `Drop`, and a panic
            // raised inside a drop while already unwinding aborts the process.
            // Log the error and let the remaining teardown run.
            if let Err(error) = block_on(self.mac.2.stop()) {
                eprintln!("scap: failed to stop the ScreenCaptureKit stream: {error:?}");
            }
        }

        #[cfg(target_os = "windows")]
        {
            self.win.stop_capture();
        }

        #[cfg(target_os = "linux")]
        {
            self.linux.stop_capture();
        }
    }

    /// Engine-side half of `Capturer::get_output_frame_size`; read-only, so it
    /// takes `&self` (it never mutates the engine or the capture).
    pub fn get_output_frame_size(&self) -> [u32; 2] {
        get_output_frame_size(&self.options)
    }

    /// Whether the underlying OS capture stream reported an unexpected stop or error.
    pub fn has_stopped_with_error(&self) -> bool {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            self.error_flag.load(std::sync::atomic::Ordering::Acquire)
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            false
        }
    }

    pub fn process_channel_item(&self, data: ChannelItem) -> Option<Frame> {
        #[cfg(target_os = "macos")]
        {
            mac::process_sample_buffer(data.0, data.1, self.options.output_type)
        }
        #[cfg(not(target_os = "macos"))]
        return Some(data);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn linux_reports_no_output_size_rather_than_guessing_one() {
        // The portal negotiates the buffer size, so there is nothing to compute before a capture.
        assert_eq!(get_output_frame_size(&Options::default()), [0, 0]);
    }
}
