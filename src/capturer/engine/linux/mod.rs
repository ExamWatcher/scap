use std::{
    mem::size_of,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, Receiver, SyncSender, sync_channel},
    },
    thread::JoinHandle,
    time::SystemTime,
};

use pipewire as pw;
use pw::{
    context::ContextBox,
    main_loop::MainLoopBox,
    properties::properties,
    spa::{
        self,
        param::{
            ParamType,
            format::{FormatProperties, MediaSubtype, MediaType},
            video::VideoFormat,
        },
        pod::{Pod, Property},
        sys::{SPA_META_Header, SPA_PARAM_META_size, SPA_PARAM_META_type, spa_buffer},
        utils::{Direction, SpaTypes},
    },
    stream::{Stream, StreamState},
};

use crate::{
    capturer::{FrameSender, Options},
    frame::{BGRAFrame, Frame, VideoFrame},
};

use self::{
    error::LinCapError,
    portal::{ScreenCastPortal, SourceKind},
};

mod error;
mod portal;
mod x11;

/// Depth of the raw-frame hand-off between the PipeWire loop thread and the
/// conversion worker. One slot keeps a frame queued while the worker converts
/// the previous one, cutting peak pinned raw-frame memory in half (saves ~8.3 MB
/// at 1080p and ~33 MB at 4K) when a consumer lags.
const RAW_QUEUE_CAP: usize = 1;

/// Capacity of the recycled buffer pool returned from `conversion_worker` to
/// the PipeWire loop thread (1 in-flight + 1 queued).
const RECYCLE_POOL_CAP: usize = RAW_QUEUE_CAP + 1;

/// Per-capturer shared state.
///
/// Everything the PipeWire loop thread, the conversion worker and the owning
/// `LinuxCapturer` have to agree on lives in one `Arc` instead of a pair of
/// process-wide statics. That matters twice over: two capturers can never see
/// each other's flags, and a stop/start cycle starts from a clean slate instead
/// of inheriting the previous cycle's "stream errored" bit. (The one-capturer
/// limit that remains is the portal's, not the engine's.)
struct State {
    phase: Mutex<Phase>,
    /// Signalled on every `Phase` change. This is the start/stop handshake that
    /// replaces the old `while state == 0 { sleep(10ms) }` busy-wait: startup
    /// costs zero wakeups and shutdown is immediate.
    changed: Condvar,
    /// Set by `on_state_changed` when PipeWire reports `StreamState::Error`.
    stream_error: AtomicBool,
}

struct Phase {
    /// `start_capture` was called.
    started: bool,
    /// `stop_capture` was called (or the loop thread is already tearing down).
    stop: bool,
    /// Raw `pw_main_loop` pointer while the loop thread owns a live one.
    ///
    /// Stored as `usize` because `MainLoopBox` is neither `Send` nor `Sync`; the
    /// only thing ever done with it is the non-blocking, thread-safe
    /// `pw_main_loop_quit` (it just signals the loop's eventfd). It is published
    /// and withdrawn under `phase`, and readers dereference it only while
    /// holding that same lock, so the loop thread can never have destroyed the
    /// main loop in between.
    loop_ptr: Option<usize>,
}

impl State {
    fn new() -> Self {
        Self {
            phase: Mutex::new(Phase {
                started: false,
                stop: false,
                loop_ptr: None,
            }),
            changed: Condvar::new(),
            stream_error: AtomicBool::new(false),
        }
    }

    /// Lock `phase`, recovering from poisoning instead of panicking: a panic on
    /// the PipeWire thread must not cascade into a panic in `stop_capture`.
    fn lock(&self) -> std::sync::MutexGuard<'_, Phase> {
        self.phase
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn notify(&self) {
        self.changed.notify_all();
    }

    /// Park the loop thread until `start_capture` or `stop_capture` runs.
    fn wait_for_start(&self) {
        let mut phase = self.lock();
        while !phase.started && !phase.stop {
            phase = self
                .changed
                .wait(phase)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    /// Should the main loop keep iterating?
    fn running(&self) -> bool {
        let phase = self.lock();
        phase.started && !phase.stop
    }

    fn stream_failed(&self) -> bool {
        self.stream_error.load(Ordering::Relaxed)
    }

    /// Publish the main loop so `stop_capture` / `signal_stream_error` can wake a
    /// blocked `iterate()`. Called by the loop thread once the stream exists.
    fn publish_loop(&self, ptr: usize) {
        self.lock().loop_ptr = Some(ptr);
    }

    /// Withdraw the main loop *before* the `MainLoopBox` is dropped. Runs on the
    /// loop thread, from a `Drop` guard so that early returns and panics cannot
    /// leave a dangling pointer behind.
    fn withdraw_loop(&self) {
        let mut phase = self.lock();
        phase.loop_ptr = None;
        phase.stop = true;
        drop(phase);
        self.notify();
    }

    /// `start_capture`: hand control to the loop thread.
    fn start(&self) {
        self.lock().started = true;
        self.notify();
    }

    /// `stop_capture`: ask the loop thread to finish and wake it immediately.
    fn request_stop(&self) {
        let mut phase = self.lock();
        phase.stop = true;
        quit_if_published(&phase);
        drop(phase);
        self.notify();
    }

    /// Record a PipeWire stream error and leave the main loop. Previously this
    /// was only *observed* by a 100 ms poll; now the loop is woken at once, so
    /// `Timeout::Infinite` cannot hang on a dead stream.
    fn signal_stream_error(&self) {
        self.stream_error.store(true, Ordering::Relaxed);
        let mut phase = self.lock();
        phase.stop = true;
        quit_if_published(&phase);
        drop(phase);
        self.notify();
    }
}

/// Ask the published main loop to leave `iterate()`.
///
/// Takes the guard rather than the pointer so the borrow checker ties the call
/// to a held `Phase` lock: the loop thread withdraws the pointer under that same
/// lock before destroying the main loop, so the pointer cannot go stale here.
/// `quit()` only signals the loop's eventfd, so it never blocks — holding the
/// lock across it keeps the section short.
fn quit_if_published(phase: &Phase) {
    if let Some(ptr) = phase.loop_ptr {
        // SAFETY: see `Phase::loop_ptr` — published by the loop thread, read
        // only under `Phase`'s lock, and never destroyed while it is published.
        unsafe { quit_main_loop(ptr) };
    }
}

/// Wake a blocked `iterate()` on the main loop at `ptr`.
///
/// # Safety
/// `ptr` must be a live `pw_main_loop` published under `State::phase` and only
/// read while that lock is held (see `Phase::loop_ptr`).
unsafe fn quit_main_loop(ptr: usize) {
    // `MainLoop` is `#[repr(transparent)]` over `pw_sys::pw_main_loop`, so the
    // raw pointer cast back to `&MainLoop` is the same trick the pipewire crate
    // uses internally for `Loop`. `pw_main_loop_quit` only signals the loop's
    // eventfd: it takes no callback context, blocks on nothing and is safe to
    // call from any thread — that is what lets `stop_capture` return promptly
    // instead of waiting for a poll timeout.
    let main_loop = unsafe { &*(ptr as *const pw::main_loop::MainLoop) };
    main_loop.quit();
}

/// Guards the published main-loop pointer: dropped (including while unwinding)
/// before the `MainLoopBox` itself, because it is declared after it.
struct LoopGuard<'a>(&'a State);

impl Drop for LoopGuard<'_> {
    fn drop(&mut self) {
        self.0.withdraw_loop();
    }
}

