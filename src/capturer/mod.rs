pub mod engine;

use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

use engine::ChannelItem;

use crate::{
    frame::{Frame, FrameType},
    is_supported,
    targets::Target,
};

pub use engine::get_output_frame_size;

/// Bound on queued frames between the OS capture thread and the consumer.
///
/// All engines push into this queue; a slow consumer (e.g. 1 screenshot/sec
/// against a 60fps producer) used to grow it without limit -> OOM. With a
/// bounded 1-slot queue the producers use non-blocking `try_send` and drop the
/// newest frame when full, so memory stays at `1 x frame size` worst case
/// (1080p BGRA ~8.3MB) on every OS. Down from 4 -> 2 -> 1: the engines pace
/// themselves to `Options.fps`, so extra queued slots only held stale full-frame
/// buffers that slow consumers immediately drained and discarded.
///
/// Audio shares this queue: when `Options.captures_audio` is on, `Frame::Audio`
/// items compete with video for the same slot, so the drop-newest policy
/// and the memory bound above apply to a video+audio stream combined.
pub(crate) const FRAME_QUEUE_CAP: usize = 1;

/// Requested output resolution. Every variant except `Captured` asks the engine
/// to fit the captured image into the given height (width follows the source
/// aspect ratio); `Captured` keeps the native size.
///
/// Note that the Linux engine ignores this entirely (see
/// [`Options::output_resolution`]).
#[derive(Debug, Clone, Copy, Default)]
pub enum Resolution {
    _480p,
    _720p,
    _1080p,
    _1440p,
    _2160p,
    _4320p,

    #[default]
    Captured,
}

