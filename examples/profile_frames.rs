//! Display-free profiling harness for the frame hot path.
//!
//! Plain throughput numbers (no features, no extra dependencies):
//!
//! ```text
//! cargo run --release --example profile_frames
//! ```
//!
//! The full hotpath report — per-function calls/avg/P95/total plus allocation
//! bytes — on top of the same workload:
//!
//! ```text
//! cargo run --release --example profile_frames --features hotpath,hotpath-alloc
//! ```
//!
//! Why synthetic buffers: these are the exact functions that run once per
//! captured frame (a 1080p BGRA frame is ~8.3 MB, so at 60 fps this code moves
//! half a gigabyte per second). Measuring them needs no display, no portal
//! prompt and no capture permission, which makes the numbers reproducible in CI
//! and diffable across commits.
//!
//! Each benchmark takes ownership of a pre-built frame via `mem::take`, so the
//! measured cost is the conversion itself and *not* a defensive clone of the
//! source buffer (the public converters take `Vec<u8>` by value).

//! Measured on a x86_64 dev box, 1280x720, release, before vs. after the
//! single-pass rewrite of `src/frame/video.rs`:
//!
//! ```text
//!                      before            after
//! rgbx -> bgra    2.643 ms  2.8 GB/s   0.409 ms  18.0 GB/s   6.5x
//! rgb  -> bgra    2.593 ms  2.5 GB/s   0.477 ms  13.5 GB/s   5.4x
//! xbgr -> bgra    2.745 ms  2.7 GB/s   0.334 ms  22.1 GB/s   8.2x
//! bgrx -> bgra    2.772 ms  2.7 GB/s   0.350 ms  21.1 GB/s   7.9x
//! crop padded     6.294 ms  1.2 GB/s   0.353 ms  21.0 GB/s  17.8x
//! ```
//!
//! Re-run it before/after a change to the converters; the numbers are stable to
//! a few percent across runs, which is enough to catch a regression of this size
//! but not a 2% one (use `hotpath` for the per-function breakdown and `dhat` or
//! `cargo-flamegraph` when chasing something smaller).

use std::hint::black_box;
use std::time::{Duration, Instant};

use scap::capturer::{Capturer, Options};
use scap::frame::{
    AudioFrame, BGRAFrame, BGRFrame, BGRxFrame, Frame, RGBFrame, RGBxFrame, VideoFrame, XBGRFrame,
    YUVFrame, convert_bgra_to_rgb, convert_bgrx_to_bgra, convert_rgb_to_bgra, convert_rgbx_to_bgra,
    convert_xbgr_to_bgra, get_cropped_data, remove_alpha_channel,
};
use scap::{Display, Target, Window};

#[cfg(not(feature = "hotpath-alloc"))]
mod alloc_tracker {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

    pub struct CountingAllocator;

    static ALLOC_COUNT: AtomicU64 = AtomicU64::new(0);
    static DEALLOC_COUNT: AtomicU64 = AtomicU64::new(0);
    static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);
    static LIVE_BYTES: AtomicI64 = AtomicI64::new(0);
    static PEAK_LIVE_BYTES: AtomicU64 = AtomicU64::new(0);

    #[inline]
    fn record_alloc(size: usize) {
        ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(size as u64, Ordering::Relaxed);
        let live = LIVE_BYTES.fetch_add(size as i64, Ordering::Relaxed) + size as i64;
        if live > 0 {
            let live_u = live as u64;
            let mut peak = PEAK_LIVE_BYTES.load(Ordering::Relaxed);
            while live_u > peak {
                match PEAK_LIVE_BYTES.compare_exchange_weak(
                    peak,
                    live_u,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(actual) => peak = actual,
                }
            }
        }
    }

    unsafe impl GlobalAlloc for CountingAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let ptr = unsafe { System.alloc(layout) };
            if !ptr.is_null() {
                record_alloc(layout.size());
            }
            ptr
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            DEALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            LIVE_BYTES.fetch_sub(layout.size() as i64, Ordering::Relaxed);
            unsafe { System.dealloc(ptr, layout) };
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
            if !new_ptr.is_null() {
                ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
                DEALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
                ALLOC_BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
                let delta = new_size as i64 - layout.size() as i64;
                let live = LIVE_BYTES.fetch_add(delta, Ordering::Relaxed) + delta;
                if live > 0 {
                    let live_u = live as u64;
                    let mut peak = PEAK_LIVE_BYTES.load(Ordering::Relaxed);
                    while live_u > peak {
                        match PEAK_LIVE_BYTES.compare_exchange_weak(
                            peak,
                            live_u,
                            Ordering::Relaxed,
                            Ordering::Relaxed,
                        ) {
                            Ok(_) => break,
                            Err(actual) => peak = actual,
                        }
                    }
                }
            }
            new_ptr
        }
    }

    #[derive(Clone, Copy)]
    pub struct AllocStats {
        pub allocs: u64,
        pub bytes: u64,
        pub peak_live: u64,
    }

    pub fn reset() {
        ALLOC_COUNT.store(0, Ordering::Relaxed);
        DEALLOC_COUNT.store(0, Ordering::Relaxed);
        ALLOC_BYTES.store(0, Ordering::Relaxed);
        let cur = LIVE_BYTES.load(Ordering::Relaxed).max(0) as u64;
        PEAK_LIVE_BYTES.store(cur, Ordering::Relaxed);
    }

    pub fn snapshot() -> AllocStats {
        AllocStats {
            allocs: ALLOC_COUNT.load(Ordering::Relaxed),
            bytes: ALLOC_BYTES.load(Ordering::Relaxed),
            peak_live: PEAK_LIVE_BYTES.load(Ordering::Relaxed),
        }
    }
}