/// Pixel formats offered to PipeWire, the preferred one first. Every entry must
/// be one [`convert_to_bgra`] handles: a format offered here but not converted
/// there would let the compositor pick a stream whose every frame is dropped.
///
/// BGRA leads because it is the layout `VideoFrame::BGRA` already wants, so a
/// compositor that honours it (KDE and GNOME both can) costs us zero conversion
/// work. The rest stay as fallbacks and are converted on the worker thread.
const OFFERED_VIDEO_FORMATS: [VideoFormat; 4] = [
    VideoFormat::BGRA,
    VideoFormat::RGB,
    VideoFormat::RGBx,
    VideoFormat::BGRx,
];

/// The `EnumFormat` choice for [`OFFERED_VIDEO_FORMATS`].
fn offered_video_formats() -> pw::spa::pod::Value {
    let [default, alternatives @ ..] = OFFERED_VIDEO_FORMATS;
    pw::spa::pod::Value::Choice(pw::spa::pod::ChoiceValue::Id(pw::spa::utils::Choice(
        pw::spa::utils::ChoiceFlags::empty(),
        pw::spa::utils::ChoiceEnum::Enum {
            default: pw::spa::utils::Id(default.as_raw()),
            alternatives: alternatives
                .iter()
                .map(|format| pw::spa::utils::Id(format.as_raw()))
                .collect(),
        },
    )))
}

struct ListenerUserData {
    /// Hand-off to the conversion worker; bounded, never blocked on.
    pub raw_tx: SyncSender<RawFrame>,
    /// Recycled raw/dropped frame buffers returned from `conversion_worker`.
    pub recycle_rx: Receiver<Vec<u8>>,
    /// Single spare buffer kept on the loop thread if `raw_tx` ever reports `Full`.
    pub spare_buf: Option<Vec<u8>>,
    /// Number of raw frames currently queued in `raw_tx` (single producer, single consumer).
    pub pending_raw: Arc<AtomicUsize>,
    pub format: spa::param::video::VideoInfoRaw,
    pub state: Arc<State>,
}

/// Record the negotiated format when PipeWire reports a raw video `Format`
/// param. Every other param is ignored.
fn on_param_changed(user_data: &mut ListenerUserData, id: u32, param: Option<&Pod>) {
    let Some(param) = param else {
        return;
    };
    if id != pw::spa::param::ParamType::Format.as_raw() {
        return;
    }
    let (media_type, media_subtype) = match pw::spa::param::format_utils::parse_format(param) {
        Ok(v) => v,
        Err(_) => return,
    };

    if media_type != MediaType::Video || media_subtype != MediaSubtype::Raw {
        return;
    }

    // Parse into a copy and commit only on success. `VideoInfoRaw::parse`
    // writes through `&mut self`, so applying it in place would leave a
    // half-parsed format behind on a malformed param; instead we keep the last
    // format we understood and keep serving frames in it. Never panic here:
    // this runs on the PipeWire loop thread.
    let mut candidate = user_data.format;
    match candidate.parse(param) {
        Ok(_) => user_data.format = candidate,
        Err(error) => {
            eprintln!("pipewire: could not parse format param ({error:?}); keeping previous format")
        }
    }
}

/// Stop the capture loop when the stream enters the error state.
fn on_state_changed(state: &State, new: StreamState) {
    if let StreamState::Error(e) = new {
        eprintln!("pipewire: State changed to error({e})");
        state.signal_stream_error();
    }
}

/// Bytes needed for one tightly packed frame in `format`, plus the size of the
/// BGRA frame we will hand downstream.
///
/// `None` for a layout we cannot convert, or for nonsense dimensions: the caller
/// drops the frame rather than guessing an allocation size. This is the length
/// gate that runs *before* the single allocation we make per frame.
fn layout_lengths(format: VideoFormat, width: u32, height: u32) -> Option<(usize, usize)> {
    let bytes_per_pixel = match format {
        VideoFormat::BGRA | VideoFormat::RGBx | VideoFormat::BGRx | VideoFormat::xBGR => 4,
        VideoFormat::RGB => 3,
        _ => return None,
    };
    // Also reject dimensions that cannot round-trip to the `i32` width/height
    // fields of `BGRAFrame`; a compositor never serves these, so dropping beats
    // a silently negative size downstream.
    if width == 0 || height == 0 || width > i32::MAX as u32 || height > i32::MAX as u32 {
        return None;
    }
    let pixels = (width as usize).checked_mul(height as usize)?;
    Some((pixels.checked_mul(bytes_per_pixel)?, pixels * 4))
}

/// One frame copied out of a mapped PipeWire buffer, still in the negotiated
/// layout. Conversion happens on the worker thread.
struct RawFrame {
    data: Vec<u8>,
    format: VideoFormat,
    width: u32,
    height: u32,
    display_time: SystemTime,
}

/// Take a reusable buffer matching `source_len` from `spare` or `recycle_rx`,
/// shrinking excessively oversized buffers so a resolution drop does not pin
/// stale high-resolution memory.
#[inline]
fn take_recycled_buf(
    source_len: usize,
    recycle_rx: Option<&Receiver<Vec<u8>>>,
    spare: Option<&mut Option<Vec<u8>>>,
) -> Option<Vec<u8>> {
    let mut buf = spare
        .and_then(Option::take)
        .or_else(|| recycle_rx.and_then(|rx| rx.try_recv().ok()))?;
    buf.clear();
    if buf.capacity() > source_len.saturating_mul(2) {
        buf.shrink_to(source_len);
    }
    Some(buf)
}