impl Resolution {
    /// Panics on `Resolution::Captured`: that variant has no numeric target, and
    /// callers are expected to match on it instead (which every engine does).
    ///
    /// Only the macOS and Windows engines need the arithmetic (Linux ignores
    /// `output_resolution`), hence the cfg: it keeps the Linux build free of a
    /// dead-code warning without weakening either implementation. `test` is there
    /// so the arithmetic is checked on every platform.
    #[cfg(any(test, target_os = "macos", target_os = "windows"))]
    fn value(&self, aspect_ratio: f32) -> [u32; 2] {
        match *self {
            Resolution::_480p => [640, (640_f32 / aspect_ratio).floor() as u32],
            Resolution::_720p => [1280, (1280_f32 / aspect_ratio).floor() as u32],
            Resolution::_1080p => [1920, (1920_f32 / aspect_ratio).floor() as u32],
            Resolution::_1440p => [2560, (2560_f32 / aspect_ratio).floor() as u32],
            Resolution::_2160p => [3840, (3840_f32 / aspect_ratio).floor() as u32],
            Resolution::_4320p => [7680, (7680_f32 / aspect_ratio).floor() as u32],
            Resolution::Captured => {
                panic!(".value should not be called when Resolution type is Captured")
            }
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Default, Clone)]
pub struct Size {
    pub width: f64,
    pub height: f64,
}
#[derive(Debug, Default, Clone)]
pub struct Area {
    pub origin: Point,
    pub size: Size,
}

/// Options passed to the screen capturer.
#[derive(Debug, Default, Clone)]
pub struct Options {
    /// Target frame rate.
    ///
    /// `0` means "unthrottled / OS default": every engine guards `fps == 0`
    /// instead of dividing by it. Windows leaves Graphics Capture's
    /// `MinUpdateInterval` at the OS default and macOS does not set a stream
    /// `minimum_frame_interval`, so the OS decides the frame rate. Linux
    /// advertises it to PipeWire as `VideoMaxFramerate` (clamped to at least
    /// `1`, since `0/1` is not a valid fraction) and the compositor still
    /// decides how often it actually delivers.
    pub fps: u32,
    pub show_cursor: bool,
    pub show_highlight: bool,
    /// What to capture. `None` means "the default display".
    ///
    /// Linux notes: `Target::Window(..)` picks the backend by the window's
    /// `backend` field — an X11 window is captured natively and a portal window
    /// (see [`crate::Window::portal_window`]) puts the portal picker in window
    /// mode. With `target: None`, an X11 session captures the whole desktop while
    /// a Wayland session asks the portal for a screen.
    pub target: Option<Target>,
    /// Region of the target to capture, in target coordinates.
    ///
    /// Honoured everywhere except the Linux **portal** path: the PipeWire session
    /// is created for a whole target and cannot be told to crop, so on Wayland
    /// (and on any portal-backed capture) crop the delivered frames yourself. The
    /// Linux **X11** backend applies it by grabbing only that rectangle.
    ///
    /// A crop that lands outside the grabbed frame is ignored rather than
    /// producing an empty frame.
    pub crop_area: Option<Area>,
    pub output_type: FrameType,
    /// Requested output resolution (a downscale cap, never an upscale).
    ///
    /// Ignored by the Linux engine on both paths: the portal delivers the source
    /// buffers exactly as the compositor negotiates them, and X11 has no
    /// server-side scaler. Narrow the capture with [`Options::crop_area`] instead,
    /// or scale the frames downstream.
    pub output_resolution: Resolution,
    /// Targets whose content must be excluded from the capture (e.g. your own
    /// overlay windows).
    ///
    /// macOS only: it maps onto the ScreenCaptureKit content filter. Ignored by
    /// the Windows and Linux engines.
    pub excluded_targets: Option<Vec<Target>>,
    /// Capture system audio alongside the video frames.
    ///
    /// Implemented for Windows (WASAPI loopback via cpal) and macOS
    /// (ScreenCaptureKit audio output). Ignored on Linux; audio frames arrive on
    /// the same queue as video either way.
    pub captures_audio: bool,
    /// Declared but NOT implemented on any platform.
    ///
    /// No engine currently subtracts this process' own audio from the captured
    /// mix, so setting this has no effect: if `captures_audio` is on, audio
    /// produced by this process is captured like any other system audio.
    pub exclude_current_process_audio: bool,
}

/// Screen capturer class.
///
/// Teardown is safe in any order and any number of times: `stop_capture` is
/// idempotent, and dropping a still-running `Capturer` stops the capture so no
/// OS capture thread / stream is leaked.
pub struct Capturer {
    engine: engine::Engine,
    rx: FrameReceiver,
    /// `true` between a successful [`Capturer::start_capture`] and the matching
    /// stop (explicit or via `Drop`). Two uses:
    /// - idempotent lifecycle: start twice must not spawn a second OS stream,
    ///   stop twice must be a no-op;
    /// - it is the only way to tell that capture ended: the engines keep
    ///   `FrameSender` clones alive inside OS callbacks, so the channel never
    ///   disconnects after a stop and a blocking `recv()` would hang forever.
    running: AtomicBool,
}

/// Sender half of the frame queue. Bounded (see `FRAME_QUEUE_CAP`): producers
/// must use non-blocking `try_send` and drop on `Full` so a slow consumer
/// can never OOM the process, on any OS. Audio items travel through this same
/// queue, so video and audio share the bound and the drop policy.
#[cfg(not(feature = "hotpath"))]
pub(crate) type FrameSender = mpsc::SyncSender<ChannelItem>;

/// With the `hotpath` feature the queue endpoints are hotpath's instrumented
/// wrappers. They expose the same methods and the same `std` error types
/// (`TrySendError`, `RecvError`, ...), so no engine changes: the profiling
/// report additionally gains throughput, max queue depth and send->receive
/// latency for [`FRAME_QUEUE_CAP`], which is the one number that says whether
/// the 2-slot bound is right.
#[cfg(feature = "hotpath")]
pub(crate) type FrameSender = hotpath::wrap::std::sync::mpsc::SyncSender<ChannelItem>;

#[cfg(not(feature = "hotpath"))]
pub(crate) type FrameReceiver = mpsc::Receiver<ChannelItem>;

#[cfg(feature = "hotpath")]
pub(crate) type FrameReceiver = hotpath::wrap::std::sync::mpsc::Receiver<ChannelItem>;

/// Failure to create or start a capture engine. Checked semantically by
/// callers, so the variants (and the `Engine(String)` payload the per-OS engines
/// construct) are part of the public contract.
#[derive(Debug, thiserror::Error)]
pub enum CapturerBuildError {
    #[error("Screen capturing is not supported")]
    NotSupported,
    #[error("Permission to capture the screen is not granted")]
    PermissionNotGranted,
    #[error("Capture engine error: {0}")]
    Engine(String),
}

impl Capturer {
    /// Build a new [Capturer] instance with the provided options.
    ///
    /// Note: this deliberately does not check screen-recording permission first.
    /// On macOS 15+, attempting the capture is what summons the system's inline
    /// allow prompt ("bypass the privacy picker" authorisation); failing fast on
    /// a preflight check would prevent that prompt from ever appearing. A denial
    /// surfaces as an error from engine creation or `start_capture` instead.
    ///
    /// # Panics
    ///
    /// Not fully panic-free yet: the macOS engine currently `unwrap`s
    /// `SCStream::add_stream_output` while creating the stream, so an OS-level
    /// stream setup failure panics instead of returning `CapturerBuildError`.
    /// That engine path lives in `engine/mac` and is being converted; the Windows
    /// path is already fallible.
    pub fn build(options: Options) -> Result<Capturer, CapturerBuildError> {
        if !is_supported() {
            return Err(CapturerBuildError::NotSupported);
        }

        // `capacity` must repeat `FRAME_QUEUE_CAP`: std exposes no capacity
        // accessor, and hotpath rebuilds the channel from this argument.
        #[cfg(not(feature = "hotpath"))]
        let (tx, rx) = mpsc::sync_channel(FRAME_QUEUE_CAP);
        #[cfg(feature = "hotpath")]
        let (tx, rx) = hotpath::channel!(
            mpsc::sync_channel::<ChannelItem>(FRAME_QUEUE_CAP),
            capacity = FRAME_QUEUE_CAP,
            label = "scap frame queue"
        );
        let engine = engine::Engine::new(&options, tx)?;

        Ok(Capturer {
            engine,
            rx,
            running: AtomicBool::new(false),
        })
    }

