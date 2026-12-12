use std::{
    mem::size_of,
    sync::{
        atomic::{AtomicBool, AtomicU8},
        mpsc::{self, sync_channel, SyncSender},
    },
    thread::JoinHandle,
    time::{Duration, SystemTime},
};

use pipewire as pw;
use pw::{
    context::ContextBox,
    main_loop::MainLoopBox,
    properties::properties,
    spa::{
        self,
        param::{
            format::{FormatProperties, MediaSubtype, MediaType},
            video::VideoFormat,
            ParamType,
        },
        pod::{Pod, Property},
        sys::{
            spa_buffer, spa_meta_header, SPA_META_Header, SPA_PARAM_META_size, SPA_PARAM_META_type,
        },
        utils::{Direction, SpaTypes},
    },
    stream::{Stream, StreamState},
};

use crate::{
    capturer::Options,
    frame::{BGRxFrame, Frame, RGBFrame, RGBxFrame, VideoFrame, XBGRFrame},
};

use self::{error::LinCapError, portal::ScreenCastPortal};

mod error;
mod portal;

static CAPTURER_STATE: AtomicU8 = AtomicU8::new(0);
static STREAM_STATE_CHANGED_TO_ERROR: AtomicBool = AtomicBool::new(false);

/// Pixel formats offered to PipeWire, the first being the preferred one.
/// Every entry must have a matching frame type in [`video_frame`].
const OFFERED_VIDEO_FORMATS: [VideoFormat; 3] =
    [VideoFormat::RGB, VideoFormat::RGBx, VideoFormat::BGRx];

/// `EnumFormat` choice for [`OFFERED_VIDEO_FORMATS`].
fn offered_video_formats() -> pw::spa::pod::Value {
    let [default, alternatives @ ..] = OFFERED_VIDEO_FORMATS;
    pw::spa::pod::Value::Choice(pw::spa::pod::ChoiceValue::Id(pw::spa::utils::Choice(
        pw::spa::utils::ChoiceFlags::empty(),
        pw::spa::utils::ChoiceEnum::Enum {
            default: pw::spa::utils::Id(default.as_raw()),
            alternatives: alternatives
                .iter()
                .map(|f| pw::spa::utils::Id(f.as_raw()))
                .collect(),
        },
    )))
}

#[derive(Clone)]
struct ListenerUserData {
    pub tx: mpsc::Sender<Frame>,
    pub format: spa::param::video::VideoInfoRaw,
}

/// Records the negotiated video format when PipeWire reports a raw video
/// `Format` param. Other params and non-raw-video formats are ignored.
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

    user_data
        .format
        .parse(param)
        // TODO: Tell library user of the error
        .expect("Failed to parse format parameter");
}

