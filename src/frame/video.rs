//! Frame payloads plus the pixel-layout conversions the engine runs on every
//! captured frame.
//!
//! A 1080p60 BGRA frame is ~8.3 MB, so the converters below delegate to
//! zero-dependency SIMD kernels in `video_simd` (runtime AVX2/SSSE3/SSE2 on
//! `x86_64`, NEON on `aarch64`, packed scalar fallback elsewhere). All
//! conversions preserve little-endian byte order on every architecture.
//!
//! Each converter is offered in up to three shapes:
//! - `*_into`: appends into a caller-owned buffer with no zero-fill memset;
//! - `*_in_place`: converts a tightly-packed buffer inside its own allocation;
//! - `*_strided_into` / `*_rect_into`: single-pass padded or cropped conversion.
//!
//! Public `Vec`-in/`Vec`-out functions retain their exact signatures and run
//! in-place whenever possible to eliminate redundant full-frame allocations.

use std::time::SystemTime;

#[derive(Debug, Clone)]
pub struct YUVFrame {
    pub display_time: SystemTime,
    pub width: i32,
    pub height: i32,
    pub luminance_bytes: Vec<u8>,
    pub luminance_stride: i32,
    pub chrominance_bytes: Vec<u8>,
    pub chrominance_stride: i32,
}

#[derive(Debug, Clone)]
pub struct RGBFrame {
    pub display_time: SystemTime,
    pub width: i32,
    pub height: i32,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct RGB8Frame {
    pub display_time: SystemTime,
    pub width: i32,
    pub height: i32,
}

#[derive(Debug, Clone)]
pub struct RGBxFrame {
    pub display_time: SystemTime,
    pub width: i32,
    pub height: i32,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct XBGRFrame {
    pub display_time: SystemTime,
    pub width: i32,
    pub height: i32,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct BGRxFrame {
    pub display_time: SystemTime,
    pub width: i32,
    pub height: i32,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct BGRFrame {
    pub display_time: SystemTime,
    pub width: i32,
    pub height: i32,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct BGRAFrame {
    pub display_time: SystemTime,
    pub width: i32,
    pub height: i32,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Copy, Default)]
pub enum FrameType {
    #[default]
    YUVFrame,
    BGR0,
    RGB, // Prefer BGR0 because RGB is slower
    BGRAFrame,
}

#[derive(Debug, Clone)]
pub enum VideoFrame {
    YUVFrame(YUVFrame),
    RGB(RGBFrame),
    RGBx(RGBxFrame),
    XBGR(XBGRFrame),
    BGRx(BGRxFrame),
    BGR0(BGRFrame),
    BGRA(BGRAFrame),
}

pub enum FrameData<'a> {
    NV12(&'a YUVFrame),
    BGR0(&'a [u8]),
}

use super::video_simd;

// ---------------------------------------------------------------------------
// Crate-internal conversion helpers.
//
// - `*_into` appends to `dst` without allocating a second buffer and without
//   zero-filling spare capacity first.
// - `*_in_place` converts a tightly packed buffer inside its own allocation
//   (zero allocations, zero page faults) and returns the new valid byte length.
// - `*_strided_into` / `*_rect_into` process padded or cropped rows in a single
//   `reserve` + pass instead of resizing per row or allocating a scratch frame.
// ---------------------------------------------------------------------------

/// Append tightly-packed RGBx pixels to `dst` as opaque BGRA.
#[cfg(test)]
#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub(crate) fn rgbx_to_bgra_into(src: &[u8], dst: &mut Vec<u8>) {
    let pixels = src.len() / 4;
    if pixels == 0 {
        return;
    }
    let start = dst.len();
    let out_len = pixels * 4;
    dst.reserve(out_len);
    // SAFETY: `reserve(out_len)` guarantees writable spare capacity past
    // `start`; `src` and `dst` are disjoint; `rgbx_to_bgra` initializes every
    // byte in `start..start + out_len`.
    unsafe {
        video_simd::rgbx_to_bgra(src.as_ptr(), dst.as_mut_ptr().add(start), pixels);
        dst.set_len(start + out_len);
    }
}

/// Convert tightly-packed RGBx pixels to opaque BGRA in-place.
/// Returns the resulting valid byte length (`(buf.len() / 4) * 4`).
#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub(crate) fn rgbx_to_bgra_in_place(buf: &mut [u8]) -> usize {
    let pixels = buf.len() / 4;
    if pixels > 0 {
        let ptr = buf.as_mut_ptr();
        // SAFETY: `ptr` is valid for `pixels * 4` bytes and `src == dst`.
        unsafe {
            video_simd::rgbx_to_bgra(ptr, ptr, pixels);
        }
    }
    pixels * 4
}

/// Append tightly-packed RGB pixels to `dst` as opaque BGRA.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub(crate) fn rgb_to_bgra_into(src: &[u8], dst: &mut Vec<u8>) {
    let pixels = src.len() / 3;
    if pixels == 0 {
        return;
    }
    let start = dst.len();
    let out_len = pixels * 4;
    dst.reserve(out_len);
    // SAFETY: `reserve(out_len)` guarantees writable spare capacity past
    // `start`; `src` and `dst` are disjoint; `rgb_to_bgra` initializes every
    // byte in `start..start + out_len`.
    unsafe {
        video_simd::rgb_to_bgra(src.as_ptr(), dst.as_mut_ptr().add(start), pixels);
        dst.set_len(start + out_len);
    }
}

/// Append tightly-packed XBGR pixels to `dst` as opaque BGRA.
#[cfg(test)]
#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub(crate) fn xbgr_to_bgra_into(src: &[u8], dst: &mut Vec<u8>) {
    let pixels = src.len() / 4;
    if pixels == 0 {
        return;
    }
    let start = dst.len();
    let out_len = pixels * 4;
    dst.reserve(out_len);
    // SAFETY: `reserve(out_len)` guarantees writable spare capacity past
    // `start`; `src` and `dst` are disjoint; `xbgr_to_bgra` initializes every
    // byte in `start..start + out_len`.
    unsafe {
        video_simd::xbgr_to_bgra(src.as_ptr(), dst.as_mut_ptr().add(start), pixels);
        dst.set_len(start + out_len);
    }
}

/// Convert tightly-packed XBGR pixels to opaque BGRA in-place.
/// Returns the resulting valid byte length (`(buf.len() / 4) * 4`).
#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub(crate) fn xbgr_to_bgra_in_place(buf: &mut [u8]) -> usize {
    let pixels = buf.len() / 4;
    if pixels > 0 {
        let ptr = buf.as_mut_ptr();
        // SAFETY: `ptr` is valid for `pixels * 4` bytes and `src == dst`.
        unsafe {
            video_simd::xbgr_to_bgra(ptr, ptr, pixels);
        }
    }
    pixels * 4
}

