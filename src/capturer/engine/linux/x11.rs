//! Native X11 (XCB) capture backend: grabs one window or one monitor straight
//! from the X server, with no portal and no picker.
//!
//! Two grabbing strategies share one connection:
//!
//! - **Monitor / whole root**: `GetImage` on the root window at the RandR
//!   monitor's rectangle. `ZPixmap` at 32 bits-per-pixel is laid out `B,G,R,X`,
//!   which is byte-for-byte the input of [`bgrx_to_bgra_in_place`], so uncropped
//!   frames convert in-place with zero extra allocation and cropped frames run a
//!   single-pass [`bgrx_to_bgra_rect_into`] over only the kept rectangle.
//! - **Window**: Composite. A redirected window keeps its real contents in an
//!   off-screen pixmap even when it is obscured, minimised or partly
//!   off-screen; `NameWindowPixmap` + `GetImage` reads that pixmap. When
//!   Composite is not usable (no extension, or nobody redirected the window)
//!   the window drawable itself is read instead, which is only correct while
//!   the window is visible.
//!
//! Servers that refuse `GetImage` on a window drawable (rootless XWayland does,
//! with `BadMatch`) are handled by copying the rectangle into a retained
//! off-screen pixmap and reading that instead; see [`X11Grabber::snapshot`].
//! The first grab picks the route and the choice is cached, so a request the
//! server already refused is not retried on every frame.
//!
//! Threading follows the rest of the crate: [`create_capturer`] opens and
//! validates the connection once, so a bad `$DISPLAY`, a vanished monitor or a
//! dead window is a build error instead of a thread that never emits a frame.
//! [`X11Capturer::start_capture`] then hands the connection to a named thread
//! that paces itself and pushes BGRA frames into the bounded queue with
//! `try_send` (never blocking: see `FRAME_QUEUE_CAP`).
//!
//! Option semantics, and why:
//!
//! - `crop_area` is honoured client-side. X11 has no server-side crop, and the
//!   portal path explicitly cannot do it either; here the frame is already in
//!   our address space, so cropping is one extra row-wise memcpy.
//! - `output_resolution` is ignored: X11 has no server-side scaler and
//!   downscaling here would cost a full-frame filter we do not implement.
//! - `show_cursor` is ignored: the pointer is composited by the X server after
//!   the window's contents, so a `GetImage` reply never contains it (drawing it
//!   ourselves would need XFixes cursor images and per-monitor pointer
//!   tracking).
//! - `output_type` is ignored: this engine only produces `BGRA`, because the
//!   depth-24 X `ZPixmap` layout is converted on the way out anyway.

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::TrySendError,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime},
};

use x11rb::{
    connection::Connection,
    errors::{ConnectError, ConnectionError, ReplyError},
    protocol::{
        ErrorKind,
        composite::{ConnectionExt as _, Redirect},
        randr::ConnectionExt as _,
        xproto::{
            ConnectionExt as _, CreateGCAux, Gcontext, GetImageReply, ImageFormat, Pixmap, Window,
            WindowClass,
        },
    },
    rust_connection::RustConnection,
};

use crate::{
    capturer::{Area, FrameSender, Options},
    frame::{
        BGRAFrame, Frame, VideoFrame, bgrx_to_bgra_in_place, bgrx_to_bgra_rect_in_place,
        bgrx_to_bgra_rect_into,
    },
};

use super::error::LinCapError;

/// Frame rate used when `Options::fps == 0`.
///
/// Windows and macOS leave the rate to the OS, but X11 has no OS-provided
/// pacing at all: `GetImage` is pull-based, so without our own throttle the
/// loop would issue requests as fast as the server answers.
const DEFAULT_FPS: u32 = 60;

/// Upper bound on the pacing rate. `Options::fps` is a `u32`, and an interval of
/// zero would spin the CPU at 100% for no benefit; 1000 fps is already far
/// beyond what an X11 `GetImage` round trip can sustain.
const MAX_FPS: u32 = 1000;

/// Longest single sleep while waiting for the next frame.
///
/// `stop_capture` must return promptly even at 1 fps, so the wait for the next
/// deadline is sliced instead of being one long `sleep`.
const SLEEP_SLICE: Duration = Duration::from_millis(10);

/// What an [`X11Capturer`] grabs each tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum X11CaptureTarget {
    /// A specific top-level window, by X11 window id (`XID`).
    Window(u32),
    /// A RandR monitor, by monitor name atom; `0` means "the whole root window".
    Monitor(u32),
}

/// The drawable a [`Grab`] reads from.
#[derive(Debug, Clone, Copy)]
enum GrabKind {
    /// The root window, at the monitor rectangle.
    Root(Window),
    /// A window: a named Composite pixmap, or the window drawable as fallback.
    Window(Window),
}

/// A target resolved once in [`create_capturer`].
///
/// `width`/`height` are frozen here rather than re-read per frame: the
/// connection, geometry and pixel format are all settled before the capture
/// thread starts. A window that is resized or destroyed later is handled as a
/// frame error by the capture loop (see [`classify_window_error`]).
#[derive(Debug, Clone, Copy)]
struct Grab {
    kind: GrabKind,
    /// Position inside the drawable. Always `0, 0` for a window.
    x: i16,
    y: i16,
    width: u16,
    height: u16,
    /// Depth of the grabbed drawable, used for the off-screen pixmaps.
    depth: u8,
    /// From the server's `Setup::pixmap_formats` for `depth`.
    bits_per_pixel: u8,
    scanline_pad: u8,
}

impl Grab {
    fn drawable(&self) -> Window {
        match self.kind {
            GrabKind::Root(window) | GrabKind::Window(window) => window,
        }
    }
}

/// One converted frame, ready to be wrapped in `BGRAFrame`.
struct EncodedFrame {
    width: i32,
    height: i32,
    data: Vec<u8>,
    /// True when `data` was drawn from (and can be recycled back into) `crop_spare`.
    used_spare: bool,
}

/// Why a grab did not produce pixels.
enum GrabFailure {
    /// The server refused this particular grab but the target still exists
    /// (e.g. the window was unmapped for an instant). Drop the frame and try
    /// again on the next tick.
    Retry(String),
    /// The target or the connection is gone: end the capture loop.
    Fatal(String),
}

/// One-shot log gates.
///
/// A 60 fps loop must not print the same diagnostic 60 times a second, but the
/// first occurrence is still worth a line.
#[derive(Default)]
struct Warnings {
    /// The server handed back a pixel layout this backend cannot convert.
    layout: bool,
    /// A window grab was refused although the window still exists.
    retry: bool,
}