    /// Start capturing the frames.
    ///
    /// Calling this on an already running capturer is a no-op that returns
    /// `Ok(())`: a second start would put a second OS stream on top of the first
    /// (two producers into one queue, double the CPU/memory) and there is no way
    /// to stop just one of them. Errors leave the capturer stopped, so a later
    /// `stop_capture` stays a harmless no-op.
    ///
    /// # Errors
    ///
    /// Returns an error if the operating system refuses the capture (e.g. the
    /// user denied the permission prompt) instead of panicking.
    pub fn start_capture(&mut self) -> Result<(), CapturerBuildError> {
        if self.running.load(Ordering::Acquire) {
            return Ok(());
        }

        // Only latch `running` after the engine really started: a failure here
        // must not make `stop_capture`/`Drop` think there is something to stop,
        // and must not make `get_next_frame` block waiting for frames that will
        // never be produced.
        self.engine.start()?;
        self.running.store(true, Ordering::Release);
        Ok(())
    }

    /// Stop the capturer.
    ///
    /// Idempotent: a second call, or a call after a failed `start_capture`, is a
    /// no-op. Sibling teardown paths call this unconditionally, and the engines'
    /// own `stop` implementations are (being made) no-op-safe as well, so the
    /// latch here is about avoiding double stops, not about correctness of the
    /// OS call.
    ///
    /// # Panics
    ///
    /// The façade no longer panics on the macOS path, but the Linux engine still
    /// `expect`s its capture-thread join, so a capture thread that already
    /// panicked surfaces as a panic here. `Drop` wraps this in `catch_unwind` so
    /// teardown still completes in that case.
    pub fn stop_capture(&mut self) {
        // `swap` (not `load` + `store`): the flag is cleared before the engine
        // call so a re-entrant/duplicate stop never reaches the engine twice.
        if !self.running.swap(false, Ordering::AcqRel) {
            return;
        }

        self.engine.stop();
    }

    /// Whether the OS capture stream reported an unexpected stop or error
    /// (Windows `on_closed` or macOS `stream:didStopWithError:`).
    pub fn has_error(&self) -> bool {
        self.engine.has_stopped_with_error()
    }