#[cfg(not(feature = "hotpath-alloc"))]
#[global_allocator]
static GLOBAL_ALLOC: alloc_tracker::CountingAllocator = alloc_tracker::CountingAllocator;

#[cfg(feature = "hotpath-alloc")]
mod alloc_tracker {
    #[derive(Clone, Copy)]
    pub struct AllocStats {
        pub allocs: u64,
        pub bytes: u64,
        pub peak_live: u64,
    }
    pub fn reset() {}
    pub fn snapshot() -> AllocStats {
        AllocStats {
            allocs: 0,
            bytes: 0,
            peak_live: 0,
        }
    }
}

fn peak_rss_mb() -> Option<f64> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmHWM:") {
                let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
                return Some(kb as f64 / 1024.0);
            }
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

fn print_struct_sizes() {
    println!("--- struct sizes (bytes) ---");
    let rows = [
        ("Frame", std::mem::size_of::<Frame>()),
        ("VideoFrame", std::mem::size_of::<VideoFrame>()),
        ("YUVFrame", std::mem::size_of::<YUVFrame>()),
        ("BGRAFrame", std::mem::size_of::<BGRAFrame>()),
        ("RGBFrame", std::mem::size_of::<RGBFrame>()),
        ("BGRFrame", std::mem::size_of::<BGRFrame>()),
        ("RGBxFrame", std::mem::size_of::<RGBxFrame>()),
        ("XBGRFrame", std::mem::size_of::<XBGRFrame>()),
        ("BGRxFrame", std::mem::size_of::<BGRxFrame>()),
        ("AudioFrame", std::mem::size_of::<AudioFrame>()),
        ("Options", std::mem::size_of::<Options>()),
        ("Capturer", std::mem::size_of::<Capturer>()),
        ("Target", std::mem::size_of::<Target>()),
        ("Window", std::mem::size_of::<Window>()),
        ("Display", std::mem::size_of::<Display>()),
    ];
    for (name, size) in rows {
        println!("  {name:<16} {size:>4} B");
    }
    println!();
}

/// Frame geometry. 1280x720 keeps one pre-built set of frames under ~90 MB
/// while still being large enough that per-call overhead is noise.
const W: usize = 1280;
const H: usize = 720;
const FRAMES: usize = 24;

const FULL_HD_W: usize = 1920;
const FULL_HD_H: usize = 1080;
const FULL_HD_FRAMES: usize = 16;

/// Bytes one frame occupies in its source layout.
const fn frame_bytes(w: usize, h: usize, bpp: usize) -> usize {
    w * h * bpp
}

/// A deterministic ramp, so two consecutive frames are never identical (which
/// would let the optimizer collapse work) and the buffer is not trivially
/// zero-filled (which some allocators hand back without touching pages).
fn synth_frames(w: usize, h: usize, count: usize, bpp: usize) -> Vec<Vec<u8>> {
    (0..count)
        .map(|frame| {
            let mut buf = vec![0u8; frame_bytes(w, h, bpp)];
            let mut state = 0x2545_f491_4f6c_dd1du64 ^ frame as u64;
            for word in buf.chunks_exact_mut(8) {
                // xorshift64: cheaper than per-byte work and just as opaque.
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                word.copy_from_slice(&state.to_le_bytes());
            }
            buf
        })
        .collect()
}