/// Append tightly-packed BGRx pixels to `dst` as opaque BGRA.
#[cfg(test)]
#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub(crate) fn bgrx_to_bgra_into(src: &[u8], dst: &mut Vec<u8>) {
    let pixels = src.len() / 4;
    if pixels == 0 {
        return;
    }
    let start = dst.len();
    let out_len = pixels * 4;
    dst.reserve(out_len);
    // SAFETY: `reserve(out_len)` guarantees writable spare capacity past
    // `start`; `src` and `dst` are disjoint; `bgrx_to_bgra` initializes every
    // byte in `start..start + out_len`.
    unsafe {
        video_simd::bgrx_to_bgra(src.as_ptr(), dst.as_mut_ptr().add(start), pixels);
        dst.set_len(start + out_len);
    }
}

/// Convert tightly-packed BGRx pixels to opaque BGRA in-place.
/// Returns the resulting valid byte length (`(buf.len() / 4) * 4`).
#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub(crate) fn bgrx_to_bgra_in_place(buf: &mut [u8]) -> usize {
    let pixels = buf.len() / 4;
    if pixels > 0 {
        let ptr = buf.as_mut_ptr();
        // SAFETY: `ptr` is valid for `pixels * 4` bytes and `src == dst`.
        unsafe {
            video_simd::bgrx_to_bgra(ptr, ptr, pixels);
        }
    }
    pixels * 4
}

/// Append BGRA pixels to `dst` as RGB (alpha dropped, channels reordered).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub(crate) fn bgra_to_rgb_into(src: &[u8], dst: &mut Vec<u8>) {
    let pixels = src.len() / 4;
    if pixels == 0 {
        return;
    }
    let start = dst.len();
    let out_len = pixels * 3;
    dst.reserve(out_len);
    // SAFETY: `reserve(out_len)` guarantees writable spare capacity past
    // `start`; `src` and `dst` are disjoint; `bgra_to_rgb` initializes every
    // byte in `start..start + out_len` with no zero-fill memset.
    unsafe {
        video_simd::bgra_to_rgb(src.as_ptr(), dst.as_mut_ptr().add(start), pixels);
        dst.set_len(start + out_len);
    }
}

/// Convert tightly-packed BGRA pixels to RGB in-place.
/// Returns the resulting valid byte length (`(buf.len() / 4) * 3`).
#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub(crate) fn bgra_to_rgb_in_place(buf: &mut [u8]) -> usize {
    let pixels = buf.len() / 4;
    if pixels > 0 {
        let ptr = buf.as_mut_ptr();
        // SAFETY: `ptr` is valid for `pixels * 4` bytes and `src == dst`.
        unsafe {
            video_simd::bgra_to_rgb(ptr, ptr, pixels);
        }
    }
    pixels * 3
}

/// Append BGRA pixels to `dst` as BGR (alpha dropped, channels unchanged).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub(crate) fn drop_alpha_into(src: &[u8], dst: &mut Vec<u8>) {
    let pixels = src.len() / 4;
    if pixels == 0 {
        return;
    }
    let start = dst.len();
    let out_len = pixels * 3;
    dst.reserve(out_len);
    // SAFETY: `reserve(out_len)` guarantees writable spare capacity past
    // `start`; `src` and `dst` are disjoint; `drop_alpha` initializes every
    // byte in `start..start + out_len` with no zero-fill memset.
    unsafe {
        video_simd::drop_alpha(src.as_ptr(), dst.as_mut_ptr().add(start), pixels);
        dst.set_len(start + out_len);
    }
}

/// Convert tightly-packed BGRA pixels to BGR in-place (alpha dropped).
/// Returns the resulting valid byte length (`(buf.len() / 4) * 3`).
#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub(crate) fn drop_alpha_in_place(buf: &mut [u8]) -> usize {
    let pixels = buf.len() / 4;
    if pixels > 0 {
        let ptr = buf.as_mut_ptr();
        // SAFETY: `ptr` is valid for `pixels * 4` bytes and `src == dst`.
        unsafe {
            video_simd::drop_alpha(ptr, ptr, pixels);
        }
    }
    pixels * 3
}

/// Single-pass strided BGRA -> BGR conversion: reserves once and converts
/// `height` rows of `width` pixels from rows spaced by `stride_bytes`.
/// Leaves `dst` untouched if the input slice is shorter than required.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub(crate) fn drop_alpha_strided_into(
    src: &[u8],
    stride_bytes: usize,
    width: usize,
    height: usize,
    dst: &mut Vec<u8>,
) {
    let Some(row_src) = width.checked_mul(4) else {
        return;
    };
    let Some(row_dst) = width.checked_mul(3) else {
        return;
    };
    if row_src > stride_bytes {
        return;
    }
    let Some(out_len) = row_dst.checked_mul(height) else {
        return;
    };
    if width == 0 || height == 0 {
        return;
    }
    let Some(needed_src) = (height - 1)
        .checked_mul(stride_bytes)
        .and_then(|off| off.checked_add(row_src))
    else {
        return;
    };
    if src.len() < needed_src {
        return;
    }
    let start = dst.len();
    dst.reserve(out_len);
    // SAFETY: Bounds checked above; `reserve(out_len)` guarantees writable
    // capacity; every byte in `start..start + out_len` is initialized row by row.
    unsafe {
        let src_ptr = src.as_ptr();
        let mut dst_ptr = dst.as_mut_ptr().add(start);
        for row in 0..height {
            video_simd::drop_alpha(src_ptr.add(row * stride_bytes), dst_ptr, width);
            dst_ptr = dst_ptr.add(row_dst);
        }
        dst.set_len(start + out_len);
    }
}

/// Single-pass strided BGRA -> RGB conversion: reserves once and converts
/// `height` rows of `width` pixels from rows spaced by `stride_bytes`.
/// Leaves `dst` untouched if the input slice is shorter than required.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub(crate) fn bgra_to_rgb_strided_into(
    src: &[u8],
    stride_bytes: usize,
    width: usize,
    height: usize,
    dst: &mut Vec<u8>,
) {
    let Some(row_src) = width.checked_mul(4) else {
        return;
    };
    let Some(row_dst) = width.checked_mul(3) else {
        return;
    };
    if row_src > stride_bytes {
        return;
    }
    let Some(out_len) = row_dst.checked_mul(height) else {
        return;
    };
    if width == 0 || height == 0 {
        return;
    }
    let Some(needed_src) = (height - 1)
        .checked_mul(stride_bytes)
        .and_then(|off| off.checked_add(row_src))
    else {
        return;
    };
    if src.len() < needed_src {
        return;
    }
    let start = dst.len();
    dst.reserve(out_len);
    // SAFETY: Bounds checked above; `reserve(out_len)` guarantees writable
    // capacity; every byte in `start..start + out_len` is initialized row by row.
    unsafe {
        let src_ptr = src.as_ptr();
        let mut dst_ptr = dst.as_mut_ptr().add(start);
        for row in 0..height {
            video_simd::bgra_to_rgb(src_ptr.add(row * stride_bytes), dst_ptr, width);
            dst_ptr = dst_ptr.add(row_dst);
        }
        dst.set_len(start + out_len);
    }
}

