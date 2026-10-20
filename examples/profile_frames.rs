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

use scap::frame::{
    convert_bgrx_to_bgra, convert_rgb_to_bgra, convert_rgbx_to_bgra, convert_xbgr_to_bgra,
    get_cropped_data,
};

/// Frame geometry. 1280x720 keeps one pre-built set of frames under ~90 MB
/// while still being large enough that per-call overhead is noise.
const W: usize = 1280;
const H: usize = 720;
const FRAMES: usize = 24;

/// Bytes one frame occupies in its source layout.
const fn frame_bytes(bpp: usize) -> usize {
    W * H * bpp
}

/// A deterministic ramp, so two consecutive frames are never identical (which
/// would let the optimizer collapse work) and the buffer is not trivially
/// zero-filled (which some allocators hand back without touching pages).
fn synth_frames(bpp: usize) -> Vec<Vec<u8>> {
    (0..FRAMES)
        .map(|frame| {
            let mut buf = vec![0u8; frame_bytes(bpp)];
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

fn report(name: &str, src_bytes: usize, elapsed: Duration, checksum: usize) {
    let per_frame = elapsed.as_secs_f64() / FRAMES as f64;
    // Bytes actually touched per frame: one read of the source, one write of
    // the BGRA destination.
    let moved = (src_bytes + frame_bytes(4)) * FRAMES;
    let gbs = moved as f64 / elapsed.as_secs_f64() / 1e9;
    println!(
        "{name:<24} {:>8.3} ms/frame   {gbs:>6.2} GB/s   (sink {checksum:x})",
        per_frame * 1e3
    );
}

/// Runs `f` over a freshly synthesised frame set and prints the throughput.
/// The set is built *outside* the timed region so allocation of the inputs is
/// not attributed to the benchmark (hotpath's alloc table shows the same
/// separation, because only `call` is instrumented).
fn bench(name: &str, bpp: usize, mut call: impl FnMut(&mut [Vec<u8>]) -> usize) {
    let mut frames = synth_frames(bpp);
    let start = Instant::now();
    let checksum = call(&mut frames);
    report(name, frame_bytes(bpp), start.elapsed(), checksum);
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
fn call_rgbx_to_bgra(frames: &mut [Vec<u8>]) -> usize {
    let mut sink = 0;
    for slot in frames {
        let src = std::mem::take(slot);
        let out = convert_rgbx_to_bgra(src);
        debug_assert_eq!(out.len(), frame_bytes(4));
        sink ^= out[0] as usize;
        black_box(out);
    }
    sink
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
fn call_rgb_to_bgra(frames: &mut [Vec<u8>]) -> usize {
    let mut sink = 0;
    for slot in frames {
        let src = std::mem::take(slot);
        let out = convert_rgb_to_bgra(src);
        debug_assert_eq!(out.len(), frame_bytes(4));
        sink ^= out[0] as usize;
        black_box(out);
    }
    sink
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
fn call_xbgr_to_bgra(frames: &mut [Vec<u8>]) -> usize {
    let mut sink = 0;
    for slot in frames {
        let src = std::mem::take(slot);
        let out = convert_xbgr_to_bgra(src);
        debug_assert_eq!(out.len(), frame_bytes(4));
        sink ^= out[0] as usize;
        black_box(out);
    }
    sink
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
fn call_bgrx_to_bgra(frames: &mut [Vec<u8>]) -> usize {
    let mut sink = 0;
    for slot in frames {
        let src = std::mem::take(slot);
        let out = convert_bgrx_to_bgra(src);
        debug_assert_eq!(out.len(), frame_bytes(4));
        sink ^= out[0] as usize;
        black_box(out);
    }
    sink
}

/// Stride crop: a `stride`-wide row source cropped to `W` pixels of content.
/// This is the macOS path (`plane_bytes_per_row` is usually padded).
#[cfg_attr(feature = "hotpath", hotpath::measure)]
fn call_crop_rows(frames: &mut [Vec<u8>]) -> usize {
    // 64 bytes of row padding, i.e. 16 pixels of slack past the content width.
    let stride_px = W + 16;
    let mut sink = 0;
    for slot in frames {
        let src = std::mem::take(slot);
        let cropped = get_cropped_data(src, stride_px as i32, H as i32, W as i32);
        debug_assert_eq!(cropped.len(), frame_bytes(4));
        sink ^= cropped[0] as usize;
        black_box(cropped);
    }
    sink
}

// Installs the profiler and prints the per-function report on exit. With the
// feature off this attribute is not applied at all and `hotpath` is not a
// dependency of the build, so the plain numbers above cost nothing.
#[cfg_attr(feature = "hotpath", hotpath::main)]
fn main() {
    println!("scap frame hot path — {W}x{H}, {FRAMES} frames per case");
    println!(
        "features: hotpath={} hotpath-alloc={}\n",
        cfg!(feature = "hotpath"),
        cfg!(feature = "hotpath-alloc"),
    );

    // The stride-crop case needs padded rows, so it gets its own (wider) input.
    bench("rgbx -> bgra", 4, call_rgbx_to_bgra);
    bench("rgb  -> bgra", 3, call_rgb_to_bgra);
    bench("xbgr -> bgra", 4, call_xbgr_to_bgra);
    bench("bgrx -> bgra", 4, call_bgrx_to_bgra);

    let mut padded = synth_frames(4);
    for frame in &mut padded {
        // Re-shape each frame to stride_px * H * 4 bytes of padded rows.
        let stride_px = W + 16;
        let mut widened = vec![0u8; stride_px * H * 4];
        for row in 0..H {
            let src = &frame[row * W * 4..(row + 1) * W * 4];
            widened[row * stride_px * 4..row * stride_px * 4 + W * 4].copy_from_slice(src);
        }
        *frame = widened;
    }
    let start = Instant::now();
    let checksum = call_crop_rows(&mut padded);
    report(
        "crop padded rows",
        (W + 16) * H * 4,
        start.elapsed(),
        checksum,
    );
}