fn synth_padded_frames(w: usize, h: usize, stride_px: usize, count: usize) -> Vec<Vec<u8>> {
    let mut padded = synth_frames(w, h, count, 4);
    for frame in &mut padded {
        let mut widened = vec![0u8; stride_px * h * 4];
        for row in 0..h {
            let src = &frame[row * w * 4..(row + 1) * w * 4];
            widened[row * stride_px * 4..row * stride_px * 4 + w * 4].copy_from_slice(src);
        }
        *frame = widened;
    }
    padded
}

fn report(
    name: &str,
    src_bytes: usize,
    dst_bytes: usize,
    count: usize,
    elapsed: Duration,
    stats: alloc_tracker::AllocStats,
    checksum: usize,
) {
    let per_frame = elapsed.as_secs_f64() / count as f64;
    // Bytes logically touched per frame: one read of source, one write of output.
    let moved = (src_bytes + dst_bytes) * count;
    let gbs = moved as f64 / elapsed.as_secs_f64() / 1e9;
    let allocs_pf = stats.allocs as f64 / count as f64;
    let bytes_pf = stats.bytes as f64 / count as f64;
    let peak_mb = stats.peak_live as f64 / (1024.0 * 1024.0);
    println!(
        "{name:<26} {:>7.3} ms/f  {:>6.2} GB/s  alloc {:>4.2}/f  {:>10.0} B/f  peak {:>6.1} MB  (sink {checksum:x})",
        per_frame * 1e3,
        gbs,
        allocs_pf,
        bytes_pf,
        peak_mb,
    );
}