/// Convert one copied raw frame to BGRA.
///
/// For 4bpp formats (`BGRA`, `RGBx`, `BGRx`, `xBGR`), conversion runs in-place
/// inside `raw.data` with zero extra allocation. For 3bpp `RGB`, forward SIMD
/// fills `spare_out` (if present and large enough) or a new `Vec`, and the
/// source buffer is optionally returned to `recycle_tx` so the PipeWire loop
/// thread avoids repeated 6+ MB allocations.
#[cfg_attr(feature = "hotpath", hotpath::measure)]
fn convert_to_bgra_with_pool(
    raw: RawFrame,
    recycle_tx: Option<&SyncSender<Vec<u8>>>,
    spare_out: Option<&mut Option<Vec<u8>>>,
) -> Option<Vec<u8>> {
    let (_, out_len) = layout_lengths(raw.format, raw.width, raw.height)?;
    let RawFrame {
        mut data, format, ..
    } = raw;
    let bgra = match format {
        // Identity: the compositor served exactly what `VideoFrame::BGRA`
        // wants, so the mandatory copy becomes the result and a whole
        // full-frame pass disappears.
        VideoFormat::BGRA => data,
        VideoFormat::RGBx => {
            let n = crate::frame::rgbx_to_bgra_in_place(&mut data);
            data.truncate(n);
            data
        }
        VideoFormat::RGB => {
            let mut out = match spare_out.and_then(Option::take) {
                Some(mut buf) => {
                    buf.clear();
                    if buf.capacity() > out_len.saturating_mul(2) {
                        buf.shrink_to(out_len);
                    }
                    buf.reserve(out_len);
                    buf
                }
                None => Vec::with_capacity(out_len),
            };
            crate::frame::rgb_to_bgra_into(&data, &mut out);
            if let Some(tx) = recycle_tx {
                let _ = tx.try_send(data);
            }
            out
        }
        VideoFormat::xBGR => {
            let n = crate::frame::xbgr_to_bgra_in_place(&mut data);
            data.truncate(n);
            data
        }
        VideoFormat::BGRx => {
            let n = crate::frame::bgrx_to_bgra_in_place(&mut data);
            data.truncate(n);
            data
        }
        // `layout_lengths` rejected everything else above.
        _ => return None,
    };
    // Drop rather than forward a short/long frame if a helper ever disagreed
    // with `out_len`: a consumer indexing this data would panic otherwise.
    (bgra.len() == out_len).then_some(bgra)
}

#[cfg(test)]
fn convert_to_bgra(raw: RawFrame) -> Option<Vec<u8>> {
    convert_to_bgra_with_pool(raw, None, None)
}

/// The conversion worker: owns all the per-pixel work and the frame send.
///
/// Runs off the PipeWire loop thread so a slow conversion can never stall the
/// loop and starve it of buffers ("Out of buffers"). Retires when `recv()`
/// returns `Err`, i.e. once the loop thread (the only raw sender) is gone.
#[cfg_attr(feature = "hotpath", hotpath::measure)]
fn conversion_worker(
    rx: Receiver<RawFrame>,
    recycle_tx: SyncSender<Vec<u8>>,
    pending_raw: Arc<AtomicUsize>,
    tx: FrameSender,
) {
    let mut spare_out: Option<Vec<u8>> = None;
    while let Ok(raw) = rx.recv() {
        pending_raw.fetch_sub(1, Ordering::Release);
        let (width, height, format, display_time) =
            (raw.width, raw.height, raw.format, raw.display_time);
        let Some(data) = convert_to_bgra_with_pool(raw, Some(&recycle_tx), Some(&mut spare_out))
        else {
            eprintln!("frame format/size mismatch; dropping frame");
            continue;
        };
        let frame = Frame::Video(VideoFrame::BGRA(BGRAFrame {
            display_time,
            width: width as i32,
            height: height as i32,
            data,
        }));
        // Bounded queue: `try_send` + drop-on-full so a slow consumer can never
        // OOM. PipeWire's `VideoMaxFramerate` is advisory and the compositor may
        // ignore it, so this drop is the real guard. Recycle dropped frame
        // buffers immediately so a lagging consumer incurs zero steady-state
        // allocations or page faults across every pixel format.
        match tx.try_send(frame) {
            Ok(()) => {}
            Err(mpsc::TrySendError::Full(Frame::Video(VideoFrame::BGRA(dropped)))) => {
                if format == VideoFormat::RGB {
                    spare_out = Some(dropped.data);
                } else {
                    let _ = recycle_tx.try_send(dropped.data);
                }
            }
            Err(mpsc::TrySendError::Full(_)) => {}
            Err(mpsc::TrySendError::Disconnected(_)) => {
                eprintln!("frame receiver disconnected");
                break;
            }
        }
    }
}