/// Native X11 capturer.
pub struct X11Capturer {
    /// Kept (and cloned at start) so the capture thread gets a sender without
    /// needing the original `Options` again.
    tx: FrameSender,
    /// Opened and validated in [`create_capturer`], then moved into the capture
    /// thread by [`X11Capturer::start_capture`] so the socket has a single
    /// owner and the checks are never repeated per frame.
    conn: Option<RustConnection>,
    grab: Grab,
    fps: u32,
    crop_area: Option<Area>,
    /// Relaxed is enough: the only requirement is that the thread eventually
    /// observes the write, and there is no other state ordered around it.
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

/// Builds an X11 capturer for `options`.
///
/// `target` is resolved by the caller (`super::create_capturer`) from
/// `Options::target`, so this backend never has to reinterpret a `Target` whose
/// `backend` is `Portal`.
pub fn create_capturer(
    options: &Options,
    tx: FrameSender,
    target: X11CaptureTarget,
) -> Result<X11Capturer, LinCapError> {
    let (conn, screen_num) = x11rb::connect(None).map_err(connect_error)?;
    let screen = conn
        .setup()
        .roots
        .get(screen_num)
        .ok_or_else(|| LinCapError::new(format!("X11 screen {screen_num} does not exist")))?;
    let root = screen.root;
    let root_size = (screen.width_in_pixels, screen.height_in_pixels);

    let grab = match target {
        X11CaptureTarget::Monitor(0) => grab_root(&conn, root, root_size)?,
        X11CaptureTarget::Monitor(atom) => grab_monitor(&conn, root, atom, root_size)?,
        X11CaptureTarget::Window(window) => grab_window(&conn, window)?,
    };

    Ok(X11Capturer {
        tx,
        conn: Some(conn),
        grab,
        fps: options.fps,
        crop_area: options.crop_area.clone(),
        stop: Arc::new(AtomicBool::new(false)),
        thread: None,
    })
}

impl X11Capturer {
    pub fn start_capture(&mut self) {
        // Starting twice must not produce a second capture thread. The public
        // `Capturer` façade guards this too, but the engine cannot rely on it.
        if self.thread.is_some() {
            return;
        }
        // After a previous start/stop the connection has already been consumed
        // by the (joined) thread, so a restart is a no-op: there is nothing
        // left to grab with, and re-opening the display would move a fallible
        // operation into a method that returns `()`.
        let Some(conn) = self.conn.take() else {
            return;
        };

        let grab = self.grab;
        let fps = self.fps;
        let crop_area = self.crop_area.clone();
        let tx = self.tx.clone();
        let stop = Arc::clone(&self.stop);
        // A `stop_capture` before the first start may have set the flag even
        // though no thread existed to observe it.
        stop.store(false, Ordering::Relaxed);

        let spawned = thread::Builder::new()
            .name("scap-x11".to_owned())
            .spawn(move || {
                // A capture thread must not unwind: an unwind here would print
                // a panic from a background thread and silently stop producing
                // frames. Any bug in this module is logged once and the thread
                // exits normally, so `stop_capture`'s join cannot re-panic.
                let result = catch_unwind(AssertUnwindSafe(|| {
                    capture_loop(conn, grab, fps, crop_area, tx, Arc::clone(&stop));
                }));
                if result.is_err() {
                    eprintln!("x11: capture thread panicked; stopping");
                }
            });

        match spawned {
            Ok(handle) => self.thread = Some(handle),
            Err(error) => {
                // The connection was moved into the closure and is dropped with
                // it, so this capturer is done. `stop_capture` stays a no-op.
                eprintln!("x11: could not spawn the capture thread: {error}");
            }
        }
    }

    pub fn stop_capture(&mut self) {
        // Relaxed: this is a "please finish" flag, not a lock. Writing it when
        // no thread exists is harmless, which is what makes a duplicate stop
        // (or a stop after a failed start) a no-op.
        self.stop.store(true, Ordering::Relaxed);
        // `take` means the join happens exactly once, however often this is
        // called, and `Drop` can simply delegate here.
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for X11Capturer {
    /// Stop a still-running capture when the caller never got to stop it; the
    /// capture thread would otherwise keep reading the X server until the
    /// process exits (and hold its XID space and redirects).
    fn drop(&mut self) {
        self.stop_capture();
    }
}

/// The capture thread body.
fn capture_loop(
    conn: RustConnection,
    grab: Grab,
    fps: u32,
    crop_area: Option<Area>,
    tx: FrameSender,
    stop: Arc<AtomicBool>,
) {
    let fps = if fps == 0 {
        DEFAULT_FPS
    } else {
        fps.min(MAX_FPS)
    };
    // Integer nanoseconds; `fps` is at least 1 and at most `MAX_FPS`, so the
    // division is safe and never zero.
    let interval = Duration::from_nanos(1_000_000_000 / u64::from(fps));

    // The redirect for a window is installed once, for the lifetime of the
    // connection (dropping the connection unredirects it). Best effort: a
    // compositor may already own the redirect, and a server without Composite
    // simply disables this path.
    let mut grabber = X11Grabber::new(conn, grab);

    let mut warnings = Warnings::default();
    let mut crop_spare: Option<Vec<u8>> = None;
    // Absolute deadline, not `sleep(interval)`: a slow grab must not add up to a
    // drifting frame rate. The first iteration has no wait at all.
    let mut next = Instant::now();

    while !stop.load(Ordering::Relaxed) {
        match grab_frame(
            &mut grabber,
            crop_area.as_ref(),
            &mut crop_spare,
            &mut warnings,
        ) {
            Ok(Some(encoded)) => {
                let used_spare = encoded.used_spare;
                let frame = Frame::Video(VideoFrame::BGRA(BGRAFrame {
                    display_time: SystemTime::now(),
                    width: encoded.width,
                    height: encoded.height,
                    data: encoded.data,
                }));
                match tx.try_send(frame) {
                    Ok(()) => {}
                    // The consumer is behind. Dropping the newest frame is the
                    // documented contract; blocking would stall the capture
                    // thread and the tiny bounded queue would stay full.
                    Err(TrySendError::Full(Frame::Video(VideoFrame::BGRA(dropped))))
                        if used_spare =>
                    {
                        crop_spare = Some(dropped.data);
                    }
                    Err(TrySendError::Full(_)) => {}
                    Err(TrySendError::Disconnected(_)) => {
                        eprintln!("x11: frame receiver disconnected; stopping capture");
                        break;
                    }
                }
            }
            // A dropped frame still counts against the cadence below, so a
            // transient error cannot turn into a busy retry loop.
            Ok(None) => {}
            Err(reason) => {
                // Logged exactly once because the loop ends here: no spinning.
                eprintln!("x11: {reason}; stopping capture");
                break;
            }
        }

        next += interval;
        let now = Instant::now();
        if next < now {
            // Grabbing took longer than one interval. Resynchronise instead of
            // remembering the missed ticks: a burst of catch-up frames would
            // immediately be dropped by the full frame queue anyway.
            next = now;
        }
        if !sleep_until(next, &stop) {
            break;
        }
    }
}

/// Sleep until `deadline` in slices small enough that a stop request is noticed
/// promptly. Returns `false` when a stop was requested.
fn sleep_until(deadline: Instant, stop: &AtomicBool) -> bool {
    loop {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        thread::sleep((deadline - now).min(SLEEP_SLICE));
    }
}

/// How root pixels are obtained on this server.
///
/// Decided by the first grab and cached: a server that refuses `GetImage` on a
/// window drawable (rootless XWayland always does) must not be asked again on
/// every frame, because each attempt costs a round trip plus an X error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RootMode {
    /// No grab has happened yet: try the direct path first.
    Probe,
    /// `GetImage` on the root window works (a server with a real framebuffer).
    Direct,
    /// The server refuses window `GetImage`: read through an off-screen copy.
    Copy,
}

/// Why a direct `GetImage` did not produce a reply.
enum DirectFailure {
    /// The server answered with an X error, i.e. it refused this request.
    Refused(ReplyError),
    /// The connection itself failed; always fatal.
    Connection(String),
}

/// Owns the connection plus the per-capturer server-side state.
struct X11Grabber {
    conn: RustConnection,
    grab: Grab,
    /// Whether the Composite path is usable for a window target.
    composite: bool,
    /// How root pixels are read; see [`RootMode`].
    root_mode: RootMode,
    /// Retained scratch pixmap + GC for the CopyArea fallback. Created lazily
    /// because most servers never need it, and kept afterwards because
    /// allocating a framebuffer-sized pixmap per frame would be wasteful.
    copy_scratch: Option<(Pixmap, Gcontext)>,
    /// The CopyArea fallback is expected on rootless XWayland but surprising
    /// anywhere else, so it is announced once.
    copy_fallback_reported: bool,
}

impl X11Grabber {
    fn new(conn: RustConnection, grab: Grab) -> Self {
        let composite = match grab.kind {
            GrabKind::Window(window) => composite_available(&conn, window),
            GrabKind::Root(_) => false,
        };
        Self {
            conn,
            grab,
            composite,
            root_mode: RootMode::Probe,
            copy_scratch: None,
            copy_fallback_reported: false,
        }
    }

