use crate::{
    capturer::{Area, CapturerBuildError, FrameSender, Options, Point, Resolution, Size},
    frame::{AudioFormat, AudioFrame, BGRAFrame, Frame, FrameType, VideoFrame},
    targets::{self, Target},
};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::Instant;
use std::time::SystemTime;
use std::{cmp, time::Duration};
use windows_capture::{
    capture::{CaptureControl, Context, GraphicsCaptureApiHandler},
    frame::Frame as WCFrame,
    graphics_capture_api::{GraphicsCaptureApi, InternalCaptureControl},
    monitor::Monitor as WCMonitor,
    settings::{
        ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
        MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings as WCSettings,
    },
    window::Window as WCWindow,
};

// No `Debug` derive: with the `hotpath` feature `FrameSender` is hotpath's
// instrumented `SyncSender`, which does not implement `Debug`.
struct Capturer {
    pub tx: FrameSender,
    /// Optional explicit crop region from `Options.crop_area`.
    /// `None` captures the live full frame (`frame.buffer()` with live
    /// `frame.width()` × `frame.height()`), so resolution, DPI, or rotation
    /// changes never panic, black out, or silently crop the screen.
    pub crop: Option<Area>,
    pub start_time: (Instant, SystemTime),
    /// Minimum time between two queued frames, from `Options.fps`.
    pub min_interval: Duration,
    /// When the last frame was accepted for the queue (`None` before the first).
    pub last_sent: Option<Instant>,
    /// Set to `true` when Windows invokes `on_closed` so consumers stop waiting
    /// instead of deadlocking forever.
    pub error_flag: Arc<AtomicBool>,
    /// Reusable frame buffer recycled when `tx.try_send` drops a frame on `Full`.
    pub spare_buf: Option<Vec<u8>>,
}

impl Capturer {
    fn take_spare_buf(&mut self, needed: usize) -> Vec<u8> {
        match self.spare_buf.take() {
            Some(mut buf) => {
                buf.clear();
                if buf.capacity() > needed.saturating_mul(2) {
                    buf.shrink_to(needed);
                }
                buf.reserve(needed);
                buf
            }
            None => Vec::with_capacity(needed),
        }
    }
}

#[derive(Clone)]
enum Settings {
    Window(WCSettings<FlagStruct, WCWindow>),
    Display(WCSettings<FlagStruct, WCMonitor>),
}

pub struct WCStream {
    /// Moved into `start_free_threaded` on start so `WCStream` does not retain
    /// an extra `FrameSender` clone that would prevent channel disconnect if
    /// the OS capture thread exits.
    settings: Option<Settings>,
    capture_control: Option<CaptureControl<Capturer, Box<dyn std::error::Error + Send + Sync>>>,
    audio_stream: Option<AudioStreamHandle>,
}