/// Single-pass rectangle crop + BGRx -> BGRA conversion.
/// Avoids converting the entire full-screen frame when only a sub-rectangle is
/// kept. Leaves `dst` untouched if the rectangle exceeds `src`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub(crate) fn bgrx_to_bgra_rect_into(
    src: &[u8],
    src_stride_bytes: usize,
    x: usize,
    y: usize,
    width: usize,
    height: usize,
    dst: &mut Vec<u8>,
) {
    let Some(x_bytes) = x.checked_mul(4) else {
        return;
    };
    let Some(row_bytes) = width.checked_mul(4) else {
        return;
    };
    let Some(row_end) = x_bytes.checked_add(row_bytes) else {
        return;
    };
    if row_end > src_stride_bytes {
        return;
    }
    if width == 0 || height == 0 {
        return;
    }
    let Some(out_len) = row_bytes.checked_mul(height) else {
        return;
    };
    let Some(last_row_off) = y
        .checked_add(height - 1)
        .and_then(|r| r.checked_mul(src_stride_bytes))
    else {
        return;
    };
    let Some(needed_src) = last_row_off.checked_add(row_end) else {
        return;
    };
    if src.len() < needed_src {
        return;
    }

    let start = dst.len();
    dst.reserve(out_len);
    // SAFETY: Bounds checked above; `reserve(out_len)` guarantees writable
    // capacity; every byte in `start..start + out_len` is initialized row by row.
    unsafe {
        let mut src_ptr = src.as_ptr().add(y * src_stride_bytes + x_bytes);
        let mut dst_ptr = dst.as_mut_ptr().add(start);
        for _ in 0..height {
            video_simd::bgrx_to_bgra(src_ptr, dst_ptr, width);
            src_ptr = src_ptr.add(src_stride_bytes);
            dst_ptr = dst_ptr.add(row_bytes);
        }
        dst.set_len(start + out_len);
    }
}

/// In-place rectangle crop + BGRx -> BGRA conversion inside `buf`.
///
/// Compacts rows forward from `(x, y)` to index `0` and converts each row to
/// BGRA. Uses the fused SIMD path whenever source and destination rows are
/// identical or disjoint, falling back to `copy_within` + in-place SIMD when
/// they overlap. Returns `Some(out_len)` on success or `None` if the rectangle
/// exceeds `buf`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub(crate) fn bgrx_to_bgra_rect_in_place(
    buf: &mut [u8],
    src_stride_bytes: usize,
    x: usize,
    y: usize,
    width: usize,
    height: usize,
) -> Option<usize> {
    let x_bytes = x.checked_mul(4)?;
    let row_bytes = width.checked_mul(4)?;
    let row_end = x_bytes.checked_add(row_bytes)?;
    if row_end > src_stride_bytes || width == 0 || height == 0 {
        return None;
    }
    let out_len = row_bytes.checked_mul(height)?;
    let last_row_off = y
        .checked_add(height - 1)
        .and_then(|r| r.checked_mul(src_stride_bytes))?;
    let needed_src = last_row_off.checked_add(row_end)?;
    if buf.len() < needed_src {
        return None;
    }

    for r in 0..height {
        let src_off = (y + r) * src_stride_bytes + x_bytes;
        let dst_off = r * row_bytes;
        // Since `row_bytes <= src_stride_bytes`, `dst_off <= src_off` always holds.
        if dst_off == src_off || dst_off + row_bytes <= src_off {
            // SAFETY: Bounds checked above; `src` and `dst` row ranges are either
            // identical or disjoint, matching `bgrx_to_bgra`'s contract.
            unsafe {
                let base = buf.as_mut_ptr();
                video_simd::bgrx_to_bgra(base.add(src_off), base.add(dst_off), width);
            }
        } else {
            buf.copy_within(src_off..src_off + row_bytes, dst_off);
            // SAFETY: `dst_off..dst_off + row_bytes` is in-bounds and converted in-place.
            unsafe {
                let dst_ptr = buf.as_mut_ptr().add(dst_off);
                video_simd::bgrx_to_bgra(dst_ptr, dst_ptr, width);
            }
        }
    }
    Some(out_len)
}

/// Copy `height` rows of `row_len` bytes spaced by `stride_bytes` into `dst`.
/// Handles arbitrary byte strides (including strides not divisible by 4).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub(crate) fn crop_stride_rows_into(
    src: &[u8],
    stride_bytes: usize,
    row_len: usize,
    height: usize,
    dst: &mut Vec<u8>,
) {
    if row_len > stride_bytes || row_len == 0 || height == 0 {
        return;
    }
    let Some(out_len) = row_len.checked_mul(height) else {
        return;
    };
    let Some(needed_src) = (height - 1)
        .checked_mul(stride_bytes)
        .and_then(|off| off.checked_add(row_len))
    else {
        return;
    };
    if src.len() < needed_src {
        return;
    }
    dst.reserve(out_len);
    if row_len == stride_bytes {
        dst.extend_from_slice(&src[..out_len]);
        return;
    }
    // SAFETY: Bounds checked above; `reserve(out_len)` guarantees writable
    // capacity; `src` and `dst` are disjoint; every byte is initialized.
    unsafe {
        let mut src_ptr = src.as_ptr();
        let mut dst_ptr = dst.as_mut_ptr().add(dst.len());
        for _ in 0..height {
            std::ptr::copy_nonoverlapping(src_ptr, dst_ptr, row_len);
            src_ptr = src_ptr.add(stride_bytes);
            dst_ptr = dst_ptr.add(row_len);
        }
        dst.set_len(dst.len() + out_len);
    }
}