    /// Read one image from the target.
    fn snapshot(&mut self) -> Result<GetImageReply, GrabFailure> {
        match self.grab.kind {
            GrabKind::Root(root) => self.snapshot_root(root),
            GrabKind::Window(window) => self.snapshot_window(window),
        }
    }

    fn snapshot_root(&mut self, root: Window) -> Result<GetImageReply, GrabFailure> {
        // Already known to need the copy: go straight there, without provoking
        // the BadMatch the server answered last time.
        if self.root_mode == RootMode::Copy {
            return self.copy_snapshot(root);
        }

        let (x, y, ..) = self.rect();
        match self.direct_image(root, x, y) {
            Ok(reply) => {
                self.root_mode = RootMode::Direct;
                Ok(reply)
            }
            Err(DirectFailure::Refused(error))
                if self.root_mode == RootMode::Probe && is_bad_match(&error) =>
            {
                // Rootless XWayland has no readable root framebuffer and
                // answers BadMatch for every GetImage on a window drawable.
                // Copying the rectangle into a pixmap and reading that back
                // still yields the visible pixels, so that becomes the mode.
                self.root_mode = RootMode::Copy;
                if !self.copy_fallback_reported {
                    self.copy_fallback_reported = true;
                    // Informational, not a failure: the fallback works. Showing
                    // the raw X error here would read as a fault in normal
                    // XWayland operation and bury the reason it happened.
                    eprintln!(
                        "x11: this server refuses direct root reads (normal under XWayland); \
                         reading the screen through an off-screen copy instead"
                    );
                }
                self.copy_snapshot(root).map_err(|failure| match failure {
                    // The copy path failing is the end of the road: say what is
                    // actually wrong instead of only echoing the X error.
                    GrabFailure::Fatal(copy_error) => GrabFailure::Fatal(format!(
                        "this X11 server refuses to read the root window (normal under \
                         XWayland); capture the screen through the portal/PipeWire path \
                         instead (GetImage: {error:?}; off-screen copy: {copy_error})"
                    )),
                    GrabFailure::Retry(reason) => GrabFailure::Retry(reason),
                })
            }
            // The direct path already worked once on this server, so a later
            // refusal is not the XWayland limitation; report it as-is.
            Err(DirectFailure::Refused(error)) => Err(GrabFailure::Fatal(format!(
                "could not read the root window: {error:?}"
            ))),
            Err(DirectFailure::Connection(reason)) => Err(GrabFailure::Fatal(reason)),
        }
    }

    /// `GetImage` on `drawable`, keeping "the server refused it" apart from "the
    /// connection died" so only the former can trigger the copy fallback.
    fn direct_image(
        &self,
        drawable: Window,
        x: i16,
        y: i16,
    ) -> Result<GetImageReply, DirectFailure> {
        let (_, _, width, height) = self.rect();
        let cookie = self
            .conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                drawable,
                x,
                y,
                width,
                height,
                plane_mask(self.grab.depth),
            )
            .map_err(|error| {
                DirectFailure::Connection(format!("X11 connection failed: {error}"))
            })?;
        cookie.reply().map_err(|error| match error {
            ReplyError::X11Error(_) => DirectFailure::Refused(error),
            ReplyError::ConnectionError(inner) => {
                DirectFailure::Connection(format!("X11 connection failed: {inner}"))
            }
        })
    }

    fn snapshot_window(&mut self, window: Window) -> Result<GetImageReply, GrabFailure> {
        let composite = if self.composite {
            self.composite_snapshot(window)
        } else {
            None
        };
        if let Some(reply) = composite {
            return Ok(reply);
        }

        // Fallback: read the window drawable directly. It carries the real
        // contents while the window is mapped and unobscured, and it is the one
        // path left when Composite is unavailable.
        let (_, _, width, height) = self.rect();
        let cookie = self
            .conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                window,
                0,
                0,
                width,
                height,
                plane_mask(self.grab.depth),
            )
            .map_err(|error| GrabFailure::Fatal(format!("X11 connection failed: {error}")))?;
        match cookie.reply() {
            Ok(reply) => Ok(reply),
            Err(error) => Err(classify_window_error(&self.conn, window, error)),
        }
    }