impl GraphicsCaptureApiHandler for Capturer {
    type Flags = FlagStruct;
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn new(context: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self {
            tx: context.flags.tx,
            crop: context.flags.crop,
            start_time: (Instant::now(), SystemTime::now()),
            min_interval: context.flags.min_interval,
            last_sent: None,
            error_flag: context.flags.error_flag,
            spare_buf: None,
        })
    }

    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    fn on_frame_arrived(
        &mut self,
        frame: &mut WCFrame,
        _: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        let now = Instant::now();
        let too_soon = match self.last_sent {
            Some(last_sent) => now.duration_since(last_sent) < self.min_interval,
            None => false,
        };
        if too_soon {
            return Ok(());
        }
        self.last_sent = Some(now);

        let display_time = self
            .start_time
            .1
            .checked_add(self.start_time.0.elapsed())
            .unwrap_or(self.start_time.1);

        let live_width = frame.width();
        let live_height = frame.height();

        let (out_width, out_height, frame_data) = match &self.crop {
            Some(cropped_area) => {
                let Some((start_x, start_y, end_x, end_y)) =
                    crop_bounds(cropped_area, live_width, live_height)
                else {
                    return Ok(());
                };

                let cropped_buffer = match frame.buffer_crop(start_x, start_y, end_x, end_y) {
                    Ok(buffer) => buffer,
                    Err(error) => {
                        eprintln!("Failed to crop frame buffer: {error}");
                        return Ok(());
                    }
                };

                let out_w = end_x - start_x;
                let out_h = end_y - start_y;
                let needed = (out_w as usize) * (out_h as usize) * 4;
                let mut buf = self.take_spare_buf(needed);
                let data = if cropped_buffer.has_padding() {
                    let _ = cropped_buffer.as_nopadding_buffer(&mut buf);
                    buf
                } else {
                    let mut scratch = Vec::new();
                    let bytes = cropped_buffer.as_nopadding_buffer(&mut scratch);
                    buf.extend_from_slice(bytes);
                    buf
                };
                (out_w as i32, out_h as i32, data)
            }
            None => {
                if live_width == 0 || live_height == 0 {
                    return Ok(());
                }
                let frame_buffer = match frame.buffer() {
                    Ok(buffer) => buffer,
                    Err(error) => {
                        eprintln!("Failed to read full frame buffer: {error}");
                        return Ok(());
                    }
                };

                let needed = (live_width as usize) * (live_height as usize) * 4;
                let mut buf = self.take_spare_buf(needed);
                let data = if frame_buffer.has_padding() {
                    let _ = frame_buffer.as_nopadding_buffer(&mut buf);
                    buf
                } else {
                    let mut scratch = Vec::new();
                    let bytes = frame_buffer.as_nopadding_buffer(&mut scratch);
                    buf.extend_from_slice(bytes);
                    buf
                };
                (live_width as i32, live_height as i32, data)
            }
        };

        let bgr_frame = BGRAFrame {
            display_time,
            width: out_width,
            height: out_height,
            data: frame_data,
        };

        if let Err(mpsc::TrySendError::Full(Frame::Video(VideoFrame::BGRA(dropped)))) =
            self.tx.try_send(Frame::Video(VideoFrame::BGRA(bgr_frame)))
        {
            self.spare_buf = Some(dropped.data);
        }
        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        self.error_flag.store(true, Ordering::Release);
        Ok(())
    }
}

impl WCStream {
    pub fn start_capture(&mut self) -> Result<(), CapturerBuildError> {
        if self.capture_control.is_some() {
            return Ok(());
        }

        let settings = self.settings.take().ok_or_else(|| {
            CapturerBuildError::Engine("capture stream cannot be restarted after teardown".into())
        })?;

        let started = match settings {
            Settings::Display(st) => Capturer::start_free_threaded(st),
            Settings::Window(st) => Capturer::start_free_threaded(st),
        };
        let capture_control =
            started.map_err(|error| CapturerBuildError::Engine(error.to_string()))?;

        if let Some(audio_stream) = &self.audio_stream {
            let _ = audio_stream.ctrl_tx.send(AudioStreamControl::Start);
        }

        self.capture_control = Some(capture_control);
        Ok(())
    }

    pub fn stop_capture(&mut self) {
        if let Some(capture_control) = self.capture_control.take() {
            let _ = capture_control.stop();
        }
        // Drop any unstarted settings so the held `FrameSender` disconnects.
        self.settings = None;

        if let Some(audio_stream) = &self.audio_stream {
            let _ = audio_stream.ctrl_tx.send(AudioStreamControl::Stop);
        }
    }
}

// `Clone` is required by the `GraphicsCaptureApiHandler` flags contract; no
// `Debug` for the same reason as `Capturer` above.
#[derive(Clone)]
struct FlagStruct {
    pub tx: FrameSender,
    /// Optional explicit crop rect (`None` captures full live frame dimensions).
    pub crop: Option<Area>,
    /// Producer-side pacing, from `Options.fps` (see `Capturer::min_interval`).
    pub min_interval: Duration,
    /// Shared stop/error flag flipped in `on_closed`.
    pub error_flag: Arc<AtomicBool>,
}