/// Copy the frame out of a dequeued buffer's first data plane.
///
/// `None` drops the frame: no `spa_buffer`, no data plane, a layout we cannot
/// convert, or a plane whose size disagrees with the negotiated format.
///
/// # Safety
/// `buffer` must be null or a valid `spa_buffer` whose first `spa_data` (if
/// `n_datas > 0`) is valid, with `data` null or readable for `maxsize` bytes.
unsafe fn copy_frame(
    buffer: *mut spa_buffer,
    info: &spa::param::video::VideoInfoRaw,
    recycle_rx: Option<&Receiver<Vec<u8>>>,
    spare_buf: Option<&mut Option<Vec<u8>>>,
) -> Option<RawFrame> {
    if buffer.is_null() || unsafe { (*buffer).n_datas } < 1 {
        return None;
    }

    // The buffer's own timestamp (spa_meta_header.pts) is a PipeWire monotonic
    // nanosecond count since an arbitrary reference — not wall-clock.
    // display_time's SystemTime contract is wall-clock, so we use
    // SystemTime::now() here (matches what the macOS and Windows
    // engines do today).
    let display_time = SystemTime::now();

    let size = info.size();
    let (width, height) = (size.width, size.height);
    let format = info.format();
    // Validate before allocating. Anything outside the negotiated set,
    // or a buffer whose data plane is not exactly `w*h*bpp` (stride-
    // padded rows would skew the image), drops the frame — never a panic
    // on the PipeWire thread, and the caller re-queues the buffer.
    let Some((source_len, _)) = layout_lengths(format, width, height) else {
        eprintln!("unsupported pipewire frame format ({format:?}); dropping frame");
        return None;
    };
    let data_ptr = unsafe { (*(*buffer).datas).data as *const u8 };
    let maxsize = unsafe { (*(*buffer).datas).maxsize as usize };
    if data_ptr.is_null() || maxsize != source_len {
        eprintln!(
            "frame buffer ({maxsize} bytes) does not match {width}x{height} {format:?} \
             ({source_len} bytes); dropping frame"
        );
        return None;
    }

    let src = unsafe { std::slice::from_raw_parts(data_ptr, source_len) };
    let data = match take_recycled_buf(source_len, recycle_rx, spare_buf) {
        Some(mut buf) => {
            buf.extend_from_slice(src);
            buf
        }
        None => src.to_vec(),
    };
    Some(RawFrame {
        data,
        format,
        width,
        height,
        display_time,
    })
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
fn process_callback(stream: &Stream, user_data: &mut ListenerUserData) {
    let buffer = unsafe { stream.dequeue_raw_buffer() };
    if buffer.is_null() {
        // Nothing was dequeued, so there is nothing to give back:
        // `pw_stream_queue_buffer` dereferences its argument.
        eprintln!("Out of buffers");
        return;
    }

    // Backpressure fast path: when the raw hand-off queue is already full,
    // return the SPA buffer immediately without allocating or copying a full
    // frame only to drop it on `try_send`.
    if user_data.pending_raw.load(Ordering::Acquire) < RAW_QUEUE_CAP {
        // The only work on this thread: one copy of the raw bytes, because
        // the mapping dies at `queue_raw_buffer` below while the worker needs
        // owned memory. Everything else — colour conversion, `Frame`
        // construction, the downstream send — happens on the worker.
        //
        // SAFETY: `buffer` is the live buffer just dequeued, and it is only handed
        // back to the stream after the copy.
        if let Some(raw) = unsafe {
            copy_frame(
                (*buffer).buffer,
                &user_data.format,
                Some(&user_data.recycle_rx),
                Some(&mut user_data.spare_buf),
            )
        } {
            // Increment before `try_send` so the worker can never decrement
            // before we increment (single producer, single consumer).
            user_data.pending_raw.fetch_add(1, Ordering::Release);
            match user_data.raw_tx.try_send(raw) {
                Ok(()) => {}
                Err(mpsc::TrySendError::Full(dropped)) => {
                    user_data.pending_raw.fetch_sub(1, Ordering::Release);
                    user_data.spare_buf = Some(dropped.data);
                }
                Err(mpsc::TrySendError::Disconnected(dropped)) => {
                    user_data.pending_raw.fetch_sub(1, Ordering::Release);
                    user_data.spare_buf = Some(dropped.data);
                    eprintln!("conversion worker is gone; dropping frame");
                }
            }
        }
    }

    unsafe { stream.queue_raw_buffer(buffer) };
}

// TODO: Format negotiation
fn pipewire_capturer(
    options: Options,
    raw_tx: SyncSender<RawFrame>,
    recycle_rx: Receiver<Vec<u8>>,
    pending_raw: Arc<AtomicUsize>,
    ready_sender: &SyncSender<bool>,
    stream_id: u32,
    state: Arc<State>,
) -> Result<(), LinCapError> {
    let mainloop = MainLoopBox::new(None)?;
    let context = ContextBox::new(mainloop.loop_(), None)?;
    let core = context.connect(None)?;

    let user_data = ListenerUserData {
        raw_tx,
        recycle_rx,
        spare_buf: None,
        pending_raw,
        format: Default::default(),
        state: state.clone(),
    };

    let stream = pw::stream::StreamBox::new(
        &core,
        "scap",
        properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )?;

    let _listener = stream
        .add_local_listener_with_user_data(user_data)
        .state_changed(|_, user_data, _, new| on_state_changed(&user_data.state, new))
        .param_changed(|_, user_data, id, param| on_param_changed(user_data, id, param))
        .process(process_callback)
        .register()?;

    let obj = pw::spa::pod::object!(
        pw::spa::utils::SpaTypes::ObjectParamFormat,
        pw::spa::param::ParamType::EnumFormat,
        pw::spa::pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
        pw::spa::pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        pw::spa::pod::property!(FormatProperties::VideoFormat, offered_video_formats()),
        pw::spa::pod::property!(
            FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            pw::spa::utils::Rectangle {
                // Default
                width: 128,
                height: 128,
            },
            pw::spa::utils::Rectangle {
                // Min
                width: 1,
                height: 1,
            },
            pw::spa::utils::Rectangle {
                // Max
                width: 4096,
                height: 4096,
            }
        ),
        pw::spa::pod::property!(
            FormatProperties::VideoMaxFramerate,
            Fraction,
            pw::spa::utils::Fraction {
                // fps == 0 means "OS default" (matches win/mac guards);
                // never advertise 0/1 to the compositor.
                num: options.fps.max(1),
                denom: 1
            }
        ),
    );

    let metas_obj = pw::spa::pod::object!(
        SpaTypes::ObjectParamMeta,
        ParamType::Meta,
        Property::new(
            SPA_PARAM_META_type,
            pw::spa::pod::Value::Id(pw::spa::utils::Id(SPA_META_Header))
        ),
        Property::new(
            SPA_PARAM_META_size,
            pw::spa::pod::Value::Int(size_of::<pw::spa::sys::spa_meta_header>() as i32)
        ),
    );

    let values: Vec<u8> = pw::spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &pw::spa::pod::Value::Object(obj),
    )?
    .0
    .into_inner();
    let metas_values: Vec<u8> = pw::spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &pw::spa::pod::Value::Object(metas_obj),
    )?
    .0
    .into_inner();

    // `from_bytes` is `Option`, not `Result`: a rejected pod means the
    // serializer produced something the parser will not accept. That is a
    // setup failure to report, never a panic on the PipeWire thread.
    let format_pod = pw::spa::pod::Pod::from_bytes(&values)
        .ok_or_else(|| LinCapError::new("serialized format pod is invalid".to_owned()))?;
    let metas_pod = pw::spa::pod::Pod::from_bytes(&metas_values)
        .ok_or_else(|| LinCapError::new("serialized metas pod is invalid".to_owned()))?;
    let mut params = [format_pod, metas_pod];

    stream.connect(
        Direction::Input,
        Some(stream_id),
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;

    // Publish the main loop *before* reporting readiness so `stop_capture` can
    // always wake us, then hand the pointer back through a guard so every exit
    // path (early return, error, panic) withdraws it before `mainloop` drops.
    state.publish_loop(mainloop.as_raw_ptr() as usize);
    let _loop_guard = LoopGuard(&state);

    ready_sender.send(true)?;

    // Handshake instead of the old 10 ms polling loop: park here with zero
    // wakeups until `start_capture` (or `stop_capture`).
    state.wait_for_start();

    let pw_loop = mainloop.loop_();

    // `Timeout::Infinite` is safe because every way out of this loop is an
    // explicit wakeup of the loop's eventfd: `stop_capture` calls
    // `pw_main_loop_quit` through the published pointer, and
    // `on_state_changed` does the same on `StreamState::Error` (the old
    // code needed the 100 ms poll to notice that at all). A `quit()` issued
    // before we get here leaves the eventfd signalled, so iterate() returns
    // immediately instead of sleeping forever. Tradeoff: we now depend on the
    // quit() path being reachable; if a future pipewire version made that
    // unsafe from another thread, the fallback is `Timeout::Finite(20ms)` at
    // the cost of ~50 wakeups/s while capturing.
    while state.running() && !state.stream_failed() {
        pw_loop.iterate(pw::loop_::Timeout::Infinite);
    }

    Ok(())
}

pub struct LinuxCapturer {
    capturer_join_handle: Option<JoinHandle<Result<(), LinCapError>>>,
    /// Owns the conversion worker; joined after the loop thread so the worker's
    /// `recv()` has already been disconnected by then.
    worker_join_handle: Option<JoinHandle<()>>,
    /// Per-instance state shared with the loop thread (see `State`).
    state: Arc<State>,
    // The pipewire stream is deleted when the connection is dropped.
    // That's why we keep it alive
    _connection: dbus::blocking::Connection,
}