    /// The window's off-screen pixmap through Composite, or `None` when the
    /// path is unavailable for this window.
    ///
    /// Note that the pixmap is *not* created first: `NameWindowPixmap` creates
    /// it from the client-allocated id, and pre-creating it makes the server
    /// answer `BadIDChoice` because the id is already in use.
    fn composite_snapshot(&mut self, window: Window) -> Option<GetImageReply> {
        let pixmap = self.conn.generate_id().ok()?;
        self.conn
            .composite_name_window_pixmap(window, pixmap)
            .ok()?
            .check()
            .ok()?;

        let (_, _, width, height) = self.rect();
        let reply = self
            .conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                pixmap,
                0,
                0,
                width,
                height,
                plane_mask(self.grab.depth),
            )
            .ok()?
            .reply()
            .ok();
        // The reply owns its pixel bytes, so the pixmap goes straight back to
        // the server. Keeping one per frame would exhaust the server's XID
        // space within minutes at 60 fps.
        let _ = self.conn.free_pixmap(pixmap);
        reply
    }

    /// Copy the target rectangle into a retained pixmap and read that back.
    ///
    /// This is the generic route for servers that refuse `GetImage` on a window
    /// drawable (rootless XWayland). On a server with a real framebuffer the
    /// result is identical to reading the drawable directly. The pixmap and GC
    /// are kept for the life of the capturer: they are framebuffer-sized, and
    /// re-creating them per frame would cost a server-side allocation every
    /// tick. They are released when the connection is dropped.
    fn copy_snapshot(&mut self, drawable: Window) -> Result<GetImageReply, GrabFailure> {
        let (pixmap, gc) = self.copy_scratch()?;
        let (x, y, width, height) = self.rect();
        self.conn
            .copy_area(drawable, pixmap, gc, x, y, 0, 0, width, height)
            .map_err(|error| GrabFailure::Fatal(format!("X11 connection failed: {error}")))?
            .check()
            .map_err(|error| {
                GrabFailure::Fatal(format!("could not copy the capture rectangle: {error}"))
            })?;
        self.conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                pixmap,
                0,
                0,
                width,
                height,
                plane_mask(self.grab.depth),
            )
            .map_err(|error| GrabFailure::Fatal(format!("X11 connection failed: {error}")))?
            .reply()
            .map_err(|error| {
                GrabFailure::Fatal(format!("could not read the copied rectangle: {error}"))
            })
    }

    fn copy_scratch(&mut self) -> Result<(Pixmap, Gcontext), GrabFailure> {
        if let Some(scratch) = self.copy_scratch {
            return Ok(scratch);
        }
        let (_, _, width, height) = self.rect();
        let drawable = self.grab.drawable();
        let pixmap = self.conn.generate_id().map_err(|error| {
            GrabFailure::Fatal(format!("could not allocate an X11 id: {error}"))
        })?;
        self.conn
            .create_pixmap(self.grab.depth, pixmap, drawable, width, height)
            .map_err(|error| GrabFailure::Fatal(format!("X11 connection failed: {error}")))?
            .check()
            .map_err(|error| {
                GrabFailure::Fatal(format!("could not create the capture pixmap: {error}"))
            })?;
        let gc = self.conn.generate_id().map_err(|error| {
            GrabFailure::Fatal(format!("could not allocate an X11 id: {error}"))
        })?;
        self.conn
            .create_gc(gc, drawable, &CreateGCAux::new())
            .map_err(|error| GrabFailure::Fatal(format!("X11 connection failed: {error}")))?
            .check()
            .map_err(|error| {
                GrabFailure::Fatal(format!("could not create the capture GC: {error}"))
            })?;
        self.copy_scratch = Some((pixmap, gc));
        Ok((pixmap, gc))
    }

    fn rect(&self) -> (i16, i16, u16, u16) {
        (self.grab.x, self.grab.y, self.grab.width, self.grab.height)
    }
}

/// Grab the next frame and turn it into BGRA (cropped when requested).
///
/// `Ok(None)` means "drop this frame": the reason has been logged once through
/// `warnings`. `Err` is fatal and ends the capture loop.
fn grab_frame(
    grabber: &mut X11Grabber,
    crop_area: Option<&Area>,
    crop_spare: &mut Option<Vec<u8>>,
    warnings: &mut Warnings,
) -> Result<Option<EncodedFrame>, String> {
    let reply = match grabber.snapshot() {
        Ok(reply) => reply,
        Err(GrabFailure::Retry(reason)) => {
            if !warnings.retry {
                warnings.retry = true;
                eprintln!("x11: {reason}; dropping frames until a grab succeeds");
            }
            return Ok(None);
        }
        Err(GrabFailure::Fatal(reason)) => return Err(reason),
    };

    let grab = &grabber.grab;
    let width = usize::from(grab.width);
    let height = usize::from(grab.height);
    // Checked so a nonsensical geometry can never overflow `usize` on a 32-bit
    // target (65535 * 65535 * 4 does not fit in 32 bits).
    let expected = width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(4));
    let Some(expected) = expected else {
        return Ok(None);
    };

    // 32 bpp means four bytes per pixel; a 32-bit scanline pad means the reply
    // rows are already tightly packed (no stride to walk around).
    if grab.bits_per_pixel != 32 || grab.scanline_pad != 32 || reply.data.len() < expected {
        if !warnings.layout {
            warnings.layout = true;
            eprintln!(
                "x11: unexpected image layout ({} bpp, {}-bit scanline pad, {} bytes for \
                 {width}x{height}); dropping frames",
                grab.bits_per_pixel,
                grab.scanline_pad,
                reply.data.len(),
            );
        }
        return Ok(None);
    }

    match encode_bgra_owned_with_spare(reply.data, width, height, crop_area, Some(crop_spare)) {
        Some(frame) => Ok(Some(frame)),
        None => {
            if !warnings.layout {
                warnings.layout = true;
                eprintln!("x11: frame conversion produced a short buffer; dropping frames");
            }
            Ok(None)
        }
    }
}

/// Decide whether a failed window grab is transient or fatal.
///
/// A destroyed window is a normal event during a long capture, not a reason to
/// panic; the loop ends with one diagnostic. A temporarily unmapped window
/// (`BadMatch`) is different: the window still exists, so the frame is dropped
/// and the next tick tries again.
fn classify_window_error(conn: &RustConnection, window: Window, error: ReplyError) -> GrabFailure {
    match error {
        ReplyError::ConnectionError(error) => {
            GrabFailure::Fatal(format!("X11 connection failed: {error}"))
        }
        ReplyError::X11Error(error) => {
            // A successful attributes reply proves the window is still there.
            match conn.get_window_attributes(window) {
                Ok(cookie) => match cookie.reply() {
                    Ok(_) => {
                        GrabFailure::Retry(format!("window {window:#010x} grab failed ({error:?})"))
                    }
                    Err(ReplyError::X11Error(_)) => {
                        GrabFailure::Fatal(format!("window {window:#010x} is gone ({error:?})"))
                    }
                    Err(ReplyError::ConnectionError(inner)) => {
                        GrabFailure::Fatal(format!("X11 connection failed: {inner}"))
                    }
                },
                Err(inner) => GrabFailure::Fatal(format!("X11 connection failed: {inner}")),
            }
        }
    }
}