#[derive(Debug, thiserror::Error)]
pub enum CreateCapturerError {
    #[error("Failed to get the default audio device configuration: {0}")]
    AudioStreamConfig(#[source] cpal::Error),
    #[error("Failed to build the audio input stream: {0}")]
    BuildAudioStream(#[source] cpal::Error),
    /// The audio thread exited without reporting whether it built its stream
    /// (`ready_rx` disconnected). This used to be `panic!("Audio spawn
    /// panicked")` in `create_capturer`; a dead audio device must degrade to
    /// an error the caller can handle, not a process abort.
    #[error("The audio capture thread exited before it finished initialising")]
    AudioThreadExited,
}

/// Validate an explicit crop rect against the live WGC frame dimensions.
///
/// Returns `None` when the requested crop is empty or falls outside the live
/// frame (for example right after a resolution shrink or monitor rotation).
fn crop_bounds(area: &Area, live_width: u32, live_height: u32) -> Option<(u32, u32, u32, u32)> {
    let start_x = area.origin.x.max(0.0) as u32;
    let start_y = area.origin.y.max(0.0) as u32;
    let end_x = (area.origin.x + area.size.width).max(0.0) as u32;
    let end_y = (area.origin.y + area.size.height).max(0.0) as u32;
    if end_x <= start_x || end_y <= start_y || end_x > live_width || end_y > live_height {
        return None;
    }
    Some((start_x, start_y, end_x, end_y))
}

/// Map `Options.fps` to the OS-side Graphics Capture throttle.
/// fps >= 1 requests a custom minimum interval; fps == 0 leaves the default.
fn minimum_update_interval(fps: u32) -> MinimumUpdateIntervalSettings {
    if fps >= 1 {
        MinimumUpdateIntervalSettings::Custom(Duration::from_secs_f32(1.0 / fps as f32))
    } else {
        MinimumUpdateIntervalSettings::Default
    }
}

pub fn create_capturer(
    options: &Options,
    tx: FrameSender,
    error_flag: Arc<AtomicBool>,
) -> Result<WCStream, CreateCapturerError> {
    let target = options
        .target
        .clone()
        .unwrap_or_else(|| Target::Display(targets::get_main_display()));

    let color_format = match options.output_type {
        FrameType::BGRAFrame => ColorFormat::Bgra8,
        _ => ColorFormat::Rgba8,
    };

    let show_cursor = match options.show_cursor {
        true => CursorCaptureSettings::WithCursor,
        false => CursorCaptureSettings::WithoutCursor,
    };

    let draw_border = if GraphicsCaptureApi::is_border_settings_supported().unwrap_or(false) {
        if options.show_highlight {
            DrawBorderSettings::WithBorder
        } else {
            DrawBorderSettings::WithoutBorder
        }
    } else {
        DrawBorderSettings::Default
    };

    let minimum_update_interval = minimum_update_interval(options.fps);
    // The OS-side hint above is best-effort (Windows delivers on content
    // change regardless), so the handler enforces the same rate itself —
    // see `Capturer::min_interval`. `fps == 0` means unthrottled, preserving
    // the old behaviour for callers that drain as fast as they can.
    let min_interval = if options.fps >= 1 {
        Duration::from_secs_f32(1.0 / options.fps as f32)
    } else {
        Duration::ZERO
    };

    // TODO(dirty-regions): `DirtyRegionSettings::Default` reports no dirty
    // regions, so every delivered frame is treated as full-screen and pays a
    // full GPU staging copy + CPU depad even when nothing moved.
    // `DirtyRegionSettings::ReportAndRender` (plus
    // `GraphicsCaptureApi::is_dirty_region_supported()` at runtime and
    // `WCFrame::dirty_regions()` in `on_frame_arrived`) would let us crop to
    // the changed rect and skip unchanged frames entirely: a large GPU read-
    // back + CPU cost cut on mostly-static screens. `ReportOnly` is the
    // cheaper half (report, still full-render). Enabling it must be opt-in
    // via a new `Options` field (e.g. `dirty_region: bool`) — `Options` lives
    // in `crate::capturer` and is owned by another agent, so the flag cannot
    // be added from this file.
    let explicit_crop = options.crop_area.as_ref().map(|_| get_crop_area(options));

    let settings = match target {
        Target::Display(display) => Settings::Display(WCSettings::new(
            WCMonitor::from_raw_hmonitor(display.raw_handle as *mut _),
            show_cursor,
            draw_border,
            SecondaryWindowSettings::Default,
            minimum_update_interval,
            DirtyRegionSettings::Default,
            color_format,
            FlagStruct {
                tx: tx.clone(),
                crop: explicit_crop.clone(),
                min_interval,
                error_flag: error_flag.clone(),
            },
        )),
        Target::Window(window) => Settings::Window(WCSettings::new(
            WCWindow::from_raw_hwnd(window.raw_handle as *mut _),
            show_cursor,
            draw_border,
            SecondaryWindowSettings::Default,
            minimum_update_interval,
            DirtyRegionSettings::Default,
            color_format,
            FlagStruct {
                tx: tx.clone(),
                crop: explicit_crop,
                min_interval,
                error_flag,
            },
        )),
    };

    let audio_stream = if options.captures_audio {
        let (ctrl_tx, ctrl_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();

        spawn_audio_stream(tx, ready_tx, ctrl_rx);

        match ready_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return Err(error),
            Err(_) => return Err(CreateCapturerError::AudioThreadExited),
        }

        Some(AudioStreamHandle { ctrl_tx })
    } else {
        None
    };

    Ok(WCStream {
        settings: Some(settings),
        capture_control: None,
        audio_stream,
    })
}

pub fn get_output_frame_size(options: &Options) -> [u32; 2] {
    let _target = options
        .target
        .clone()
        .unwrap_or_else(|| Target::Display(targets::get_main_display()));

    let crop_area = get_crop_area(options);

    let mut output_width = (crop_area.size.width) as u32;
    let mut output_height = (crop_area.size.height) as u32;

    match options.output_resolution {
        Resolution::Captured => {}
        _ => {
            let [resolved_width, resolved_height] = options
                .output_resolution
                .value((crop_area.size.width as f32) / (crop_area.size.height as f32));
            // 1280 x 853
            output_width = cmp::min(output_width, resolved_width);
            output_height = cmp::min(output_height, resolved_height);
        }
    }

    output_width -= output_width % 2;
    output_height -= output_height % 2;

    [output_width, output_height]
}

fn get_absolute_value(value: f64, _scale_factor: f64) -> f64 {
    let value = (value).floor();
    value + value % 2.0
}

pub fn get_crop_area(options: &Options) -> Area {
    if let Some(val) = options.crop_area.as_ref() {
        // WINDOWS: limit values [input-width, input-height] = [146, 50]
        return Area {
            origin: Point {
                x: get_absolute_value(val.origin.x, 1.0),
                y: get_absolute_value(val.origin.y, 1.0),
            },
            size: Size {
                width: get_absolute_value(val.size.width, 1.0),
                height: get_absolute_value(val.size.height, 1.0),
            },
        };
    }

    let target = options
        .target
        .clone()
        .unwrap_or_else(|| Target::Display(targets::get_main_display()));

    let (width, height) = targets::get_target_dimensions(&target);

    Area {
        origin: Point { x: 0.0, y: 0.0 },
        size: Size {
            width: width as f64,
            height: height as f64,
        },
    }
}

struct AudioStreamHandle {
    ctrl_tx: mpsc::Sender<AudioStreamControl>,
}

#[derive(Debug)]
enum AudioStreamControl {
    Start,
    Stop,
}

/// Payload pushed from the cpal callback to the audio thread: raw input bytes
/// plus the capture timestamp.
///
/// The `cpal::InputCallbackInfo` used to ride along too, but the consumer
/// discarded it (`_info`) — it was cloned (allocating) on the realtime audio
/// thread for nothing, and the timestamp is taken separately.
type AudioSamplePayload = Result<(Vec<u8>, SystemTime), cpal::Error>;

/// Bound on blocks queued between the cpal callback and the audio thread.
///
/// The callback must never block, so the channel has to be bounded and
/// drained with `try_send` (dropping on `Full`): an unbounded channel would
/// grow without limit if the audio thread ever stalls behind the bounded
/// frame queue. Sized in callback blocks, not seconds: 8 blocks is ~80ms of
/// audio for a typical 10ms WASAPI block, well above the consumer's 100ms
/// poll interval, so in practice only a stalled consumer drops anything.
const AUDIO_QUEUE_CAP: usize = 8;

fn build_audio_stream(
    // `SyncSender` (bounded), not `Sender`: only `SyncSender::try_send`
    // exists in std, and it never blocks — exactly what a device callback
    // needs. `Sender::send` would allocate a queue node per block.
    sample_tx: mpsc::SyncSender<AudioSamplePayload>,
) -> Result<(cpal::Stream, cpal::SupportedStreamConfig), CreateCapturerError> {
    let host = cpal::default_host();
    let output_device =
        host.default_output_device()
            .ok_or(CreateCapturerError::AudioStreamConfig(
                cpal::ErrorKind::DeviceNotAvailable.into(),
            ))?;
    let supported_config = output_device
        .default_output_config()
        .map_err(CreateCapturerError::AudioStreamConfig)?;
    let config = supported_config.into();

    let stream = output_device
        .build_input_stream_raw(
            config,
            supported_config.sample_format(),
            {
                let sample_tx = sample_tx.clone();
                move |data, _info: &cpal::InputCallbackInfo| {
                    // Realtime-safety: this runs on a cpal/C audio thread, so
                    // a panic unwinds across the FFI callback boundary and
                    // aborts the process. `send(...).unwrap()` did exactly
                    // that whenever the consumer was gone. `try_send` never
                    // blocks and never panics: on `Full`/`Disconnected` we
                    // just drop this block.
                    //
                    // TODO(rt): `data.bytes().to_vec()` still allocates once
                    // per callback. A lock-free ring buffer (`rtrb` or
                    // `ringbuf`) drained by the audio thread is the fix; that
                    // needs a new dependency, so it is out of scope here.
                    let _ = sample_tx.try_send(Ok((data.bytes().to_vec(), SystemTime::now())));
                }
            },
            move |error| {
                // Same rule on the device-error path: never panic in a
                // callback, drop the error if the audio thread is gone.
                let _ = sample_tx.try_send(Err(error));
            },
            None,
        )
        .map_err(CreateCapturerError::BuildAudioStream)?;

    Ok((stream, supported_config))
}

fn spawn_audio_stream(
    tx: FrameSender,
    ready_tx: Sender<Result<(), CreateCapturerError>>,
    ctrl_rx: Receiver<AudioStreamControl>,
) {
    std::thread::spawn(move || {
        let (sample_tx, sample_rx) = mpsc::sync_channel(AUDIO_QUEUE_CAP);

        let res = build_audio_stream(sample_tx);

        let (stream, config) = match res {
            Ok(stream) => {
                let _ = ready_tx.send(Ok(()));
                stream
            }
            Err(e) => {
                let _ = ready_tx.send(Err(e));
                return;
            }
        };

        let Ok(ctrl) = ctrl_rx.recv() else {
            return;
        };

        match ctrl {
            AudioStreamControl::Start => {
                // `play()` fails when the device was removed or claimed
                // between build and start. Log and keep the control loop
                // alive so a later `Stop` still works; do not panic inside a
                // capture-adjacent thread.
                if let Err(error) = stream.play() {
                    eprintln!("Failed to start the audio stream: {error}");
                }
            }
            AudioStreamControl::Stop => {
                return;
            }
        }

        let audio_format = AudioFormat::from(config.sample_format());

        loop {
            match ctrl_rx.try_recv() {
                Ok(AudioStreamControl::Stop) => return,
                Ok(_) | Err(mpsc::TryRecvError::Empty) => {}
                Err(_) => return,
            };

            let (data, timestamp) = match sample_rx.recv_timeout(Duration::from_millis(100)) {
                Ok(Ok(payload)) => payload,
                Ok(Err(error)) => {
                    // A device-level error ends this stream (as before), but
                    // log it instead of dropping it silently.
                    eprintln!("Audio stream error: {error}");
                    return;
                }
                Err(RecvTimeoutError::Timeout) => {
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => return,
            };

            let sample_count =
                data.len() / (audio_format.sample_size() * config.channels() as usize);
            let frame = AudioFrame::new(
                audio_format,
                config.channels(),
                false,
                data,
                sample_count,
                config.sample_rate(),
                timestamp,
            );

            // Bounded queue: drop audio when a slow consumer is behind;
            // stop only when the receiver is gone.
            if let Err(mpsc::TrySendError::Disconnected(_)) = tx.try_send(Frame::Audio(frame)) {
                return;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(x: f64, y: f64, width: f64, height: f64) -> Area {
        Area {
            origin: Point { x, y },
            size: Size { width, height },
        }
    }

    #[test]
    fn crop_bounds_accepts_rect_inside_live_frame() {
        assert_eq!(
            crop_bounds(&area(10.0, 20.0, 100.0, 200.0), 1920, 1080),
            Some((10, 20, 110, 220))
        );
    }

    #[test]
    fn crop_bounds_rejects_rect_exceeding_shrunk_or_rotated_frame() {
        // Simulates a 1920x1080 crop when the display shrinks to 1280x720 or rotates to 1080x1920.
        assert_eq!(
            crop_bounds(&area(0.0, 0.0, 1920.0, 1080.0), 1280, 720),
            None
        );
        assert_eq!(
            crop_bounds(&area(0.0, 0.0, 1920.0, 1080.0), 1080, 1920),
            None
        );
    }

    #[test]
    fn crop_bounds_rejects_empty_rect() {
        assert_eq!(crop_bounds(&area(0.0, 0.0, 0.0, 100.0), 1920, 1080), None);
        assert_eq!(
            crop_bounds(&area(10.0, 10.0, -5.0, 100.0), 1920, 1080),
            None
        );
    }
}