/// Append the first `width` columns of each of the first `height` rows of a
/// `cur_width`-wide, 4-bytes-per-pixel buffer to `dst`.
///
/// A buffer whose length disagrees with `cur_width * height * 4` is not the
/// layout the caller claims, so `dst` is left untouched and the caller keeps its
/// original buffer (the behaviour of the old `get_cropped_data`). `width` is
/// clamped to `cur_width`: cropping cannot invent columns that are not in the
/// source row.
#[cfg(test)]
#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub(crate) fn crop_rows_into(
    src: &[u8],
    cur_width: usize,
    width: usize,
    height: usize,
    dst: &mut Vec<u8>,
) {
    let Some(src_stride) = cur_width.checked_mul(4) else {
        return;
    };
    let Some(src_len) = src_stride.checked_mul(height) else {
        return;
    };
    if src.len() != src_len {
        return;
    }

    let copy = width.min(cur_width) * 4;
    if copy == 0 || height == 0 {
        return;
    }
    dst.reserve(copy * height);

    if copy == src_stride {
        // Full-width crop: one memcpy for the whole frame instead of `height` of
        // them (same bytes, a third of the call overhead).
        dst.extend_from_slice(&src[..src_len]);
        return;
    }

    // SAFETY: `src.len() == src_stride * height`, `copy < src_stride`, and
    // `dst.reserve(copy * height)` guarantees writable capacity.
    unsafe {
        let mut src_ptr = src.as_ptr();
        let mut dst_ptr = dst.as_mut_ptr().add(dst.len());
        for _ in 0..height {
            std::ptr::copy_nonoverlapping(src_ptr, dst_ptr, copy);
            src_ptr = src_ptr.add(src_stride);
            dst_ptr = dst_ptr.add(copy);
        }
        dst.set_len(dst.len() + copy * height);
    }
}

// ---------------------------------------------------------------------------
// Public `Vec`-in/`Vec`-out API. All signatures stay unchanged.
//
// Because these functions take ownership of `frame_data`, they convert or crop
// in-place whenever possible to eliminate full-frame allocations, page faults,
// and extra memory bandwidth.
// ---------------------------------------------------------------------------

/// Convert BGRA to BGR by dropping the alpha byte.
pub fn remove_alpha_channel(mut frame_data: Vec<u8>) -> Vec<u8> {
    let out_len = drop_alpha_in_place(&mut frame_data);
    frame_data.truncate(out_len);
    frame_data
}

/// Convert BGRA to RGB (channel order flipped, alpha dropped).
pub fn convert_bgra_to_rgb(mut frame_data: Vec<u8>) -> Vec<u8> {
    let out_len = bgra_to_rgb_in_place(&mut frame_data);
    frame_data.truncate(out_len);
    frame_data
}

/// Convert tightly-packed RGBx bytes to opaque BGRA.
///
/// PipeWire negotiates whatever the compositor prefers (KDE serves RGBx/BGRx,
/// others RGB/XBGR) while consumers ask for one layout. These four converters
/// normalise to BGRA at the engine boundary, so downstream code never branches
/// on the compositor. Alpha is always opaque: screen pixels have no translucency.
pub fn convert_rgbx_to_bgra(mut frame_data: Vec<u8>) -> Vec<u8> {
    let out_len = rgbx_to_bgra_in_place(&mut frame_data);
    frame_data.truncate(out_len);
    frame_data
}

/// Convert tightly-packed RGB bytes to opaque BGRA.
pub fn convert_rgb_to_bgra(mut frame_data: Vec<u8>) -> Vec<u8> {
    let pixels = frame_data.len() / 3;
    if pixels == 0 {
        frame_data.clear();
        return frame_data;
    }
    let out_len = pixels * 4;
    if frame_data.capacity() >= out_len {
        // SAFETY: `frame_data` has readable bytes for `pixels * 3 <= frame_data.len()`
        // and writable capacity for `out_len = pixels * 4`. The backwards pass loads
        // each chunk before storing, so unread source bytes are never overwritten.
        unsafe {
            video_simd::rgb_to_bgra_backward(frame_data.as_mut_ptr(), pixels);
            frame_data.set_len(out_len);
        }
        return frame_data;
    }
    let mut out = Vec::with_capacity(out_len);
    // SAFETY: `out` has capacity `out_len = pixels * 4`; `frame_data` and `out`
    // are disjoint; forward SIMD maximizes hardware prefetcher throughput and
    // avoids a realloc copy on platforms without `mremap`.
    unsafe {
        video_simd::rgb_to_bgra(frame_data.as_ptr(), out.as_mut_ptr(), pixels);
        out.set_len(out_len);
    }
    out
}

/// Convert tightly-packed XBGR bytes to opaque BGRA.
pub fn convert_xbgr_to_bgra(mut frame_data: Vec<u8>) -> Vec<u8> {
    let out_len = xbgr_to_bgra_in_place(&mut frame_data);
    frame_data.truncate(out_len);
    frame_data
}

/// Convert tightly-packed BGRx bytes to opaque BGRA.
pub fn convert_bgrx_to_bgra(mut frame_data: Vec<u8>) -> Vec<u8> {
    let out_len = bgrx_to_bgra_in_place(&mut frame_data);
    frame_data.truncate(out_len);
    frame_data
}