/// Whether `error` is the `BadMatch` that XWayland's unreadable root produces.
///
/// Only that specific refusal triggers the copy fallback: any other X error is
/// a real problem and should surface instead of being papered over.
fn is_bad_match(error: &ReplyError) -> bool {
    matches!(error, ReplyError::X11Error(error) if error.error_kind == ErrorKind::Match)
}

/// Plane mask covering exactly the planes a `depth`-bit drawable has.
///
/// `!0` (all 32 planes) is rejected by some servers even for a `ZPixmap`
/// request on a 24-bit drawable, because the mask names planes the drawable
/// does not have. Xlib's `AllPlanes` is right for the depth it is used with,
/// not universally.
fn plane_mask(depth: u8) -> u32 {
    match depth {
        // A depth of 0 never reaches here: `pixel_format` rejects any depth the
        // server does not advertise a pixmap format for.
        0..=31 => (1u32 << depth) - 1,
        _ => u32::MAX,
    }
}

/// Whether the Composite path is usable for `window`.
///
/// Any X error from the redirect is deliberately not fatal: a compositor may
/// already have redirected the window (a `MANUAL` redirect by another client
/// answers `BadAccess`), in which case `NameWindowPixmap` still works and still
/// yields the window's real content. Only a server without the extension turns
/// the path off.
fn composite_available(conn: &RustConnection, window: Window) -> bool {
    match conn.composite_redirect_window(window, Redirect::AUTOMATIC) {
        Ok(cookie) => match cookie.check() {
            Ok(()) | Err(ReplyError::X11Error(_)) => true,
            Err(ReplyError::ConnectionError(_)) => false,
        },
        Err(ConnectionError::UnsupportedExtension) => false,
        Err(_) => false,
    }
}