    /// Get the next captured frame.
    ///
    /// Blocks until a frame is available, polling in 50 ms slices so an OS-side
    /// stream stop (`has_error()`) or `stop_capture()` wakes the caller instead
    /// of hanging forever.
    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    pub fn get_next_frame(&self) -> Result<Frame, mpsc::RecvError> {
        loop {
            if !self.running.load(Ordering::Acquire) || self.engine.has_stopped_with_error() {
                return Err(mpsc::RecvError);
            }

            match self.rx.recv_timeout(Duration::from_millis(50)) {
                Ok(res) => {
                    if let Some(frame) = self.engine.process_channel_item(res) {
                        return Ok(frame);
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(mpsc::RecvError),
            }
        }
    }

    /// Wait up to `timeout` for the next captured frame.
    ///
    /// Returns `Err(RecvTimeoutError::Disconnected)` immediately when the
    /// capturer is stopped or the OS stream stopped with an error (`has_error()`),
    /// and `Err(RecvTimeoutError::Timeout)` when no frame arrived within `timeout`
    /// (for example on a completely static display).
    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    pub fn get_next_frame_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Frame, mpsc::RecvTimeoutError> {
        let deadline = Instant::now() + timeout;
        loop {
            if !self.running.load(Ordering::Acquire) || self.engine.has_stopped_with_error() {
                return Err(mpsc::RecvTimeoutError::Disconnected);
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(mpsc::RecvTimeoutError::Timeout);
            }
            let slice = remaining.min(Duration::from_millis(50));

            match self.rx.recv_timeout(slice) {
                Ok(res) => {
                    if let Some(frame) = self.engine.process_channel_item(res) {
                        return Ok(frame);
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if Instant::now() >= deadline {
                        return Err(mpsc::RecvTimeoutError::Timeout);
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(mpsc::RecvTimeoutError::Disconnected);
                }
            }
        }
    }

    /// Non-blocking drain step: returns the next queued video frame if one is
    /// ready, `Ok(None)` when the queue is empty, and `Err(RecvError)` when the
    /// producer has disconnected or stopped with an OS error.
    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    pub fn try_next_frame(&self) -> Result<Option<Frame>, mpsc::RecvError> {
        loop {
            match self.rx.try_recv() {
                Ok(item) => {
                    if let Some(frame) = self.engine.process_channel_item(item) {
                        return Ok(Some(frame));
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {
                    if self.engine.has_stopped_with_error() {
                        return Err(mpsc::RecvError);
                    }
                    return Ok(None);
                }
                Err(mpsc::TryRecvError::Disconnected) => return Err(mpsc::RecvError),
            }
        }
    }

    /// Latest-frame grab for slow consumers (e.g. screenshot timers).
    ///
    /// Drains the whole queue and returns the newest video frame, dropping
    /// stale ones — memory stays flat no matter how slow you poll. Skips
    /// audio frames (call `try_next_frame` directly if you need audio).
    /// Returns `Ok(None)` when no video frame is queued.
    ///
    /// Like `try_next_frame` it is not gated on `running`, so it still drains the
    /// backlog after a stop.
    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    pub fn try_latest_video_frame(&self) -> Result<Option<Frame>, mpsc::RecvError> {
        let mut latest: Option<Frame> = None;
        loop {
            match self.try_next_frame()? {
                Some(frame @ Frame::Video(_)) => latest = Some(frame),
                Some(_) => continue, // skip audio, keep draining
                None => return Ok(latest),
            }
        }
    }

    /// Get the dimensions the frames will be captured in.
    ///
    /// `&self`: it derives the answer from `Options` alone, nothing is mutated.
    /// Returns `[0, 0]` on Linux, where the portal decides the buffer size.
    pub fn get_output_frame_size(&self) -> [u32; 2] {
        self.engine.get_output_frame_size()
    }

    /// Raw (pre-decoding) access to the capture channel.
    ///
    /// macOS only: the accessors themselves live in
    /// `engine/mac/pixel_buffer.rs` and hand back `CMSampleBuffer`s. On other
    /// platforms this used to return a struct that did nothing and whose field
    /// was never read, so the API is compiled out there rather than pretending
    /// to work.
    #[cfg(target_os = "macos")]
    pub fn raw(&self) -> RawCapturer<'_> {
        RawCapturer { capturer: self }
    }
}

impl Drop for Capturer {
    fn drop(&mut self) {
        // A dropped capturer must not leak an OS capture thread / stream: the
        // engine owns the OS-side objects, and the queue keeps back-pressuring
        // producers even after the receiver is gone.
        if !self.running.load(Ordering::Acquire) {
            return;
        }

        // Swallow a panic from the engine's stop: `drop` can run while the
        // thread is already unwinding, and a panic escaping `drop` during an
        // unwind aborts the whole process. A half-torn-down capture is strictly
        // better than a crash in a library's destructor.
        let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.stop_capture();
        }));
        if stopped.is_err() {
            eprintln!("scap: capture stop panicked during drop; continuing teardown");
        }
    }
}

#[cfg(target_os = "macos")]
pub struct RawCapturer<'a> {
    capturer: &'a Capturer,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_queue_cap_is_single_slot() {
        assert_eq!(FRAME_QUEUE_CAP, 1);
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "waits on the Screen Recording prompt until somebody answers it"
    )]
    fn display_targets_enumeration_never_panics() {
        let displays = crate::get_display_targets();
        let _ = displays.len();
    }

    #[test]
    fn a_resolution_derives_its_height_from_the_aspect_ratio() {
        for (resolution, expected) in [
            (Resolution::_480p, [640, 360]),
            (Resolution::_720p, [1280, 720]),
            (Resolution::_1080p, [1920, 1080]),
            (Resolution::_1440p, [2560, 1440]),
            (Resolution::_2160p, [3840, 2160]),
            (Resolution::_4320p, [7680, 4320]),
        ] {
            assert_eq!(resolution.value(16.0 / 9.0), expected, "{resolution:?}");
        }
        assert_eq!(Resolution::_1080p.value(4.0 / 3.0), [1920, 1440]);
    }

    #[test]
    #[should_panic(expected = "Captured")]
    fn the_captured_resolution_has_no_fixed_value() {
        Resolution::Captured.value(16.0 / 9.0);
    }

    #[test]
    fn build_errors_describe_the_failure() {
        assert_eq!(
            CapturerBuildError::NotSupported.to_string(),
            "Screen capturing is not supported"
        );
        assert_eq!(
            CapturerBuildError::PermissionNotGranted.to_string(),
            "Permission to capture the screen is not granted"
        );
        assert_eq!(
            CapturerBuildError::Engine(String::from("stream refused")).to_string(),
            "Capture engine error: stream refused"
        );
    }
}