impl LinuxCapturer {
    /// Open the portal ScreenCast session and start the PipeWire thread.
    ///
    /// Blocking: `create_stream` shows the system's screen picker and waits for the
    /// user (the portal answers cancel as an error, after its own timeout if ignored).
    /// Every failure — no D-Bus session, unsupported cursor mode, a denied or
    /// cancelled picker, a dead setup thread — is an `Err`, never a panic, so the
    /// caller decides whether and when to re-prompt. Call on a thread that may block;
    /// at most one capturer runs per process (the portal session below is global).
    pub fn new(options: &Options, tx: FrameSender) -> Result<Self, LinCapError> {
        let connection = dbus::blocking::Connection::new_session().map_err(|error| {
            LinCapError::new(format!("could not open a D-Bus session: {error}"))
        })?;
        // What the picker should offer. A portal-backed `Target::Window` means
        // "let the user pick a window", so the picker must list windows; asking
        // for a display narrows it to screens. `Either` (no target) keeps the
        // historical behaviour. If the portal cannot satisfy the request,
        // `source_kind` fails loudly instead of silently capturing a screen the
        // caller did not ask for.
        let stream_id = ScreenCastPortal::new(&connection)
            .show_cursor(options.show_cursor)?
            .source_kind(portal_source_kind(options))?
            .create_stream()
            .map_err(|error| {
                LinCapError::new(format!(
                    "screen-cast session failed (denied or cancelled?): {error}"
                ))
            })?
            .pw_node_id();

        let state = Arc::new(State::new());

        // Built here rather than inside the PipeWire thread so the handle is
        // reachable from `stop_capture`; state (engine) lives in this struct, so
        // start/stop cycles no longer share process-wide flags.
        let (raw_tx, raw_rx) = sync_channel(RAW_QUEUE_CAP);
        let (recycle_tx, recycle_rx) = sync_channel(RECYCLE_POOL_CAP);
        let pending_raw = Arc::new(AtomicUsize::new(0));
        let worker_pending = Arc::clone(&pending_raw);
        let worker_join_handle = std::thread::Builder::new()
            .name("scap-linux-bgra".to_owned())
            .spawn(move || conversion_worker(raw_rx, recycle_tx, worker_pending, tx))
            .map_err(|error| {
                LinCapError::new(format!("could not spawn conversion worker: {error}"))
            })?;

        // TODO: Fix this hack
        let options = options.clone();
        let (ready_sender, ready_recv) = sync_channel(1);
        let loop_state = state.clone();
        let capturer_join_handle = std::thread::Builder::new()
            .name("scap-linux-pw".to_owned())
            .spawn(move || {
                let res = pipewire_capturer(
                    options,
                    raw_tx,
                    recycle_rx,
                    pending_raw,
                    &ready_sender,
                    stream_id,
                    loop_state,
                );
                if res.is_err() {
                    ready_sender.send(false)?;
                }
                res
            })
            .map_err(|error| {
                LinCapError::new(format!("could not spawn pipewire thread: {error}"))
            })?;

        let ready = ready_recv
            .recv()
            .map_err(|_| LinCapError::new("capturer thread died during setup".to_owned()))?;
        if !ready {
            // The setup thread has already sent its verdict and is returning;
            // join both threads so a failed setup does not leave a detached
            // PipeWire thread (and the portal stream it holds) behind.
            let _ = capturer_join_handle.join();
            let _ = worker_join_handle.join();
            return Err(LinCapError::new(
                "pipewire thread reported setup failure".to_owned(),
            ));
        }

        Ok(Self {
            capturer_join_handle: Some(capturer_join_handle),
            worker_join_handle: Some(worker_join_handle),
            state,
            _connection: connection,
        })
    }

    pub fn start_capture(&self) {
        // Handshake only: the loop thread is parked on a condvar, so this costs
        // one wakeup instead of the old 10 ms poll while it waited for us.
        self.state.start();
    }

    pub fn stop_capture(&mut self) {
        // Wakes the loop thread immediately (`pw_main_loop_quit` on the
        // published pointer). Harmless when the thread already exited on a
        // stream error: `request_stop` only touches state, and `join` on a
        // finished thread returns at once, so this cannot hang or panic.
        self.state.request_stop();
        if let Some(handle) = self.capturer_join_handle.take() {
            match handle.join() {
                Ok(Ok(())) => {}
                Ok(Err(e)) => eprintln!("Error occured capturing: {e}"),
                Err(_) => eprintln!("capturer thread panicked"),
            }
        }
        // The loop thread held the only raw-buffer sender, and it is gone now
        // (joined or panicked, in which case unwinding dropped it), so the
        // worker's `recv()` fails and the join below cannot hang.
        if self
            .worker_join_handle
            .take()
            .is_some_and(|worker| worker.join().is_err())
        {
            eprintln!("conversion worker panicked");
        }
    }
}

impl Drop for LinuxCapturer {
    /// Tear the threads down even when the caller never calls `stop_capture`:
    /// the loop thread otherwise stays parked on the start condvar (holding the
    /// portal stream open) for the rest of the process. Idempotent — after an
    /// explicit `stop_capture` the handles are gone and `request_stop` is a
    /// no-op.
    fn drop(&mut self) {
        self.stop_capture();
    }
}

/// Which backend a capture request goes to.
///
/// The decision is driven by the target the caller named, because enumeration
/// already recorded which stack can capture each one (see
/// [`crate::targets::LinuxBackend`]). Only when no target is named do we fall
/// back to sniffing the session: X11 when there is an X server and no Wayland
/// compositor, otherwise the portal.
fn backend_for(options: &Options) -> crate::targets::LinuxBackend {
    use crate::targets::Target;

    match options.target.as_ref() {
        Some(Target::Window(window)) => window.backend,
        Some(Target::Display(display)) => display.backend,
        None => crate::targets::default_backend(),
    }
}

/// Which sources the portal picker should list for this request.
///
/// Only reached on the portal path, where a target names no addressable window:
/// `Target::Window(..)` is the caller saying "capture a window" and is answered by
/// showing windows in the picker.
fn portal_source_kind(options: &Options) -> SourceKind {
    use crate::targets::Target;

    match options.target.as_ref() {
        Some(Target::Window(_)) => SourceKind::Windows,
        Some(Target::Display(_)) => SourceKind::Monitors,
        None => SourceKind::Either,
    }
}

/// Resolve `Options::target` into what the X11 backend should grab.
///
/// A portal-backed target never reaches this function: [`backend_for`] sends it
/// to the PipeWire path, where the portal picker decides what is captured.
fn x11_target(options: &Options) -> x11::X11CaptureTarget {
    use crate::targets::Target;

    match options.target.as_ref() {
        Some(Target::Window(window)) => x11::X11CaptureTarget::Window(window.raw_handle),
        Some(Target::Display(display)) => x11::X11CaptureTarget::Monitor(display.raw_handle),
        // No target means "the default display", like Windows and macOS: the
        // primary monitor, not the whole multi-monitor root. A session whose
        // primary monitor cannot be resolved falls back to the root window
        // (`Monitor(0)`), which is still better than capturing nothing.
        None => crate::targets::try_get_main_display()
            .map(|display| x11::X11CaptureTarget::Monitor(display.raw_handle))
            .unwrap_or(x11::X11CaptureTarget::Monitor(0)),
    }
}