/// Convert owned packed X11 pixels to BGRA and apply `crop_area`.
///
/// `source` must already be validated as tightly packed 32-bpp `B,G,R,X` with
/// at least `width * height * 4` bytes. Uncropped frames (or crops outside /
/// covering the full frame) are converted in-place with zero extra allocation.
/// Large sub-rectangle crops (`out_len >= source.capacity() / 2`) compact and
/// convert in-place inside `source`; smaller crops reuse `spare` (shrinking if
/// oversized) so a tiny crop of a large frame never pins the full reply buffer.
fn encode_bgra_owned_with_spare(
    mut source: Vec<u8>,
    width: usize,
    height: usize,
    crop_area: Option<&Area>,
    spare: Option<&mut Option<Vec<u8>>>,
) -> Option<EncodedFrame> {
    let full_len = width.checked_mul(height)?.checked_mul(4)?;
    if source.len() < full_len {
        return None;
    }

    let Some((x, y, crop_width, crop_height)) =
        crop_area.and_then(|area| crop_rect(area, width, height))
    else {
        // No crop, or a crop that names nothing inside the frame: convert
        // in-place and hand the reply buffer straight downstream.
        source.truncate(full_len);
        let out_len = bgrx_to_bgra_in_place(&mut source);
        source.truncate(out_len);
        return Some(EncodedFrame {
            width: width as i32,
            height: height as i32,
            data: source,
            used_spare: false,
        });
    };

    if x == 0 && y == 0 && crop_width == width && crop_height == height {
        source.truncate(full_len);
        let out_len = bgrx_to_bgra_in_place(&mut source);
        source.truncate(out_len);
        return Some(EncodedFrame {
            width: width as i32,
            height: height as i32,
            data: source,
            used_spare: false,
        });
    }

    let out_len = crop_width * crop_height * 4;
    if out_len >= source.capacity() / 2 {
        let written =
            bgrx_to_bgra_rect_in_place(&mut source, width * 4, x, y, crop_width, crop_height)?;
        if written != out_len {
            return None;
        }
        source.truncate(written);
        return Some(EncodedFrame {
            width: crop_width as i32,
            height: crop_height as i32,
            data: source,
            used_spare: false,
        });
    }

    let mut data = match spare.and_then(Option::take) {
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
    bgrx_to_bgra_rect_into(&source, width * 4, x, y, crop_width, crop_height, &mut data);
    if data.len() != out_len {
        return None;
    }
    Some(EncodedFrame {
        width: crop_width as i32,
        height: crop_height as i32,
        data,
        used_spare: true,
    })
}

#[cfg(test)]
fn encode_bgra_owned(
    source: Vec<u8>,
    width: usize,
    height: usize,
    crop_area: Option<&Area>,
) -> Option<EncodedFrame> {
    encode_bgra_owned_with_spare(source, width, height, crop_area, None)
}

/// Compute the crop rectangle for `area` inside a `width`x`height` frame.
///
/// `Area` coordinates are `f64` target coordinates, so the origin and the size
/// are floored to whole pixels. The rectangle is clamped to the frame: a
/// negative origin starts at 0 and an overhanging edge stops at the frame
/// border. A rectangle that ends up empty (outside the frame, or a zero/NaN
/// size) returns `None`, which callers treat as "no crop".
fn crop_rect(area: &Area, width: usize, height: usize) -> Option<(usize, usize, usize, usize)> {
    let (origin_x, origin_y) = (area.origin.x, area.origin.y);
    let (size_width, size_height) = (area.size.width, area.size.height);
    if !origin_x.is_finite()
        || !origin_y.is_finite()
        || !size_width.is_finite()
        || !size_height.is_finite()
    {
        return None;
    }

    let left = origin_x.floor();
    let top = origin_y.floor();
    let right = (left + size_width.floor()).floor();
    let bottom = (top + size_height.floor()).floor();
    if right <= left || bottom <= top {
        return None;
    }

    // `as usize` on an f64 saturates, and the values are finite here, so an
    // out-of-frame coordinate becomes a large number and is clamped below.
    let x0 = left.max(0.0) as usize;
    let y0 = top.max(0.0) as usize;
    let x1 = right.min(width as f64) as usize;
    let y1 = bottom.min(height as f64) as usize;
    let (x0, y0) = (x0.min(width), y0.min(height));
    let (crop_width, crop_height) = (x1.saturating_sub(x0), y1.saturating_sub(y0));
    if crop_width == 0 || crop_height == 0 {
        return None;
    }
    Some((x0, y0, crop_width, crop_height))
}

/// Resolve a monitor name atom to a clamped rectangle inside the root window.
fn grab_monitor(
    conn: &RustConnection,
    root: Window,
    monitor: u32,
    root_size: (u16, u16),
) -> Result<Grab, LinCapError> {
    let reply = conn
        .randr_get_monitors(root, true)
        .map_err(|error| {
            LinCapError::new(format!(
                "could not query RandR monitors (RandR 1.5 is required for monitor capture): \
                 {error}"
            ))
        })?
        .reply()
        .map_err(|error| LinCapError::new(format!("could not query RandR monitors: {error}")))?;
    let info = reply
        .monitors
        .iter()
        .find(|info| info.name == monitor)
        .ok_or_else(|| {
            LinCapError::new(format!(
                "monitor {monitor} is not connected (the monitor list changed since enumeration)"
            ))
        })?;

    // RandR allows a monitor to extend past the root window (e.g. while the
    // layout is being reconfigured); clamp so `GetImage` stays inside the
    // drawable instead of failing with BadMatch.
    let (root_width, root_height) = (i32::from(root_size.0), i32::from(root_size.1));
    let left = i32::from(info.x).clamp(0, root_width);
    let top = i32::from(info.y).clamp(0, root_height);
    let right = (i32::from(info.x) + i32::from(info.width)).clamp(0, root_width);
    let bottom = (i32::from(info.y) + i32::from(info.height)).clamp(0, root_height);
    if right <= left || bottom <= top {
        return Err(LinCapError::new(format!(
            "monitor {monitor} lies outside the {root_width}x{root_height} root window"
        )));
    }
    // `GetImage` takes signed coordinates, so a root wider than 32767 pixels
    // cannot be addressed at its right edge; report that instead of wrapping.
    let x = i16::try_from(left).map_err(|_| {
        LinCapError::new(format!(
            "monitor {monitor} starts at x={left}, which X11 cannot address"
        ))
    })?;
    let y = i16::try_from(top).map_err(|_| {
        LinCapError::new(format!(
            "monitor {monitor} starts at y={top}, which X11 cannot address"
        ))
    })?;

    grab_root_at(
        conn,
        root,
        x,
        y,
        (right - left) as u16,
        (bottom - top) as u16,
    )
}

/// The whole root window.
fn grab_root(
    conn: &RustConnection,
    root: Window,
    root_size: (u16, u16),
) -> Result<Grab, LinCapError> {
    grab_root_at(conn, root, 0, 0, root_size.0, root_size.1)
}

fn grab_root_at(
    conn: &RustConnection,
    root: Window,
    x: i16,
    y: i16,
    width: u16,
    height: u16,
) -> Result<Grab, LinCapError> {
    if width == 0 || height == 0 {
        return Err(LinCapError::new(
            "the X11 root window has a zero-sized area to capture".to_owned(),
        ));
    }
    let depth = conn
        .setup()
        .roots
        .iter()
        .find(|screen| screen.root == root)
        .map(|screen| screen.root_depth)
        .unwrap_or(24);
    let (bits_per_pixel, scanline_pad) = pixel_format(conn, depth)?;
    Ok(Grab {
        kind: GrabKind::Root(root),
        x,
        y,
        width,
        height,
        depth,
        bits_per_pixel,
        scanline_pad,
    })
}

/// Validate a window id and freeze its geometry.
fn grab_window(conn: &RustConnection, window: Window) -> Result<Grab, LinCapError> {
    // Asking for the attributes first turns "no such window" into a descriptive
    // error; it also rejects InputOnly windows, which have no pixels to read.
    let attributes = conn
        .get_window_attributes(window)
        .map_err(|error| {
            LinCapError::new(format!(
                "could not query X11 window {window:#010x}: {error}"
            ))
        })?
        .reply()
        .map_err(|error| {
            LinCapError::new(format!(
                "X11 window {window:#010x} is not capturable (it may have closed): {error}"
            ))
        })?;
    if attributes.class == WindowClass::INPUT_ONLY {
        return Err(LinCapError::new(format!(
            "X11 window {window:#010x} is input-only and has no contents to capture"
        )));
    }

    let geometry = conn
        .get_geometry(window)
        .map_err(|error| {
            LinCapError::new(format!(
                "could not query X11 window {window:#010x}: {error}"
            ))
        })?
        .reply()
        .map_err(|error| {
            LinCapError::new(format!(
                "X11 window {window:#010x} is not capturable: {error}"
            ))
        })?;
    if geometry.width == 0 || geometry.height == 0 {
        return Err(LinCapError::new(format!(
            "X11 window {window:#010x} is {}x{}: nothing to capture",
            geometry.width, geometry.height
        )));
    }

    let (bits_per_pixel, scanline_pad) = pixel_format(conn, geometry.depth)?;
    Ok(Grab {
        kind: GrabKind::Window(window),
        x: 0,
        y: 0,
        width: geometry.width,
        height: geometry.height,
        depth: geometry.depth,
        bits_per_pixel,
        scanline_pad,
    })
}

/// `(bits_per_pixel, scanline_pad)` the server reports for `depth`.
fn pixel_format(conn: &RustConnection, depth: u8) -> Result<(u8, u8), LinCapError> {
    conn.setup()
        .pixmap_formats
        .iter()
        .find(|format| format.depth == depth)
        .map(|format| (format.bits_per_pixel, format.scanline_pad))
        .ok_or_else(|| {
            LinCapError::new(format!(
                "the X11 server reports no pixmap format for depth {depth}"
            ))
        })
}

fn connect_error(error: ConnectError) -> LinCapError {
    let display = std::env::var("DISPLAY").unwrap_or_else(|_| "<unset>".to_owned());
    LinCapError::new(format!(
        "could not connect to the X11 display {display:?}: {error}"
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;
    use crate::{
        capturer::{Point, Size},
        frame::{Frame, VideoFrame},
    };

    fn area(x: f64, y: f64, width: f64, height: f64) -> Area {
        Area {
            origin: Point { x, y },
            size: Size { width, height },
        }
    }

    #[test]
    fn crop_rect_clamps_to_the_frame_and_floors_fractions() {
        // Plain inner rectangle; fractions are floored, never rounded up past
        // the requested region.
        assert_eq!(
            crop_rect(&area(10.9, 20.2, 100.7, 50.9), 200, 100),
            Some((10, 20, 100, 50))
        );
        // Overhanging right/bottom edges are clamped to the frame.
        assert_eq!(
            crop_rect(&area(150.0, 50.0, 100.0, 100.0), 200, 100),
            Some((150, 50, 50, 50))
        );
        // Negative origin clamps to zero rather than underflowing.
        assert_eq!(
            crop_rect(&area(-40.0, -10.0, 100.0, 60.0), 200, 100),
            Some((0, 0, 60, 50))
        );
        // The whole frame is a valid crop.
        assert_eq!(
            crop_rect(&area(0.0, 0.0, 200.0, 100.0), 200, 100),
            Some((0, 0, 200, 100))
        );
    }

    #[test]
    fn crop_rect_rejects_empty_or_outside_rectangles() {
        // Entirely outside the frame: "ignore the crop".
        assert_eq!(crop_rect(&area(500.0, 0.0, 10.0, 10.0), 200, 100), None);
        assert_eq!(crop_rect(&area(0.0, 500.0, 10.0, 10.0), 200, 100), None);
        // A negative origin plus a size that still ends left/above the frame.
        assert_eq!(crop_rect(&area(-100.0, -100.0, 50.0, 50.0), 200, 100), None);
        // Zero, negative and non-finite sizes.
        assert_eq!(crop_rect(&area(0.0, 0.0, 0.0, 10.0), 200, 100), None);
        assert_eq!(crop_rect(&area(0.0, 0.0, 10.0, 0.0), 200, 100), None);
        assert_eq!(crop_rect(&area(0.0, 0.0, -10.0, 10.0), 200, 100), None);
        assert_eq!(crop_rect(&area(f64::NAN, 0.0, 10.0, 10.0), 200, 100), None);
        assert_eq!(
            crop_rect(&area(0.0, 0.0, f64::INFINITY, 10.0), 200, 100),
            None
        );
        // A zero-sized frame has nothing to crop out of.
        assert_eq!(crop_rect(&area(0.0, 0.0, 10.0, 10.0), 0, 0), None);
    }

    #[test]
    fn encode_bgra_applies_crops_at_offsets() {
        // 4x3 frame whose source pixels are [i, i, i, 0], so the row and
        // column of every pixel are recoverable from its BGRA bytes.
        let mut source = Vec::new();
        for index in 0..12u8 {
            source.extend_from_slice(&[index, index, index, 0]);
        }

        let full = encode_bgra_owned(source.clone(), 4, 3, None).unwrap();
        assert_eq!((full.width, full.height), (4, 3));
        assert_eq!(full.data.len(), 4 * 3 * 4);
        assert_eq!(&full.data[..4], &[0, 0, 0, 255]);

        // Full-frame crop takes the in-place fast path and matches uncropped.
        let whole = area(0.0, 0.0, 4.0, 3.0);
        let full_crop = encode_bgra_owned(source.clone(), 4, 3, Some(&whole)).unwrap();
        assert_eq!((full_crop.width, full_crop.height), (4, 3));
        assert_eq!(full_crop.data, full.data);

        // Trailing bytes beyond width*height*4 are truncated on the in-place path.
        let mut padded_src = source.clone();
        padded_src.extend_from_slice(&[9, 9, 9, 9]);
        let trimmed = encode_bgra_owned(padded_src, 4, 3, None).unwrap();
        assert_eq!(trimmed.data, full.data);

        // 2x1 at (0, 1): the second row, left column. A crop with x == 0 but
        // y > 0 must start at row 1, not at the top of the frame.
        let second_row = area(0.0, 1.0, 2.0, 1.0);
        let frame = encode_bgra_owned(source.clone(), 4, 3, Some(&second_row)).unwrap();
        assert_eq!((frame.width, frame.height), (2, 1));
        assert_eq!(
            frame.data,
            [4, 4, 4, 255, 5, 5, 5, 255],
            "x == 0 crop did not skip the rows above it"
        );

        // 2x1 at (2, 1): the same row, with an x offset.
        let offset = area(2.0, 1.0, 2.0, 1.0);
        let frame = encode_bgra_owned(source.clone(), 4, 3, Some(&offset)).unwrap();
        assert_eq!((frame.width, frame.height), (2, 1));
        assert_eq!(frame.data, [6, 6, 6, 255, 7, 7, 7, 255]);

        // 1x2 at (3, 1): one column, two rows.
        let column = area(3.0, 1.0, 1.0, 2.0);
        let frame = encode_bgra_owned(source.clone(), 4, 3, Some(&column)).unwrap();
        assert_eq!((frame.width, frame.height), (1, 2));
        assert_eq!(frame.data, [7, 7, 7, 255, 11, 11, 11, 255]);

        // A crop outside the frame is ignored and the whole frame is returned.
        let outside = area(40.0, 40.0, 4.0, 4.0);
        let frame = encode_bgra_owned(source, 4, 3, Some(&outside)).unwrap();
        assert_eq!((frame.width, frame.height), (4, 3));
        assert_eq!(frame.data.len(), 4 * 3 * 4);
    }

    #[test]
    fn encode_bgra_reuses_source_for_large_crops_and_spare_for_small_crops() {
        let mut source = Vec::new();
        for index in 0..64u8 {
            source.extend_from_slice(&[index, index.wrapping_add(1), index.wrapping_add(2), 0]);
        }

        // Large crop (7x8 = 56 px >= 64/2 = 32 px) starting at x=1, y=0 forces
        // overlapping rows and must compact in-place with zero extra allocation.
        let large = area(1.0, 0.0, 7.0, 8.0);
        let mut spare = Some(Vec::with_capacity(16));
        let frame =
            encode_bgra_owned_with_spare(source.clone(), 8, 8, Some(&large), Some(&mut spare))
                .unwrap();
        assert!(!frame.used_spare);
        assert_eq!((frame.width, frame.height), (7, 8));
        assert!(spare.is_some(), "large crop must not consume spare");
        for y in 0..8usize {
            for x in 0..7usize {
                let src_i = y * 8 + (x + 1);
                let dst_i = (y * 7 + x) * 4;
                assert_eq!(
                    &frame.data[dst_i..dst_i + 4],
                    &[
                        src_i as u8,
                        (src_i as u8).wrapping_add(1),
                        (src_i as u8).wrapping_add(2),
                        255
                    ]
                );
            }
        }
        // Verify exact pointer reuse when passing owned `source` directly.
        let owned = source.clone();
        let owned_ptr = owned.as_ptr();
        let frame_direct = encode_bgra_owned_with_spare(owned, 8, 8, Some(&large), None).unwrap();
        assert_eq!(frame_direct.data.as_ptr(), owned_ptr);

        // Small crop (2x2 = 4 px < 64/2 = 32 px) consumes and reuses `spare`.
        let small = area(2.0, 3.0, 2.0, 2.0);
        let spare_buf = Vec::with_capacity(16);
        let spare_ptr = spare_buf.as_ptr();
        let mut spare = Some(spare_buf);
        let frame =
            encode_bgra_owned_with_spare(source, 8, 8, Some(&small), Some(&mut spare)).unwrap();
        assert!(frame.used_spare);
        assert!(spare.is_none());
        assert_eq!(frame.data.as_ptr(), spare_ptr);
        assert_eq!((frame.width, frame.height), (2, 2));
        assert_eq!(
            frame.data,
            vec![
                26, 27, 28, 255, 27, 28, 29, 255, 34, 35, 36, 255, 35, 36, 37, 255
            ]
        );
    }

    #[test]
    #[ignore = "timing"]
    fn encode_bgra_timing_report() {
        const W: usize = 1920;
        const H: usize = 1080;
        const ITERS: usize = 40;
        let source: Vec<u8> = (0..W * H * 4)
            .map(|i| (i.wrapping_mul(7) % 251) as u8)
            .collect();
        let crop = area(320.0, 180.0, 960.0, 540.0);

        // Full frame (no crop)
        let mut inputs: Vec<Vec<u8>> = (0..ITERS).map(|_| source.clone()).collect();
        let start = Instant::now();
        for slot in &mut inputs {
            let owned = std::mem::take(slot);
            let encoded = encode_bgra_owned(owned, W, H, None).unwrap();
            std::hint::black_box(encoded.data);
        }
        let elapsed = start.elapsed();
        println!(
            "x11 encode_bgra 1080p full   {:>8.3} ms/frame",
            elapsed.as_secs_f64() * 1e3 / ITERS as f64
        );

        // Cropped 960x540 at (320, 180)
        let mut inputs: Vec<Vec<u8>> = (0..ITERS).map(|_| source.clone()).collect();
        let start = Instant::now();
        for slot in &mut inputs {
            let owned = std::mem::take(slot);
            let encoded = encode_bgra_owned(owned, W, H, Some(&crop)).unwrap();
            std::hint::black_box(encoded.data);
        }
        let elapsed = start.elapsed();
        println!(
            "x11 encode_bgra 1080p->540p  {:>8.3} ms/frame",
            elapsed.as_secs_f64() * 1e3 / ITERS as f64
        );
    }

    fn test_frame_channel() -> (FrameSender, crate::capturer::FrameReceiver) {
        #[cfg(not(feature = "hotpath"))]
        {
            mpsc::sync_channel(2)
        }
        #[cfg(feature = "hotpath")]
        {
            hotpath::channel!(
                mpsc::sync_channel::<crate::capturer::engine::ChannelItem>(2),
                capacity = 2,
                label = "x11 test"
            )
        }
    }

    #[test]
    #[ignore = "needs a live X server"]
    fn capture_root_smoke() {
        // The whole root window: the one target a live XWayland/Xorg server
        // always has. `Monitor(0)` is the "entire desktop" grab.
        let options = Options {
            fps: 30,
            ..Options::default()
        };
        let (tx, rx) = test_frame_channel();
        let mut capturer = create_capturer(&options, tx, X11CaptureTarget::Monitor(0))
            .unwrap_or_else(|error| panic!("could not create an X11 capturer: {error}"));

        capturer.start_capture();
        for index in 0..3 {
            let item = rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap_or_else(|error| panic!("no frame {index} within 2 s: {error}"));
            match item {
                Frame::Video(VideoFrame::BGRA(frame)) => {
                    assert!(
                        frame.width > 0 && frame.height > 0,
                        "empty frame dimensions"
                    );
                    assert_eq!(
                        frame.data.len(),
                        (frame.width as usize) * (frame.height as usize) * 4,
                        "BGRA frame length does not match its dimensions"
                    );
                    let last = frame.data.len() - 8;
                    println!(
                        "frame {index}: {}x{} first={:?} last={:?}",
                        frame.width,
                        frame.height,
                        &frame.data[..8],
                        &frame.data[last..]
                    );
                }
                _ => panic!("frame {index} was not a BGRA video frame"),
            }
        }
        capturer.stop_capture();
        // Idempotent: the second call must be a no-op, not a double join/panic.
        capturer.stop_capture();
    }

    #[test]
    #[ignore = "needs a live X server"]
    fn a_bogus_window_is_an_error_not_a_panic() {
        let (tx, _rx) = test_frame_channel();
        // `u32::MAX` is outside every server's XID range, so this can only
        // fail -- the point is that it fails as `Err`, not as a panic.
        let result = create_capturer(&Options::default(), tx, X11CaptureTarget::Window(u32::MAX));
        match result {
            Ok(_) => panic!("capturing a bogus window id unexpectedly succeeded"),
            Err(error) => println!("bogus window id rejected with: {error}"),
        }
    }

    /// End-to-end check of the Composite window path: create a solid-colour
    /// X11 window, capture it by id, and require the pixels to be that colour.
    #[test]
    #[ignore = "needs a live X server"]
    fn capture_window_smoke() {
        const RED: u32 = 0x00ff_0000;

        let (conn, screen_num) =
            x11rb::connect(None).expect("could not connect for the test window");
        let screen = &conn.setup().roots[screen_num];
        let window: Window = conn.generate_id().expect("could not allocate a window id");
        conn.create_window(
            screen.root_depth,
            window,
            screen.root,
            10,
            10,
            64,
            48,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &x11rb::protocol::xproto::CreateWindowAux::new().background_pixel(RED),
        )
        .expect("could not create the test window")
        .check()
        .expect("the server refused the test window");
        conn.map_window(window)
            .expect("could not map the test window")
            .check()
            .expect("the server refused to map the test window");
        // Give the server a moment to expose the window before its contents are
        // read; an immediate GetImage can race the map on a compositing server.
        thread::sleep(Duration::from_millis(300));

        let options = Options {
            fps: 30,
            ..Options::default()
        };
        let (tx, rx) = test_frame_channel();
        let mut capturer = create_capturer(&options, tx, X11CaptureTarget::Window(window))
            .unwrap_or_else(|error| panic!("could not create a window capturer: {error}"));
        capturer.start_capture();
        let item = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("no window frame within 2 s");
        capturer.stop_capture();

        match item {
            Frame::Video(VideoFrame::BGRA(frame)) => {
                assert_eq!((frame.width, frame.height), (64, 48));
                assert_eq!(frame.data.len(), 64 * 48 * 4);
                // BGRA of an opaque red window.
                let first = &frame.data[..4];
                println!(
                    "window frame: {}x{} first={:?}",
                    frame.width, frame.height, first
                );
                assert_eq!(
                    first,
                    &[0, 0, 255, 255],
                    "the window pixels are not the background colour"
                );
            }
            _ => panic!("the window frame was not a BGRA video frame"),
        }
    }
}