/// Runs `f` over a freshly synthesised frame set and prints the throughput.
/// The set is built *outside* the timed region so allocation of the inputs is
/// not attributed to the benchmark (hotpath's alloc table shows the same
/// separation, because only `call` is instrumented).
fn bench(
    name: &str,
    w: usize,
    h: usize,
    count: usize,
    src_bpp: usize,
    dst_bpp: usize,
    mut call: impl FnMut(&mut [Vec<u8>]) -> usize,
) {
    let mut frames = synth_frames(w, h, count, src_bpp);
    alloc_tracker::reset();
    let start = Instant::now();
    let checksum = call(&mut frames);
    let elapsed = start.elapsed();
    let stats = alloc_tracker::snapshot();
    report(
        name,
        frame_bytes(w, h, src_bpp),
        frame_bytes(w, h, dst_bpp),
        count,
        elapsed,
        stats,
        checksum,
    );
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
fn call_rgbx_to_bgra(frames: &mut [Vec<u8>], expected_len: usize) -> usize {
    let mut sink = 0;
    for slot in frames {
        let src = std::mem::take(slot);
        let out = convert_rgbx_to_bgra(src);
        debug_assert_eq!(out.len(), expected_len);
        sink ^= out[0] as usize;
        black_box(out);
    }
    sink
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
fn call_rgb_to_bgra(frames: &mut [Vec<u8>], expected_len: usize) -> usize {
    let mut sink = 0;
    for slot in frames {
        let src = std::mem::take(slot);
        let out = convert_rgb_to_bgra(src);
        debug_assert_eq!(out.len(), expected_len);
        sink ^= out[0] as usize;
        black_box(out);
    }
    sink
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
fn call_xbgr_to_bgra(frames: &mut [Vec<u8>], expected_len: usize) -> usize {
    let mut sink = 0;
    for slot in frames {
        let src = std::mem::take(slot);
        let out = convert_xbgr_to_bgra(src);
        debug_assert_eq!(out.len(), expected_len);
        sink ^= out[0] as usize;
        black_box(out);
    }
    sink
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
fn call_bgrx_to_bgra(frames: &mut [Vec<u8>], expected_len: usize) -> usize {
    let mut sink = 0;
    for slot in frames {
        let src = std::mem::take(slot);
        let out = convert_bgrx_to_bgra(src);
        debug_assert_eq!(out.len(), expected_len);
        sink ^= out[0] as usize;
        black_box(out);
    }
    sink
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
fn call_bgra_to_rgb(frames: &mut [Vec<u8>], expected_len: usize) -> usize {
    let mut sink = 0;
    for slot in frames {
        let src = std::mem::take(slot);
        let out = convert_bgra_to_rgb(src);
        debug_assert_eq!(out.len(), expected_len);
        sink ^= out[0] as usize;
        black_box(out);
    }
    sink
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
fn call_bgra_to_bgr(frames: &mut [Vec<u8>], expected_len: usize) -> usize {
    let mut sink = 0;
    for slot in frames {
        let src = std::mem::take(slot);
        let out = remove_alpha_channel(src);
        debug_assert_eq!(out.len(), expected_len);
        sink ^= out[0] as usize;
        black_box(out);
    }
    sink
}

/// Stride crop: a `stride`-wide row source cropped to `w` pixels of content.
/// This is the macOS path (`plane_bytes_per_row` is usually padded).
#[cfg_attr(feature = "hotpath", hotpath::measure)]
fn call_crop_rows(frames: &mut [Vec<u8>], stride_px: usize, w: usize, h: usize) -> usize {
    let expected_len = frame_bytes(w, h, 4);
    let mut sink = 0;
    for slot in frames {
        let src = std::mem::take(slot);
        let cropped = get_cropped_data(src, stride_px as i32, h as i32, w as i32);
        debug_assert_eq!(cropped.len(), expected_len);
        sink ^= cropped[0] as usize;
        black_box(cropped);
    }
    sink
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
fn bench_frame_queue_delivery() {
    const ITERS: usize = 200_000;
    let (tx, rx) = std::sync::mpsc::sync_channel::<Frame>(1);
    alloc_tracker::reset();
    let start = Instant::now();
    let mut received = 0usize;
    for i in 0..ITERS {
        let frame = Frame::Video(VideoFrame::BGRA(BGRAFrame {
            display_time: std::time::UNIX_EPOCH,
            width: 1920,
            height: 1080,
            data: Vec::new(),
        }));
        let _ = tx.try_send(frame);
        if i % 2 == 0 {
            if let Ok(f) = rx.try_recv() {
                black_box(f);
                received += 1;
            }
        }
    }
    let elapsed = start.elapsed();
    let stats = alloc_tracker::snapshot();
    let per_op_ns = elapsed.as_secs_f64() * 1e9 / ITERS as f64;
    println!(
        "{:<26} {:>7.1} ns/op  alloc {:>4.2}/op  {:>8.0} B/op  ({received} delivered, {ITERS} sends)",
        "queue try_send/try_recv",
        per_op_ns,
        stats.allocs as f64 / ITERS as f64,
        stats.bytes as f64 / ITERS as f64,
    );
}

fn run_suite(label: &str, w: usize, h: usize, count: usize, pad_px: usize) {
    println!("--- {label} ({w}x{h}, {count} frames/case) ---");
    let bgra_len = frame_bytes(w, h, 4);
    let rgb_len = frame_bytes(w, h, 3);
    bench("rgbx -> bgra", w, h, count, 4, 4, |f| {
        call_rgbx_to_bgra(f, bgra_len)
    });
    bench("rgb  -> bgra", w, h, count, 3, 4, |f| {
        call_rgb_to_bgra(f, bgra_len)
    });
    bench("xbgr -> bgra", w, h, count, 4, 4, |f| {
        call_xbgr_to_bgra(f, bgra_len)
    });
    bench("bgrx -> bgra", w, h, count, 4, 4, |f| {
        call_bgrx_to_bgra(f, bgra_len)
    });
    bench("bgra -> rgb", w, h, count, 4, 3, |f| {
        call_bgra_to_rgb(f, rgb_len)
    });
    bench("bgra -> bgr (drop alpha)", w, h, count, 4, 3, |f| {
        call_bgra_to_bgr(f, rgb_len)
    });
    bench("crop full width", w, h, count, 4, 4, |f| {
        call_crop_rows(f, w, w, h)
    });

    let stride_px = w + pad_px;
    let mut padded = synth_padded_frames(w, h, stride_px, count);
    alloc_tracker::reset();
    let start = Instant::now();
    let checksum = call_crop_rows(&mut padded, stride_px, w, h);
    let elapsed = start.elapsed();
    let stats = alloc_tracker::snapshot();
    report(
        "crop padded rows",
        frame_bytes(stride_px, h, 4),
        bgra_len,
        count,
        elapsed,
        stats,
        checksum,
    );
    println!();
}

// Installs the profiler and prints the per-function report on exit. With the
// feature off this attribute is not applied at all and `hotpath` is not a
// dependency of the build, so the plain numbers above cost nothing.
#[cfg_attr(feature = "hotpath", hotpath::main)]
fn main() {
    println!("scap frame hot path benchmark");
    println!(
        "features: hotpath={} hotpath-alloc={}\n",
        cfg!(feature = "hotpath"),
        cfg!(feature = "hotpath-alloc"),
    );

    print_struct_sizes();
    run_suite("720p", W, H, FRAMES, 16);
    run_suite("1080p", FULL_HD_W, FULL_HD_H, FULL_HD_FRAMES, 64);
    println!("--- channel delivery ---");
    bench_frame_queue_delivery();
    if let Some(rss) = peak_rss_mb() {
        println!("\npeak RSS (VmHWM): {rss:.1} MB");
    }
}