/// Flags the capture loop to exit when the stream enters the error state.
fn on_state_changed(new: &StreamState) {
    if let StreamState::Error(e) = new {
        eprintln!("pipewire: State changed to error({e})");
        STREAM_STATE_CHANGED_TO_ERROR.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

unsafe fn get_timestamp(buffer: *mut spa_buffer) -> i64 {
    // SAFETY: caller guarantees `buffer` points to a valid `spa_buffer`
    // (it comes from `stream.dequeue_raw_buffer()` in `process_callback`).
    unsafe {
        let n_metas = (*buffer).n_metas;
        if n_metas > 0 {
            let mut meta_ptr = (*buffer).metas;
            let metas_end = (*buffer).metas.wrapping_add(n_metas as usize);
            while meta_ptr != metas_end {
                if (*meta_ptr).type_ == SPA_META_Header {
                    let meta_header: &mut spa_meta_header =
                        &mut *((*meta_ptr).data as *mut spa_meta_header);
                    return meta_header.pts;
                }
                meta_ptr = meta_ptr.wrapping_add(1);
            }
            0
        } else {
            0
        }
    }
}

/// Copies the first data plane out of a dequeued PipeWire buffer.
///
/// Returns `None` when there is no buffer (out of buffers), the buffer has no
/// `spa_buffer`, or it carries no data planes.
///
/// # Safety
/// `buffer` must be null or point to a valid `pw_buffer` whose `spa_buffer`
/// (if non-null) and first `spa_data` (if `n_datas > 0`) are valid, with
/// `data` readable for `maxsize` bytes.
unsafe fn read_first_plane(buffer: *mut pw::sys::pw_buffer) -> Option<Vec<u8>> {
    if buffer.is_null() {
        eprintln!("Out of buffers");
        return None;
    }
    let buffer = unsafe { (*buffer).buffer };
    if buffer.is_null() {
        return None;
    }
    let timestamp = unsafe { get_timestamp(buffer) };

    let n_datas = unsafe { (*buffer).n_datas };
    if n_datas < 1 {
        return None;
    }
    let frame_data: Vec<u8> = unsafe {
        std::slice::from_raw_parts(
            (*(*buffer).datas).data as *mut u8,
            (*(*buffer).datas).maxsize as usize,
        )
        .to_vec()
    };

    // `timestamp` is not wired up yet; see `video_frame`.
    let _ = timestamp; // suppress "unused" warning until we wire pts elsewhere
    Some(frame_data)
}

/// Wraps a copied buffer in the video frame type of the negotiated `format`.
fn video_frame(format: spa::param::video::VideoInfoRaw, frame_data: Vec<u8>) -> Frame {
    let frame_size = format.size();
    // `timestamp` (from spa_meta_header.pts) is a PipeWire monotonic
    // nanosecond count since an arbitrary reference — not wall-clock.
    // display_time's SystemTime contract is wall-clock, so we use
    // SystemTime::now() here (matches what the macOS and Windows
    // engines do today).  Relative frame ordering survives via
    // channel-send order; sub-millisecond buffer timing is lost.
    let display_time = SystemTime::now();
    let width = frame_size.width as i32;
    let height = frame_size.height as i32;

    let frame = match format.format() {
        VideoFormat::RGBx => VideoFrame::RGBx(RGBxFrame {
            display_time,
            width,
            height,
            data: frame_data,
        }),
        VideoFormat::RGB => VideoFrame::RGB(RGBFrame {
            display_time,
            width,
            height,
            data: frame_data,
        }),
        VideoFormat::xBGR => VideoFrame::XBGR(XBGRFrame {
            display_time,
            width,
            height,
            data: frame_data,
        }),
        VideoFormat::BGRx => VideoFrame::BGRx(BGRxFrame {
            display_time,
            width,
            height,
            data: frame_data,
        }),
        _ => panic!("Unsupported frame format received"),
    };
    Frame::Video(frame)
}

fn process_callback(stream: &Stream, user_data: &mut ListenerUserData) {
    let buffer = unsafe { stream.dequeue_raw_buffer() };
    // SAFETY: `buffer` comes straight from `dequeue_raw_buffer` and is only
    // handed back to the stream after we are done reading it.
    if let Some(data) = unsafe { read_first_plane(buffer) } {
        if let Err(e) = user_data.tx.send(video_frame(user_data.format, data)) {
            eprintln!("{e}");
        }
    }

    unsafe { stream.queue_raw_buffer(buffer) };
}

// TODO: Format negotiation
fn pipewire_capturer(
    options: Options,
    tx: mpsc::Sender<Frame>,
    ready_sender: &SyncSender<bool>,
    stream_id: u32,
) -> Result<(), LinCapError> {
    let mainloop = MainLoopBox::new(None)?;
    let context = ContextBox::new(mainloop.loop_(), None)?;
    let core = context.connect(None)?;

    let user_data = ListenerUserData {
        tx,
        format: Default::default(),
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
        .add_local_listener_with_user_data(user_data.clone())
        .state_changed(|_stream, _user_data, _old, new| on_state_changed(&new))
        .param_changed(|_stream, user_data, id, param| on_param_changed(user_data, id, param))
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
                num: options.fps,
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

    let mut params = [
        pw::spa::pod::Pod::from_bytes(&values).unwrap(),
        pw::spa::pod::Pod::from_bytes(&metas_values).unwrap(),
    ];

    stream.connect(
        Direction::Input,
        Some(stream_id),
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;

    ready_sender.send(true)?;

    while CAPTURER_STATE.load(std::sync::atomic::Ordering::Relaxed) == 0 {
        std::thread::sleep(Duration::from_millis(10));
    }

    let pw_loop = mainloop.loop_();

    // User has called Capturer::start() and we start the main loop
    while CAPTURER_STATE.load(std::sync::atomic::Ordering::Relaxed) == 1
        && /* If the stream state got changed to `Error`, we exit. TODO: tell user that we exited */
          !STREAM_STATE_CHANGED_TO_ERROR.load(std::sync::atomic::Ordering::Relaxed)
    {
        pw_loop.iterate(pw::loop_::Timeout::Finite(Duration::from_millis(100)));
    }

    Ok(())
}

pub struct LinuxCapturer {
    capturer_join_handle: Option<JoinHandle<Result<(), LinCapError>>>,
    // The pipewire stream is deleted when the connection is dropped.
    // That's why we keep it alive
    _connection: dbus::blocking::Connection,
}

impl LinuxCapturer {
    // TODO: Error handling
    pub fn new(options: &Options, tx: mpsc::Sender<Frame>) -> Self {
        let connection =
            dbus::blocking::Connection::new_session().expect("Failed to create dbus connection");
        let stream_id = ScreenCastPortal::new(&connection)
            .show_cursor(options.show_cursor)
            .expect("Unsupported cursor mode")
            .create_stream()
            .expect("Failed to get screencast stream")
            .pw_node_id();

        // TODO: Fix this hack
        let options = options.clone();
        let (ready_sender, ready_recv) = sync_channel(1);
        let capturer_join_handle = std::thread::spawn(move || {
            let res = pipewire_capturer(options, tx, &ready_sender, stream_id);
            if res.is_err() {
                ready_sender.send(false)?;
            }
            res
        });

        if !ready_recv.recv().expect("Failed to receive") {
            panic!("Failed to setup capturer");
        }

        Self {
            capturer_join_handle: Some(capturer_join_handle),
            _connection: connection,
        }
    }

    pub fn start_capture(&self) {
        CAPTURER_STATE.store(1, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn stop_capture(&mut self) {
        CAPTURER_STATE.store(2, std::sync::atomic::Ordering::Relaxed);
        if let Some(handle) = self.capturer_join_handle.take() {
            if let Err(e) = handle.join().expect("Failed to join capturer thread") {
                eprintln!("Error occured capturing: {e}");
            }
        }
        CAPTURER_STATE.store(0, std::sync::atomic::Ordering::Relaxed);
        STREAM_STATE_CHANGED_TO_ERROR.store(false, std::sync::atomic::Ordering::Relaxed);
    }
}

pub fn create_capturer(options: &Options, tx: mpsc::Sender<Frame>) -> LinuxCapturer {
    LinuxCapturer::new(options, tx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pw::spa::{
        param::{format::FormatProperties, video::VideoInfoRaw},
        pod::{serialize::PodSerializer, Value},
        utils::Rectangle,
    };

    fn user_data() -> ListenerUserData {
        let (tx, _rx) = mpsc::channel();
        ListenerUserData {
            tx,
            format: VideoInfoRaw::new(),
        }
    }

    fn serialize(obj: pw::spa::pod::Object) -> Vec<u8> {
        PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(obj))
            .unwrap()
            .0
            .into_inner()
    }

    fn raw_video_format_pod(format: VideoFormat, width: u32, height: u32) -> Vec<u8> {
        serialize(pw::spa::pod::object!(
            SpaTypes::ObjectParamFormat,
            ParamType::Format,
            pw::spa::pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
            pw::spa::pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
            pw::spa::pod::property!(FormatProperties::VideoFormat, Id, format),
            pw::spa::pod::property!(
                FormatProperties::VideoSize,
                Rectangle,
                Rectangle { width, height }
            ),
        ))
    }

    fn format_pod(media_type: MediaType, media_subtype: MediaSubtype) -> Vec<u8> {
        serialize(pw::spa::pod::object!(
            SpaTypes::ObjectParamFormat,
            ParamType::Format,
            pw::spa::pod::property!(FormatProperties::MediaType, Id, media_type),
            pw::spa::pod::property!(FormatProperties::MediaSubtype, Id, media_subtype),
            // Video fields are present so that parsing this pod by mistake would
            // visibly change the recorded format.
            pw::spa::pod::property!(FormatProperties::VideoFormat, Id, VideoFormat::BGRx),
            pw::spa::pod::property!(
                FormatProperties::VideoSize,
                Rectangle,
                Rectangle {
                    width: 640,
                    height: 480
                }
            ),
        ))
    }

    #[test]
    fn param_changed_records_negotiated_raw_video_format() {
        let mut ud = user_data();
        let bytes = raw_video_format_pod(VideoFormat::BGRx, 640, 480);
        let pod = Pod::from_bytes(&bytes).unwrap();

        on_param_changed(&mut ud, ParamType::Format.as_raw(), Some(pod));

        assert_eq!(ud.format.format(), VideoFormat::BGRx);
        assert_eq!(ud.format.size().width, 640);
        assert_eq!(ud.format.size().height, 480);
    }

    #[test]
    fn param_changed_ignores_missing_and_non_format_params() {
        let mut ud = user_data();
        let bytes = raw_video_format_pod(VideoFormat::BGRx, 640, 480);
        let pod = Pod::from_bytes(&bytes).unwrap();

        on_param_changed(&mut ud, ParamType::Format.as_raw(), None);
        on_param_changed(&mut ud, ParamType::Meta.as_raw(), Some(pod));

        assert_eq!(ud.format.size().width, 0);
        assert_eq!(ud.format.format(), VideoFormat::Unknown);
    }

    #[test]
    fn param_changed_ignores_formats_that_are_not_raw_video() {
        let mut ud = user_data();
        for (media_type, media_subtype) in [
            (MediaType::Audio, MediaSubtype::Raw),
            (MediaType::Video, MediaSubtype::H264),
        ] {
            let bytes = format_pod(media_type, media_subtype);
            let pod = Pod::from_bytes(&bytes).unwrap();
            on_param_changed(&mut ud, ParamType::Format.as_raw(), Some(pod));
        }
        assert_eq!(ud.format.format(), VideoFormat::Unknown);
    }

    #[test]
    fn stream_error_state_flags_the_capture_loop_to_exit() {
        STREAM_STATE_CHANGED_TO_ERROR.store(false, std::sync::atomic::Ordering::Relaxed);
        on_state_changed(&StreamState::Streaming);
        assert!(!STREAM_STATE_CHANGED_TO_ERROR.load(std::sync::atomic::Ordering::Relaxed));

        on_state_changed(&StreamState::Error("boom".into()));
        assert!(STREAM_STATE_CHANGED_TO_ERROR.load(std::sync::atomic::Ordering::Relaxed));
        STREAM_STATE_CHANGED_TO_ERROR.store(false, std::sync::atomic::Ordering::Relaxed);
    }

    /// Owns a fake dequeued PipeWire buffer with a single data plane.
    struct FakeBuffer {
        pw: pw::sys::pw_buffer,
        spa: spa_buffer,
        data: spa::sys::spa_data,
        bytes: Vec<u8>,
    }

    impl FakeBuffer {
        fn new(bytes: &[u8], n_datas: u32) -> Box<Self> {
            // SAFETY: these are plain C structs for which all-zero is valid.
            let mut b = Box::new(unsafe {
                FakeBuffer {
                    pw: std::mem::zeroed(),
                    spa: std::mem::zeroed(),
                    data: std::mem::zeroed(),
                    bytes: bytes.to_vec(),
                }
            });
            b.data.data = b.bytes.as_mut_ptr().cast();
            b.data.maxsize = b.bytes.len() as u32;
            b.spa.n_datas = n_datas;
            // `datas` stays valid even when `n_datas` is 0 so that reading it
            // by mistake yields a frame instead of a crash.
            b.spa.datas = &mut b.data;
            b.pw.buffer = &mut b.spa;
            b
        }
    }

    fn video_info(format: VideoFormat, width: u32, height: u32) -> VideoInfoRaw {
        let mut info = VideoInfoRaw::new();
        info.set_format(format);
        info.set_size(Rectangle { width, height });
        info
    }

    #[test]
    fn buffer_is_copied_into_frame_of_negotiated_format() {
        let bytes: Vec<u8> = (0..16).collect();
        for format in [
            VideoFormat::RGBx,
            VideoFormat::RGB,
            VideoFormat::xBGR,
            VideoFormat::BGRx,
        ] {
            let mut buf = FakeBuffer::new(&bytes, 1);
            let data = unsafe { read_first_plane(&mut buf.pw) }.expect("buffer has a data plane");
            let Frame::Video(video) = video_frame(video_info(format, 2, 2), data) else {
                panic!("{format:?}: expected a video frame");
            };
            let (variant, width, height, data) = match &video {
                VideoFrame::RGBx(f) => (VideoFormat::RGBx, f.width, f.height, &f.data),
                VideoFrame::RGB(f) => (VideoFormat::RGB, f.width, f.height, &f.data),
                VideoFrame::XBGR(f) => (VideoFormat::xBGR, f.width, f.height, &f.data),
                VideoFrame::BGRx(f) => (VideoFormat::BGRx, f.width, f.height, &f.data),
                _ => panic!("{format:?}: unexpected frame variant"),
            };
            assert_eq!(variant, format);
            assert_eq!((width, height), (2, 2), "{format:?}");
            assert_eq!(data, &bytes, "{format:?}");
        }
    }

    #[test]
    fn every_offered_format_maps_to_a_video_frame() {
        for format in OFFERED_VIDEO_FORMATS {
            let frame = video_frame(video_info(format, 2, 2), vec![0; 16]);
            assert!(matches!(frame, Frame::Video(_)), "{format:?}");
        }
    }

    #[test]
    fn format_choice_prefers_first_offered_format() {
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
        let expected: Vec<u32> = OFFERED_VIDEO_FORMATS.iter().map(|f| f.as_raw()).collect();
        assert_eq!(offered, expected);
    }

    #[test]
    fn missing_buffer_or_data_planes_yield_no_frame() {
        unsafe {
            assert!(read_first_plane(std::ptr::null_mut()).is_none());

            let mut no_spa = FakeBuffer::new(&[1, 2, 3, 4], 1);
            no_spa.pw.buffer = std::ptr::null_mut();
            assert!(read_first_plane(&mut no_spa.pw).is_none());

            let mut no_planes = FakeBuffer::new(&[1, 2, 3, 4], 0);
            assert!(read_first_plane(&mut no_planes.pw).is_none());
        }
    }
}