/// Crop a `width`-wide window out of `cur_width`-wide rows.
///
/// `data` is returned unchanged when its length does not match the declared
/// layout (`height * cur_width * 4`), as before. `width` wider than `cur_width`
/// is clamped rather than producing a ragged buffer. A zero `cur_width` yields an
/// empty buffer: there are no columns to copy.
pub fn get_cropped_data(mut data: Vec<u8>, cur_width: i32, height: i32, width: i32) -> Vec<u8> {
    // Compare in i64 so a legitimate (huge) buffer length is not truncated the
    // way `as i32` would, and negative dimensions fall out as a mismatch instead
    // of wrapping into a bogus length.
    if data.len() as i64 != height as i64 * cur_width as i64 * 4 {
        return data;
    }

    let (Ok(cur_width), Ok(height), Ok(width)) = (
        usize::try_from(cur_width),
        usize::try_from(height),
        usize::try_from(width),
    ) else {
        return data;
    };

    let src_stride = cur_width * 4;
    let copy = width.min(cur_width) * 4;

    if copy == src_stride {
        // Full-width crop: zero allocations and zero bytes moved.
        return data;
    }
    if copy == 0 || height == 0 {
        data.clear();
        return data;
    }

    // Row 0 is already in place; compact rows 1..height left in-place.
    for row in 1..height {
        let src_start = row * src_stride;
        data.copy_within(src_start..src_start + copy, row * copy);
    }
    data.truncate(copy * height);
    data
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn test_remove_alpha_channel() {
        assert_eq!(remove_alpha_channel(vec![1, 2, 3, 0]), vec![1, 2, 3]);
        assert_eq!(
            remove_alpha_channel(vec![1, 2, 3, 4, 5, 6, 7, 8]),
            vec![1, 2, 3, 5, 6, 7]
        );
    }

    #[test]
    fn test_convert_bgra_to_rgb() {
        assert_eq!(convert_bgra_to_rgb(vec![1, 2, 3, 0]), vec![3, 2, 1]);
        assert_eq!(
            convert_bgra_to_rgb(vec![1, 2, 3, 4, 5, 6, 7, 8]),
            vec![3, 2, 1, 7, 6, 5]
        );
    }

    macro_rules! rgba {
        ($n:expr) => {
            &mut vec![$n, $n, $n, $n]
        };
    }

    #[test]
    fn a_pixel_survives_every_linux_layout_to_bgra() {
        // One red pixel (R=10, G=20, B=30) through each layout the compositor
        // may negotiate: BGRA must come out [30, 20, 10, 255] every time.
        let expected = vec![30, 20, 10, 255];
        assert_eq!(convert_rgbx_to_bgra(vec![10, 20, 30, 0]), expected);
        assert_eq!(convert_rgb_to_bgra(vec![10, 20, 30]), expected);
        assert_eq!(convert_xbgr_to_bgra(vec![0, 30, 20, 10]), expected);
        assert_eq!(convert_bgrx_to_bgra(vec![30, 20, 10, 0]), expected);
    }

    #[test]
    pub fn test_get_cropped_data() {
        let mut data: Vec<u8> = Vec::new();
        for i in 1..=9 {
            data.append(rgba!(i));
        }
        let mut expected: Vec<u8> = Vec::new();
        expected.append(rgba!(1));
        expected.append(rgba!(2));
        expected.append(rgba!(4));
        expected.append(rgba!(5));
        expected.append(rgba!(7));
        expected.append(rgba!(8));
        assert_eq!(get_cropped_data(data, 3, 3, 2), expected)
    }

    /// A 3x2 image whose bytes make position visible: pixel (x, y) has
    /// `R = x + 4y, G = 10 + x + 4y, B = 20 + x + 4y`.
    fn image_3x2() -> Vec<u8> {
        let mut data = Vec::new();
        for y in 0..2u8 {
            for x in 0..3u8 {
                let base = x + 4 * y;
                data.extend_from_slice(&[base, 10 + base, 20 + base, 0]);
            }
        }
        data
    }

    #[test]
    fn empty_input_round_trips_every_converter() {
        let empty: Vec<u8> = Vec::new();

        assert_eq!(convert_rgbx_to_bgra(empty.clone()), empty);
        assert_eq!(convert_rgb_to_bgra(empty.clone()), empty);
        assert_eq!(convert_xbgr_to_bgra(empty.clone()), empty);
        assert_eq!(convert_bgrx_to_bgra(empty.clone()), empty);
        assert_eq!(convert_bgra_to_rgb(empty.clone()), empty);
        assert_eq!(remove_alpha_channel(empty.clone()), empty);

        // `_into` on empty input must not touch a non-empty destination either.
        let mut dst = vec![7u8, 8, 9];
        rgbx_to_bgra_into(&[], &mut dst);
        drop_alpha_into(&[], &mut dst);
        crop_rows_into(&[], 0, 0, 0, &mut dst);
        assert_eq!(dst, vec![7, 8, 9]);
    }

    #[test]
    fn partial_trailing_pixels_are_dropped_like_before() {
        // 6 bytes is one 4-byte pixel plus two leftover bytes: the old
        // `chunks_exact` loops ignored the remainder, so the result is one pixel.
        assert_eq!(convert_rgbx_to_bgra(vec![1, 2, 3, 4, 5, 6]).len(), 4);
        assert_eq!(convert_xbgr_to_bgra(vec![1, 2, 3, 4, 5, 6]).len(), 4);
        assert_eq!(convert_bgrx_to_bgra(vec![1, 2, 3, 4, 5, 6]).len(), 4);
        // 3-byte pixels: 6 bytes is two pixels.
        assert_eq!(convert_rgb_to_bgra(vec![1, 2, 3, 4, 5, 6]).len(), 8);
        // Odd byte counts produce nothing extra.
        assert_eq!(convert_rgb_to_bgra(vec![1, 2, 3, 4]).len(), 4);
        assert_eq!(convert_bgra_to_rgb(vec![1, 2, 3, 4, 5]).len(), 3);
        assert_eq!(remove_alpha_channel(vec![1, 2, 3, 4, 5]).len(), 3);
    }

    #[test]
    fn into_variants_match_the_wrappers_for_a_3x2_image() {
        let image = image_3x2();

        let mut bgra = Vec::new();
        rgbx_to_bgra_into(&image, &mut bgra);
        assert_eq!(bgra, convert_rgbx_to_bgra(image.clone()));

        let mut bgr = Vec::new();
        drop_alpha_into(&image, &mut bgr);
        assert_eq!(bgr, remove_alpha_channel(image.clone()));

        let mut rgb = Vec::new();
        bgra_to_rgb_into(&image, &mut rgb);
        assert_eq!(rgb, convert_bgra_to_rgb(image.clone()));

        // Same check for the layouts whose source layout differs from RGBx, so
        // each shuffle is pinned against its wrapper.
        let mut xbgr = Vec::new();
        xbgr_to_bgra_into(&image, &mut xbgr);
        assert_eq!(xbgr, convert_xbgr_to_bgra(image.clone()));

        let mut bgrx = Vec::new();
        bgrx_to_bgra_into(&image, &mut bgrx);
        assert_eq!(bgrx, convert_bgrx_to_bgra(image.clone()));

        // 3-byte source: build it from the same pixel values.
        let mut packed_rgb = Vec::new();
        for px in image.chunks_exact(4) {
            packed_rgb.extend_from_slice(&px[..3]);
        }
        let mut rgb_from_source = Vec::new();
        rgb_to_bgra_into(&packed_rgb, &mut rgb_from_source);
        assert_eq!(rgb_from_source, convert_rgb_to_bgra(packed_rgb));

        // `_into` appends rather than overwriting: the sentinel prefix and an
        // earlier conversion in the same buffer both survive.
        let mut appended = vec![0xde, 0xad];
        rgbx_to_bgra_into(&image, &mut appended);
        drop_alpha_into(&image, &mut appended);
        let mut expected = vec![0xde, 0xad];
        expected.extend_from_slice(&convert_rgbx_to_bgra(image.clone()));
        expected.extend_from_slice(&remove_alpha_channel(image.clone()));
        assert_eq!(appended, expected);

        // A pre-sized destination (the engine's frame-reuse path) is filled, not
        // reallocated, and the full pixel data lands.
        let mut presized = Vec::with_capacity(image.len());
        rgbx_to_bgra_into(&image, &mut presized);
        assert_eq!(presized.len(), image.len());
        assert_eq!(presized, convert_rgbx_to_bgra(image));
    }

    #[test]
    fn crop_rows_into_copies_rows_and_clamps_width() {
        let image = image_3x2();

        // Two columns out of three, both rows, in order.
        let mut dst = Vec::new();
        crop_rows_into(&image, 3, 2, 2, &mut dst);
        let mut expected = Vec::new();
        for y in 0..2u8 {
            for x in 0..2u8 {
                let base = x + 4 * y;
                expected.extend_from_slice(&[base, 10 + base, 20 + base, 0]);
            }
        }
        assert_eq!(dst, expected);

        // Full width is the whole buffer.
        let mut full = Vec::new();
        crop_rows_into(&image, 3, 3, 2, &mut full);
        assert_eq!(full, image);

        // width > cur_width clamps to the source row instead of reading past it.
        let mut wide = Vec::new();
        crop_rows_into(&image, 3, 9, 2, &mut wide);
        assert_eq!(wide, image);

        // Layout mismatch (wrong buffer length) leaves the destination alone.
        let mut untouched = vec![1u8, 2, 3];
        crop_rows_into(&image[..image.len() - 1], 3, 2, 2, &mut untouched);
        assert_eq!(untouched, vec![1, 2, 3]);

        // Cropping appends, so a buffer already holding an earlier frame keeps it.
        let mut appended = vec![9u8];
        crop_rows_into(&image, 3, 1, 2, &mut appended);
        assert_eq!(appended.len(), 1 + 2 * 4);
        assert_eq!(appended[0], 9);
    }

    #[test]
    fn get_cropped_data_full_width_is_a_copy() {
        let image = image_3x2();
        assert_eq!(get_cropped_data(image.clone(), 3, 2, 3), image);
    }

    #[test]
    fn get_cropped_data_clamps_width_wider_than_the_row() {
        let image = image_3x2();
        // The source row has 3 columns, so asking for 8 must not read past the
        // end of the row: the old byte walk would have filled the tail with
        // zeros and reported a 4 * height * 8-byte buffer.
        let cropped = get_cropped_data(image.clone(), 3, 2, 8);
        assert_eq!(cropped, image);
        assert_eq!(cropped.len(), 3 * 2 * 4);
    }

    #[test]
    fn get_cropped_data_returns_input_on_layout_mismatch() {
        let image = image_3x2();
        let short = image[..image.len() - 4].to_vec();
        assert_eq!(get_cropped_data(short.clone(), 3, 2, 2), short);
        // Declared size that disagrees with the buffer (extra rows).
        assert_eq!(get_cropped_data(image.clone(), 3, 3, 2), image);
    }

    #[test]
    fn in_place_and_wrapper_converters_handle_odd_widths_and_tails() {
        for pixels in [
            0usize, 1, 2, 3, 4, 5, 7, 15, 16, 17, 31, 32, 33, 63, 64, 65, 127,
        ] {
            let src4: Vec<u8> = (0..pixels * 4 + 3)
                .map(|i| (i.wrapping_mul(17) % 251) as u8)
                .collect();
            let src3: Vec<u8> = (0..pixels * 3 + 2)
                .map(|i| (i.wrapping_mul(23) % 251) as u8)
                .collect();

            let mut buf = src4.clone();
            let n = rgbx_to_bgra_in_place(&mut buf);
            assert_eq!(n, pixels * 4);
            assert_eq!(convert_rgbx_to_bgra(src4.clone()), buf[..n]);

            let mut buf = src4.clone();
            let n = xbgr_to_bgra_in_place(&mut buf);
            assert_eq!(n, pixels * 4);
            assert_eq!(convert_xbgr_to_bgra(src4.clone()), buf[..n]);

            let mut buf = src4.clone();
            let n = bgrx_to_bgra_in_place(&mut buf);
            assert_eq!(n, pixels * 4);
            assert_eq!(convert_bgrx_to_bgra(src4.clone()), buf[..n]);

            let mut buf = src4.clone();
            let n = drop_alpha_in_place(&mut buf);
            assert_eq!(n, pixels * 3);
            assert_eq!(remove_alpha_channel(src4.clone()), buf[..n]);

            let mut buf = src4.clone();
            let n = bgra_to_rgb_in_place(&mut buf);
            assert_eq!(n, pixels * 3);
            assert_eq!(convert_bgra_to_rgb(src4.clone()), buf[..n]);

            let mut out = Vec::new();
            rgb_to_bgra_into(&src3, &mut out);
            assert_eq!(convert_rgb_to_bgra(src3.clone()), out);

            let mut prealloc = Vec::with_capacity((src3.len() / 3) * 4);
            prealloc.extend_from_slice(&src3);
            assert_eq!(convert_rgb_to_bgra(prealloc), out);
        }
    }

    #[test]
    fn strided_converters_handle_padding_non_multiple_of_4_and_bounds() {
        for &(w, h, stride) in &[
            (1usize, 1usize, 4usize),
            (1, 1, 7),
            (1, 3, 5),
            (7, 5, 31),
            (17, 4, 73),
            (33, 3, 132),
            (33, 3, 135),
        ] {
            let needed = (h - 1) * stride + w * 4;
            let src: Vec<u8> = (0..needed + 11)
                .map(|i| (i.wrapping_mul(19) % 253) as u8)
                .collect();

            let mut expected_bgr = vec![0xee];
            let mut expected_rgb = vec![0xee];
            let mut expected_raw = vec![0xee];
            for row in 0..h {
                let row_slice = &src[row * stride..row * stride + w * 4];
                for px in row_slice.chunks_exact(4) {
                    expected_bgr.extend_from_slice(&[px[0], px[1], px[2]]);
                    expected_rgb.extend_from_slice(&[px[2], px[1], px[0]]);
                }
                expected_raw.extend_from_slice(row_slice);
            }

            let mut bgr = vec![0xee];
            drop_alpha_strided_into(&src, stride, w, h, &mut bgr);
            assert_eq!(
                bgr, expected_bgr,
                "drop_alpha_strided ({w}x{h}, stride={stride})"
            );

            let mut rgb = vec![0xee];
            bgra_to_rgb_strided_into(&src, stride, w, h, &mut rgb);
            assert_eq!(
                rgb, expected_rgb,
                "bgra_to_rgb_strided ({w}x{h}, stride={stride})"
            );

            let mut raw = vec![0xee];
            crop_stride_rows_into(&src, stride, w * 4, h, &mut raw);
            assert_eq!(
                raw, expected_raw,
                "crop_stride_rows ({w}x{h}, stride={stride})"
            );

            // Too-short source leaves dst untouched.
            let mut untouched = vec![0x42];
            drop_alpha_strided_into(&src[..needed - 1], stride, w, h, &mut untouched);
            bgra_to_rgb_strided_into(&src[..needed - 1], stride, w, h, &mut untouched);
            crop_stride_rows_into(&src[..needed - 1], stride, w * 4, h, &mut untouched);
            assert_eq!(untouched, vec![0x42]);
        }
    }

    #[test]
    fn bgrx_to_bgra_rect_into_matches_crop_and_convert() {
        let full_w = 37usize;
        let full_h = 19usize;
        let stride = (full_w + 5) * 4;
        let src: Vec<u8> = (0..stride * full_h)
            .map(|i| (i.wrapping_mul(31) % 251) as u8)
            .collect();

        for &(x, y, w, h) in &[
            (0, 0, 1, 1),
            (0, 0, full_w, full_h),
            (3, 2, 17, 11),
            (full_w - 1, full_h - 1, 1, 1),
            (1, 0, 33, 5),
        ] {
            let mut expected = vec![0xaa];
            for row in y..y + h {
                for col in x..x + w {
                    let off = row * stride + col * 4;
                    expected.extend_from_slice(&[src[off], src[off + 1], src[off + 2], 255]);
                }
            }
            let mut got = vec![0xaa];
            bgrx_to_bgra_rect_into(&src, stride, x, y, w, h, &mut got);
            assert_eq!(got, expected, "rect ({x},{y},{w},{h})");
        }

        // Empty and out-of-bounds rects leave dst untouched.
        let mut untouched = vec![0x77];
        bgrx_to_bgra_rect_into(&src, stride, 0, 0, 0, 5, &mut untouched);
        bgrx_to_bgra_rect_into(&src, stride, 0, 0, 5, 0, &mut untouched);
        bgrx_to_bgra_rect_into(&src, stride, 30, 0, 15, 5, &mut untouched);
        bgrx_to_bgra_rect_into(&src, stride, 0, 15, 5, 10, &mut untouched);
        assert_eq!(untouched, vec![0x77]);
    }

    #[test]
    fn get_cropped_data_handles_empty_1px_and_odd_widths() {
        assert_eq!(get_cropped_data(vec![], 0, 0, 0), Vec::<u8>::new());
        assert_eq!(get_cropped_data(vec![], 0, 5, 0), Vec::<u8>::new());
        assert_eq!(
            get_cropped_data(vec![1, 2, 3, 4], 1, 1, 1),
            vec![1, 2, 3, 4]
        );
        assert_eq!(
            get_cropped_data(vec![1, 2, 3, 4], 1, 1, 0),
            Vec::<u8>::new()
        );

        let w = 19usize;
        let h = 7usize;
        let crop_w = 11usize;
        let src: Vec<u8> = (0..w * h * 4).map(|i| (i % 251) as u8).collect();
        let expected = old_get_cropped_data(&src, w, h, crop_w);
        assert_eq!(
            get_cropped_data(src, w as i32, h as i32, crop_w as i32),
            expected
        );
    }

    // -----------------------------------------------------------------------
    // Timing report. `cargo test -- --ignored --nocapture`
    //
    // The "old" arms are the shapes this file used before: four `Vec::push`
    // calls per pixel, and a byte-at-a-time crop that recomputed
    // `i % (cur_width * 4)` per byte. They stay here (test-only) because the
    // before/after ratio is the only durable evidence that the rewrite is a
    // win on hardware we cannot benchmark in CI.
    // -----------------------------------------------------------------------

    fn old_rgbx_to_bgra(src: &[u8]) -> Vec<u8> {
        let mut data: Vec<u8> = Vec::with_capacity(src.len());
        for pixel in src.chunks_exact(4) {
            data.push(pixel[2]);
            data.push(pixel[1]);
            data.push(pixel[0]);
            data.push(255);
        }
        data
    }

    /// The pre-rewrite shape: zero-filled output plus a per-byte store.
    fn old_remove_alpha_channel(src: &[u8]) -> Vec<u8> {
        let mut data: Vec<u8> = vec![0; src.len() / 4 * 3];
        for (source, target) in src.chunks_exact(4).zip(data.chunks_exact_mut(3)) {
            target[0] = source[0];
            target[1] = source[1];
            target[2] = source[2];
        }
        data
    }

    fn old_get_cropped_data(data: &[u8], cur_width: usize, height: usize, width: usize) -> Vec<u8> {
        let mut cropped = vec![0u8; 4 * height * width];
        let mut index = 0;
        for (i, item) in data.iter().enumerate() {
            if (i % (cur_width * 4)) < width * 4 {
                cropped[index] = *item;
                index += 1;
            }
        }
        cropped
    }

    /// Force `buf`'s bytes to be observable so the optimizer cannot delete the
    /// conversion that filled it (an untimed loop would report nonsense GB/s).
    fn digest(buf: &[u8]) -> u64 {
        let bytes = std::hint::black_box(buf);
        bytes.len() as u64 + u64::from(std::hint::black_box(bytes[bytes.len() / 2]))
    }

    fn bench(label: &str, bytes: usize, iterations: u32, mut run: impl FnMut() -> u64) {
        // Warm the allocator and the branch predictors before timing.
        for _ in 0..3 {
            std::hint::black_box(run());
        }
        let start = Instant::now();
        for _ in 0..iterations {
            std::hint::black_box(run());
        }
        let per_frame = start.elapsed().as_secs_f64() / f64::from(iterations);
        println!(
            "{label:<36} {:>10.1} ns/frame {:>7.2} GB/s",
            per_frame * 1e9,
            bytes as f64 / per_frame / 1e9
        );
    }

    #[test]
    #[ignore = "timing"]
    fn timing_report() {
        const WIDTH: usize = 1920;
        const HEIGHT: usize = 1080;
        let source: Vec<u8> = (0..WIDTH * HEIGHT * 4)
            .map(|i| (i.wrapping_mul(7) % 251) as u8)
            .collect();

        // Every new arm is checked against the old one first: a faster wrong
        // answer is worse than the slow one.
        assert_eq!(
            convert_rgbx_to_bgra(source.clone()),
            old_rgbx_to_bgra(&source)
        );

        println!(
            "\nRGBx -> BGRA, {WIDTH}x{HEIGHT} ({} MB in, {} MB out)",
            source.len() / 1_000_000,
            source.len() / 1_000_000
        );
        let bpp4 = source.len() * 2;
        bench("rgbx->bgra old (4x push)", bpp4, 60, || {
            digest(&old_rgbx_to_bgra(&source))
        });
        // Public wrapper: pays the caller's `Vec` copy because it consumes the
        // frame, so the clone is timed separately below to let readers subtract it.
        bench("rgbx->bgra public wrapper (owns src)", bpp4, 60, || {
            digest(&convert_rgbx_to_bgra(source.clone()))
        });
        bench("  reference: src.clone() only", bpp4, 60, || {
            digest(&source.clone())
        });
        // The shape the engine wants: one buffer, reused every frame, no alloc.
        let mut reused = Vec::with_capacity(source.len());
        bench("rgbx->bgra _into (reused buf)", bpp4, 60, || {
            reused.clear();
            rgbx_to_bgra_into(&source, &mut reused);
            digest(&reused)
        });

        // Height-only crop (1920x1000 out of a 1920x1000-row frame): the buffer
        // length must match the declared layout or `get_cropped_data` correctly
        // hands the frame back uncropped and the timing means nothing.
        const CROP_HEIGHT: usize = 1000;
        let frame = &source[..WIDTH * 4 * CROP_HEIGHT];
        let cropped_bytes = frame.len();
        println!(
            "\ncrop {WIDTH}x{CROP_HEIGHT} ({} MB/frame)",
            cropped_bytes / 1_000_000
        );
        assert_eq!(
            get_cropped_data(
                frame.to_vec(),
                WIDTH as i32,
                CROP_HEIGHT as i32,
                WIDTH as i32
            ),
            old_get_cropped_data(frame, WIDTH, CROP_HEIGHT, WIDTH)
        );
        bench(
            "crop old (byte walk, modulo per byte)",
            cropped_bytes,
            20,
            || digest(&old_get_cropped_data(frame, WIDTH, CROP_HEIGHT, WIDTH)),
        );
        bench("crop public wrapper (owns src)", cropped_bytes, 20, || {
            digest(&get_cropped_data(
                frame.to_vec(),
                WIDTH as i32,
                CROP_HEIGHT as i32,
                WIDTH as i32,
            ))
        });
        let mut crop_buf = Vec::with_capacity(cropped_bytes);
        bench(
            "crop crop_rows_into (reused buf)",
            cropped_bytes,
            20,
            || {
                crop_buf.clear();
                crop_rows_into(frame, WIDTH, WIDTH, CROP_HEIGHT, &mut crop_buf);
                digest(&crop_buf)
            },
        );

        // Column crop against a padded stride: 2048-wide rows, keep 1920 of them.
        // This is where the old byte walk pays modulo + branch per byte instead of
        // one memcpy per row.
        const STRIDE_COLS: usize = 2048;
        let padded: Vec<u8> = (0..STRIDE_COLS * 4 * CROP_HEIGHT)
            .map(|i| (i.wrapping_mul(7) % 251) as u8)
            .collect();
        let kept = WIDTH * 4 * CROP_HEIGHT;
        println!(
            "crop {WIDTH} of {STRIDE_COLS} columns, {CROP_HEIGHT} rows ({} MB/frame)",
            kept / 1_000_000
        );
        assert_eq!(
            get_cropped_data(
                padded.clone(),
                STRIDE_COLS as i32,
                CROP_HEIGHT as i32,
                WIDTH as i32
            ),
            old_get_cropped_data(&padded, STRIDE_COLS, CROP_HEIGHT, WIDTH)
        );
        bench("crop cols old (byte walk)", kept, 10, || {
            digest(&old_get_cropped_data(
                &padded,
                STRIDE_COLS,
                CROP_HEIGHT,
                WIDTH,
            ))
        });
        let mut cols_buf = Vec::with_capacity(kept);
        bench("crop cols crop_rows_into (reused)", kept, 10, || {
            cols_buf.clear();
            crop_rows_into(&padded, STRIDE_COLS, WIDTH, CROP_HEIGHT, &mut cols_buf);
            digest(&cols_buf)
        });

        println!("\nBGRA -> RGB, {WIDTH}x{HEIGHT} (drop alpha, 25% smaller output)");
        let trip = source.len() * 7 / 4;
        assert_eq!(
            remove_alpha_channel(source.clone()),
            old_remove_alpha_channel(&source)
        );
        bench("bgra->rgb old (vec![0;n] + stores)", trip, 60, || {
            digest(&old_remove_alpha_channel(&source))
        });
        bench("bgra->rgb remove_alpha_channel", trip, 60, || {
            digest(&remove_alpha_channel(source.clone()))
        });
        let mut rgb_buf = Vec::with_capacity(source.len() / 4 * 3);
        bench("bgra->rgb drop_alpha_into (reused buf)", trip, 60, || {
            rgb_buf.clear();
            drop_alpha_into(&source, &mut rgb_buf);
            digest(&rgb_buf)
        });
    }

    #[test]
    #[ignore = "timing"]
    fn internal_timing_report() {
        const WIDTH: usize = 1920;
        const HEIGHT: usize = 1080;
        const ITERS: u32 = 60;
        let bgra_src: Vec<u8> = (0..WIDTH * HEIGHT * 4)
            .map(|i| (i.wrapping_mul(7) % 251) as u8)
            .collect();
        let rgb_src: Vec<u8> = (0..WIDTH * HEIGHT * 3)
            .map(|i| (i.wrapping_mul(11) % 251) as u8)
            .collect();
        let stride_px = WIDTH + 64;
        let strided_src: Vec<u8> = (0..stride_px * HEIGHT * 4)
            .map(|i| (i.wrapping_mul(13) % 251) as u8)
            .collect();

        let bpp4 = bgra_src.len() * 2;
        let bpp3_to_4 = rgb_src.len() + bgra_src.len();
        let bpp4_to_3 = bgra_src.len() + rgb_src.len();

        println!("\n=== Internal *_into kernels (reused buf), {WIDTH}x{HEIGHT} ===");
        let mut out4 = Vec::with_capacity(bgra_src.len());
        let mut out3 = Vec::with_capacity(rgb_src.len());

        bench("rgbx_to_bgra_into (reused)", bpp4, ITERS, || {
            out4.clear();
            rgbx_to_bgra_into(&bgra_src, &mut out4);
            digest(&out4)
        });
        bench("rgb_to_bgra_into (reused)", bpp3_to_4, ITERS, || {
            out4.clear();
            rgb_to_bgra_into(&rgb_src, &mut out4);
            digest(&out4)
        });
        bench("xbgr_to_bgra_into (reused)", bpp4, ITERS, || {
            out4.clear();
            xbgr_to_bgra_into(&bgra_src, &mut out4);
            digest(&out4)
        });
        bench("bgrx_to_bgra_into (reused)", bpp4, ITERS, || {
            out4.clear();
            bgrx_to_bgra_into(&bgra_src, &mut out4);
            digest(&out4)
        });
        bench("bgra_to_rgb_into (reused)", bpp4_to_3, ITERS, || {
            out3.clear();
            bgra_to_rgb_into(&bgra_src, &mut out3);
            digest(&out3)
        });
        bench("drop_alpha_into (reused)", bpp4_to_3, ITERS, || {
            out3.clear();
            drop_alpha_into(&bgra_src, &mut out3);
            digest(&out3)
        });
        bench("crop_rows_into padded (reused)", bpp4, ITERS, || {
            out4.clear();
            crop_rows_into(&strided_src, stride_px, WIDTH, HEIGHT, &mut out4);
            digest(&out4)
        });
        bench(
            "bgra_to_rgb strided rows (mac path)",
            bpp4_to_3,
            ITERS,
            || {
                out3.clear();
                let row_len = WIDTH * 4;
                let stride = stride_px * 4;
                for r in 0..HEIGHT {
                    let row = &strided_src[r * stride..r * stride + row_len];
                    bgra_to_rgb_into(row, &mut out3);
                }
                digest(&out3)
            },
        );
        bench(
            "drop_alpha strided rows (mac path)",
            bpp4_to_3,
            ITERS,
            || {
                out3.clear();
                let row_len = WIDTH * 4;
                let stride = stride_px * 4;
                for r in 0..HEIGHT {
                    let row = &strided_src[r * stride..r * stride + row_len];
                    drop_alpha_into(row, &mut out3);
                }
                digest(&out3)
            },
        );
    }
}