/// The Linux capture engine: one of the two stacks, chosen per request.
pub enum LinuxEngine {
    /// XDG desktop portal + PipeWire (Wayland, or X11 with no X server access).
    Portal(LinuxCapturer),
    /// Native X11/XCB window or monitor capture.
    ///
    /// Boxed: the X11 backend keeps the whole connection/geometry state inline
    /// (~600 bytes) while the portal variant is ~128, and there is exactly one
    /// of these per process — one allocation at build time is cheaper than every
    /// `Engine` (and every move of it) carrying the largest variant's footprint.
    X11(Box<x11::X11Capturer>),
}

impl LinuxEngine {
    pub fn start_capture(&mut self) {
        match self {
            LinuxEngine::Portal(capturer) => capturer.start_capture(),
            LinuxEngine::X11(capturer) => capturer.start_capture(),
        }
    }

    pub fn stop_capture(&mut self) {
        match self {
            LinuxEngine::Portal(capturer) => capturer.stop_capture(),
            LinuxEngine::X11(capturer) => capturer.stop_capture(),
        }
    }
}

/// Dispatch is decided once, from the target itself, so the two stacks can never
/// disagree about which one should have captured a request.
#[cfg(test)]
mod dispatch_tests {
    use super::{Options, backend_for};
    use crate::targets::{Display, LinuxBackend, Target, Window};

    fn with_target(target: Target) -> Options {
        Options {
            target: Some(target),
            ..Default::default()
        }
    }

    #[test]
    fn a_target_carries_its_own_backend() {
        let x11_window = Window {
            id: 42,
            title: "editor".to_owned(),
            raw_handle: 42,
            backend: LinuxBackend::X11,
        };
        assert_eq!(
            backend_for(&with_target(Target::Window(x11_window))),
            LinuxBackend::X11
        );

        let portal_display = Display {
            id: 0,
            title: String::new(),
            raw_handle: 0,
            backend: LinuxBackend::Portal,
        };
        assert_eq!(
            backend_for(&with_target(Target::Display(portal_display))),
            LinuxBackend::Portal
        );
    }

    /// Window capture on Wayland goes through the picker: the placeholder must
    /// never look like an addressable X11 window, or the engine would try to
    /// grab window `0` from the X server.
    #[test]
    fn a_portal_window_request_never_routes_to_x11() {
        let request = Window::portal_window();
        assert_eq!(request.raw_handle, 0);
        assert_eq!(
            backend_for(&with_target(Target::Window(request))),
            LinuxBackend::Portal
        );
    }
}

/// Builds the capture backend this request needs.
///
/// The portal path is blocking and may show the system picker; the X11 path
/// connects to `$DISPLAY` and does not prompt. Both report every failure as an
/// `Err` so `Capturer::build` can surface it.
pub fn create_capturer(options: &Options, tx: FrameSender) -> Result<LinuxEngine, LinCapError> {
    match backend_for(options) {
        crate::targets::LinuxBackend::X11 => x11::create_capturer(options, tx, x11_target(options))
            .map(|capturer| LinuxEngine::X11(Box::new(capturer))),
        crate::targets::LinuxBackend::Portal => {
            LinuxCapturer::new(options, tx).map(LinuxEngine::Portal)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(format: VideoFormat, width: u32, height: u32, data: Vec<u8>) -> RawFrame {
        RawFrame {
            data,
            format,
            width,
            height,
            display_time: SystemTime::UNIX_EPOCH,
        }
    }

    #[test]
    fn layout_lengths_matches_each_negotiated_layout() {
        // 2x2 pixels: the four-byte layouts need 16 bytes, RGB needs 12, and
        // every one of them must be advertised as a 16-byte BGRA frame.
        for format in [
            VideoFormat::BGRA,
            VideoFormat::RGBx,
            VideoFormat::BGRx,
            VideoFormat::xBGR,
        ] {
            assert_eq!(layout_lengths(format, 2, 2), Some((16, 16)), "{format:?}");
        }
        assert_eq!(layout_lengths(VideoFormat::RGB, 2, 2), Some((12, 16)));
    }

    #[test]
    fn layout_lengths_rejects_what_we_cannot_convert() {
        // Unsupported layout, empty size and dimensions that do not fit the
        // `i32` size fields are all frame drops, never allocations.
        assert_eq!(layout_lengths(VideoFormat::NV12, 2, 2), None);
        assert_eq!(layout_lengths(VideoFormat::BGRA, 0, 2), None);
        assert_eq!(layout_lengths(VideoFormat::BGRA, 2, 0), None);
        assert_eq!(layout_lengths(VideoFormat::BGRA, u32::MAX, 2), None);
    }

    #[test]
    fn bgra_frames_need_no_conversion() {
        let pixels = vec![1, 2, 3, 255, 4, 5, 6, 255];
        // The compositor already speaks BGRA: the bytes must come out untouched.
        assert_eq!(
            convert_to_bgra(raw(VideoFormat::BGRA, 2, 1, pixels.clone())),
            Some(pixels.clone())
        );
        // A BGRA buffer whose length disagrees with its dimensions is dropped
        // instead of being forwarded with a corrupt stride.
        assert_eq!(convert_to_bgra(raw(VideoFormat::BGRA, 2, 2, pixels)), None);
    }

    #[test]
    fn each_padded_or_packed_layout_converts_to_opaque_bgra() {
        // One pixel, r=1 g=2 b=3, in each layout the portal may negotiate.
        let cases = [
            (VideoFormat::RGBx, vec![1, 2, 3, 9]),
            (VideoFormat::RGB, vec![1, 2, 3]),
            (VideoFormat::xBGR, vec![9, 3, 2, 1]),
            (VideoFormat::BGRx, vec![3, 2, 1, 9]),
        ];
        for (format, pixel) in cases {
            assert_eq!(
                convert_to_bgra(raw(format, 1, 1, pixel)),
                Some(vec![3, 2, 1, 255]),
                "{format:?}"
            );
        }
    }

    #[test]
    fn the_largest_side_an_i32_can_hold_is_accepted_and_one_past_it_is_not() {
        let max = i32::MAX as u32;
        assert!(layout_lengths(VideoFormat::BGRA, max, 1).is_some());
        assert!(layout_lengths(VideoFormat::BGRA, 1, max).is_some());
        assert_eq!(layout_lengths(VideoFormat::BGRA, max + 1, 1), None);
        assert_eq!(layout_lengths(VideoFormat::BGRA, 1, max + 1), None);
    }

    /// Run `wait_for_start` on another thread and report whether it returned within a second.
    fn wakes(state: &std::sync::Arc<State>, act: impl FnOnce(&State)) -> bool {
        let waiter = std::sync::Arc::clone(state);
        let (done, returned) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            waiter.wait_for_start();
            let _ = done.send(());
        });
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(
            returned.try_recv().is_err(),
            "the loop thread did not park before the wake"
        );
        act(state);
        returned
            .recv_timeout(std::time::Duration::from_secs(1))
            .is_ok()
    }

    #[test]
    fn the_loop_runs_only_between_start_and_stop() {
        let state = State::new();
        assert!(!state.running(), "not before start");
        state.start();
        assert!(state.running());
        state.request_stop();
        assert!(!state.running(), "not after stop");
        assert!(!state.stream_failed(), "a stop is not a stream error");

        let stopped_first = State::new();
        stopped_first.request_stop();
        stopped_first.start();
        assert!(!stopped_first.running(), "a stop before the start wins");
    }

    #[test]
    fn a_parked_loop_thread_wakes_on_start_stop_or_teardown() {
        assert!(wakes(&std::sync::Arc::new(State::new()), State::start));
        assert!(wakes(
            &std::sync::Arc::new(State::new()),
            State::request_stop
        ));
        assert!(wakes(
            &std::sync::Arc::new(State::new()),
            State::withdraw_loop
        ));
        assert!(wakes(
            &std::sync::Arc::new(State::new()),
            State::signal_stream_error
        ));
    }

    #[test]
    fn a_stream_error_stops_the_loop_and_is_remembered() {
        let state = State::new();
        state.start();
        state.signal_stream_error();
        assert!(state.stream_failed());
        assert!(!state.running());
    }

    #[test]
    fn dropping_the_loop_guard_withdraws_the_loop_even_on_an_early_return() {
        let state = State::new();
        state.start();
        state.publish_loop(0xdead_beef);
        drop(LoopGuard(&state));
        assert_eq!(state.lock().loop_ptr, None);
        assert!(!state.running());
    }

    #[test]
    fn withdrawing_the_loop_also_stops_it() {
        let state = State::new();
        state.start();
        state.publish_loop(0xdead_beef);
        assert_eq!(state.lock().loop_ptr, Some(0xdead_beef));
        state.withdraw_loop();
        assert_eq!(state.lock().loop_ptr, None);
        assert!(!state.running());
    }

    fn user_data() -> ListenerUserData {
        let (raw_tx, _) = sync_channel(1);
        let (_, recycle_rx) = sync_channel(1);
        ListenerUserData {
            raw_tx,
            recycle_rx,
            spare_buf: None,
            pending_raw: Arc::new(AtomicUsize::new(0)),
            format: Default::default(),
            state: Arc::new(State::new()),
        }
    }

    /// A `Format` param. The video fields are always present, so parsing a pod
    /// that should have been ignored visibly changes the recorded format.
    fn format_pod(media_type: MediaType, media_subtype: MediaSubtype) -> Vec<u8> {
        let object = pw::spa::pod::object!(
            SpaTypes::ObjectParamFormat,
            ParamType::Format,
            pw::spa::pod::property!(FormatProperties::MediaType, Id, media_type),
            pw::spa::pod::property!(FormatProperties::MediaSubtype, Id, media_subtype),
            pw::spa::pod::property!(FormatProperties::VideoFormat, Id, VideoFormat::BGRx),
            pw::spa::pod::property!(
                FormatProperties::VideoSize,
                Rectangle,
                pw::spa::utils::Rectangle {
                    width: 640,
                    height: 480
                }
            ),
        );
        pw::spa::pod::serialize::PodSerializer::serialize(
            std::io::Cursor::new(Vec::new()),
            &pw::spa::pod::Value::Object(object),
        )
        .expect("serializes")
        .0
        .into_inner()
    }

    #[test]
    fn the_negotiated_raw_video_format_is_recorded() {
        let mut data = user_data();
        let bytes = format_pod(MediaType::Video, MediaSubtype::Raw);
        on_param_changed(
            &mut data,
            ParamType::Format.as_raw(),
            Pod::from_bytes(&bytes),
        );
        assert_eq!(data.format.format(), VideoFormat::BGRx);
        assert_eq!(data.format.size().width, 640);
        assert_eq!(data.format.size().height, 480);
    }

    #[test]
    fn params_that_are_not_a_raw_video_format_are_ignored() {
        let mut data = user_data();
        let raw_video = format_pod(MediaType::Video, MediaSubtype::Raw);
        on_param_changed(&mut data, ParamType::Format.as_raw(), None);
        on_param_changed(
            &mut data,
            ParamType::Meta.as_raw(),
            Pod::from_bytes(&raw_video),
        );
        for (media_type, media_subtype) in [
            (MediaType::Audio, MediaSubtype::Raw),
            (MediaType::Video, MediaSubtype::H264),
        ] {
            let bytes = format_pod(media_type, media_subtype);
            on_param_changed(
                &mut data,
                ParamType::Format.as_raw(),
                Pod::from_bytes(&bytes),
            );
        }
        assert_eq!(data.format.format(), VideoFormat::Unknown);
        assert_eq!(data.format.size().width, 0);
    }

    #[test]
    fn only_an_error_state_stops_the_capture_loop() {
        let state = State::new();
        state.start();
        on_state_changed(&state, StreamState::Streaming);
        assert!(state.running());
        on_state_changed(&state, StreamState::Error("boom".into()));
        assert!(state.stream_failed());
        assert!(!state.running());
    }

    #[test]
    fn every_offered_format_can_be_converted() {
        for format in OFFERED_VIDEO_FORMATS {
            let (source_len, out_len) =
                layout_lengths(format, 2, 2).unwrap_or_else(|| panic!("{format:?} has no layout"));
            let bgra = convert_to_bgra(raw(format, 2, 2, vec![0; source_len]));
            assert_eq!(bgra.map(|data| data.len()), Some(out_len), "{format:?}");
        }
    }

    #[test]
    fn the_format_choice_lists_every_offered_format_preferred_first() {
        let pw::spa::pod::Value::Choice(pw::spa::pod::ChoiceValue::Id(choice)) =
            offered_video_formats()
        else {
            panic!("expected an Id choice");
        };
        let pw::spa::utils::ChoiceEnum::Enum {
            default,
            alternatives,
        } = choice.1
        else {
            panic!("expected an enum choice");
        };
        let offered: Vec<u32> = std::iter::once(default)
            .chain(alternatives)
            .map(|id| id.0)
            .collect();
        assert_eq!(offered, OFFERED_VIDEO_FORMATS.map(|format| format.as_raw()));
    }

    fn video_info(format: VideoFormat, width: u32, height: u32) -> spa::param::video::VideoInfoRaw {
        let mut info = spa::param::video::VideoInfoRaw::new();
        info.set_format(format);
        info.set_size(pw::spa::utils::Rectangle { width, height });
        info
    }

    /// Run `copy_frame` on a fake buffer whose single plane holds `bytes`.
    fn copy_from(
        bytes: &mut [u8],
        n_datas: u32,
        info: spa::param::video::VideoInfoRaw,
    ) -> Option<RawFrame> {
        // SAFETY: plain C structs for which all-zero is valid. `datas` stays
        // valid even when `n_datas` is 0, so reading it by mistake yields a
        // frame instead of a crash.
        unsafe {
            let mut plane: spa::sys::spa_data = std::mem::zeroed();
            plane.data = bytes.as_mut_ptr().cast();
            plane.maxsize = bytes.len() as u32;
            let mut buffer: spa_buffer = std::mem::zeroed();
            buffer.n_datas = n_datas;
            buffer.datas = &mut plane;
            copy_frame(&mut buffer, &info, None, None)
        }
    }

    #[test]
    fn a_buffer_is_copied_out_in_the_negotiated_format() {
        let mut bytes: Vec<u8> = (0..16).collect();
        let frame = copy_from(&mut bytes, 1, video_info(VideoFormat::BGRx, 2, 2))
            .expect("the plane matches the format");
        assert_eq!(frame.data, bytes);
        assert_eq!(frame.format, VideoFormat::BGRx);
        assert_eq!((frame.width, frame.height), (2, 2));
    }

    #[test]
    fn a_buffer_that_holds_no_usable_frame_is_dropped() {
        let bgra = video_info(VideoFormat::BGRA, 2, 2);
        assert!(unsafe { copy_frame(std::ptr::null_mut(), &bgra, None, None) }.is_none());
        assert!(copy_from(&mut [0; 16], 0, bgra).is_none(), "no planes");
        assert!(copy_from(&mut [0; 15], 1, bgra).is_none(), "too short");
        assert!(copy_from(&mut [0; 24], 1, bgra).is_none(), "padded rows");
        let nv12 = video_info(VideoFormat::NV12, 2, 2);
        assert!(copy_from(&mut [0; 16], 1, nv12).is_none(), "unsupported");
    }

    #[test]
    fn rgb_raw_buffer_is_recycled_across_frames() {
        let (recycle_tx, recycle_rx) = sync_channel(1);
        let src = vec![10u8, 20, 30, 40, 50, 60];
        let mut spare_out = None;
        let out = convert_to_bgra_with_pool(
            raw(VideoFormat::RGB, 2, 1, src.clone()),
            Some(&recycle_tx),
            Some(&mut spare_out),
        )
        .expect("RGB converts to BGRA");
        assert_eq!(out, vec![30, 20, 10, 255, 60, 50, 40, 255]);
        let recycled = recycle_rx.try_recv().expect("RGB raw buffer recycled");
        assert_eq!(recycled.capacity(), src.len());
        let ptr_before = recycled.as_ptr();
        let _ = recycle_tx.try_send(recycled);

        let mut next = vec![1u8, 2, 3, 4, 5, 6];
        let frame = unsafe {
            let mut plane: spa::sys::spa_data = std::mem::zeroed();
            plane.data = next.as_mut_ptr().cast();
            plane.maxsize = next.len() as u32;
            let mut buffer: spa_buffer = std::mem::zeroed();
            buffer.n_datas = 1;
            buffer.datas = &mut plane;
            copy_frame(
                &mut buffer,
                &video_info(VideoFormat::RGB, 2, 1),
                Some(&recycle_rx),
                None,
            )
        }
        .expect("recycled buffer reused");
        assert_eq!(frame.data, next);
        assert_eq!(frame.data.as_ptr(), ptr_before);

        // Returning the output buffer via `spare_out` reuses the exact allocation.
        let out_ptr = out.as_ptr();
        spare_out = Some(out);
        let out2 = convert_to_bgra_with_pool(
            raw(VideoFormat::RGB, 2, 1, vec![7, 8, 9, 10, 11, 12]),
            Some(&recycle_tx),
            Some(&mut spare_out),
        )
        .expect("RGB converts using spare_out");
        assert_eq!(out2, vec![9, 8, 7, 255, 12, 11, 10, 255]);
        assert_eq!(out2.as_ptr(), out_ptr);
        assert!(spare_out.is_none());
    }

    #[test]
    fn oversized_recycled_buffer_is_shrunk_on_resolution_drop() {
        let mut spare = Some(Vec::with_capacity(4096));
        let buf = take_recycled_buf(64, None, Some(&mut spare)).expect("takes spare");
        assert!(buf.is_empty());
        assert!(
            buf.capacity() < 4096,
            "oversized buffer should shrink (cap={})",
            buf.capacity()
        );
        assert!(buf.capacity() >= 64);

        let mut spare_out = Some(Vec::with_capacity(4096));
        let out = convert_to_bgra_with_pool(
            raw(VideoFormat::RGB, 2, 1, vec![1, 2, 3, 4, 5, 6]),
            None,
            Some(&mut spare_out),
        )
        .expect("converts");
        assert_eq!(out.len(), 8);
        assert!(
            out.capacity() < 4096,
            "oversized RGB spare_out should shrink (cap={})",
            out.capacity()
        );
    }

    fn test_frame_channel() -> (FrameSender, crate::capturer::FrameReceiver) {
        #[cfg(not(feature = "hotpath"))]
        {
            sync_channel(1)
        }
        #[cfg(feature = "hotpath")]
        {
            hotpath::channel!(
                sync_channel::<crate::capturer::engine::ChannelItem>(1),
                capacity = 1,
                label = "linux test"
            )
        }
    }

    #[test]
    fn worker_recycles_dropped_4bpp_buffers_and_decrements_pending() {
        let (raw_tx, raw_rx) = sync_channel(2);
        let (recycle_tx, recycle_rx) = sync_channel(RECYCLE_POOL_CAP);
        let (frame_tx, _frame_rx) = test_frame_channel();
        let pending = Arc::new(AtomicUsize::new(2));

        let data1 = vec![10u8, 20, 30, 0, 40, 50, 60, 0];
        let data2 = vec![1u8, 2, 3, 0, 4, 5, 6, 0];
        let dropped_ptr = data2.as_ptr();
        raw_tx
            .send(raw(VideoFormat::BGRx, 2, 1, data1))
            .expect("send 1");
        raw_tx
            .send(raw(VideoFormat::BGRx, 2, 1, data2))
            .expect("send 2");
        drop(raw_tx);

        conversion_worker(raw_rx, recycle_tx, Arc::clone(&pending), frame_tx);
        assert_eq!(pending.load(Ordering::Acquire), 0);
        let recycled = recycle_rx
            .try_recv()
            .expect("dropped 4bpp frame should be recycled");
        assert_eq!(recycled.as_ptr(), dropped_ptr);
    }
}
