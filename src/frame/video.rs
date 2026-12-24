//! Frame payloads plus the pixel-layout conversions the engine runs on every
//! captured frame.
//!
//! A 1080p60 BGRA frame is ~8.3 MB, so the converters below are shaped for the
//! widest load/store LLVM will emit: fixed-stride `chunks_exact` loops that read
//! one `u32` per pixel and write one `u32` per pixel, with the channel shuffle
//! expressed as masks on that word. All conversions go through
//! `u32::from_le_bytes` / `u32::to_le_bytes` (and `.to_le()` before a raw store)
//! so the byte orders named in the comments hold on any endianness - on the
//! little-endian targets this crate supports those are all no-ops.
//!
//! Each converter exists twice: `*_into` appends into a caller-owned buffer (the
//! hot path - the caller reuses a single allocation for every frame) and the
//! original `Vec`-in/`Vec`-out helper, which now only sizes a buffer and calls
//! `*_into`. Keeping one implementation means the tests can compare them.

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

// ---------------------------------------------------------------------------
// Channel shuffles.
//
// A "word" is the little-endian `u32` formed by the four bytes of one source
// pixel, so `0x0000_00ff` is source byte 0, `0x0000_ff00` is byte 1, and so on.
// The output bytes are the little-endian bytes of the returned word, i.e. byte 0
// of the result is `word & 0xff`.
// ---------------------------------------------------------------------------

/// `[r,g,b,_]` -> `[b,g,r,255]`. RGBx and RGB share this shuffle: the fourth
/// source byte is padding, and `append_bgra::<3>` loads it as 0 anyway, so
/// masking it out is free.
#[inline(always)]
const fn rgb_to_bgra_word(v: u32) -> u32 {
    (v & 0x0000_ff00) | ((v >> 16) & 0x0000_00ff) | ((v & 0x0000_00ff) << 16) | 0xff00_0000
}

/// `[_,b,g,r]` (XBGR) -> `[b,g,r,255]`: shifting drops the padding byte and
/// slides the three colour bytes down.
#[inline(always)]
const fn xbgr_to_bgra_word(v: u32) -> u32 {
    (v >> 8) | 0xff00_0000
}

/// `[b,g,r,_]` (BGRx) -> `[b,g,r,255]`: the colour bytes are already in order.
#[inline(always)]
const fn bgrx_to_bgra_word(v: u32) -> u32 {
    (v & 0x00ff_ffff) | 0xff00_0000
}

/// `[b,g,r,_]` -> `[b,g,r]` (low three bytes): drop the alpha slot.
#[inline(always)]
const fn bgra_to_bgr_word(v: u32) -> u32 {
    v & 0x00ff_ffff
}

/// `[b,g,r,_]` -> `[r,g,b]` (low three bytes): BGRA to RGB.
#[inline(always)]
const fn bgra_to_rgb_word(v: u32) -> u32 {
    ((v >> 16) & 0x0000_00ff) | (v & 0x0000_ff00) | ((v & 0x0000_00ff) << 16)
}

/// Append one opaque BGRA pixel per `SRC_BPP`-byte source pixel.
///
/// `push` costs a capacity check and a bounds check per *byte* - four of each per
/// pixel. This does one `u32` load, three bit ops and one `u32` store per pixel,
/// a shape LLVM recognises as a byte shuffle and vectorises across the row.
///
/// The pixels are written into the destination's *spare capacity* rather than
/// after a `Vec::resize`: sizing first memsets the whole 8 MB frame and then
/// overwrites it, which measured ~2x slower than these untimed stores (see the
/// `reused buf` vs `public wrapper` rows of `timing_report`).
#[inline(always)]
fn append_bgra<const SRC_BPP: usize>(src: &[u8], dst: &mut Vec<u8>, shuffle: impl Fn(u32) -> u32) {
    let pixels = src.len() / SRC_BPP;
    let start = dst.len();
    dst.reserve(pixels * 4);

    // SAFETY: `reserve` above guarantees `pixels * 4` writable bytes past
    // `start`. Each iteration stores exactly one `u32` (an unaligned store, 4
    // bytes) and there are exactly `pixels` iterations, so the stores tile
    // `start..start + pixels * 4` with no gaps and no overrun; `set_len` is
    // called only after every one of those bytes is initialised. `as_mut_ptr` is
    // read once, after the last reallocation, and `dst` is not touched while the
    // raw pointer is live.
    unsafe {
        let mut out = dst.as_mut_ptr().add(start).cast::<u32>();
        for pixel in src.chunks_exact(SRC_BPP) {
            // For SRC_BPP == 4 this is one `u32` load; for 3 the padding byte is
            // left at 0, which the shuffle masks away anyway.
            let mut word = [0u8; 4];
            word[..SRC_BPP].copy_from_slice(pixel);
            // `.to_le()` makes the host-order store reproduce `to_le_bytes()`;
            // it is the identity on every little-endian target.
            out.write_unaligned(shuffle(u32::from_le_bytes(word)).to_le());
            out = out.add(1);
        }
        dst.set_len(start + pixels * 4);
    }
}

/// Append three bytes per source pixel, produced by `shuffle` from the pixel's
/// `[b,g,r,_]` word.
///
/// A 3-byte store cannot be a `u32` store without overlapping the next pixel's
/// first byte, and overlapping stores stop LLVM from vectorising. So this keeps
/// the destination *sized up front* and walks a fixed-stride `chunks_exact_mut(3)`
/// window: with both strides known and no growth branch in the loop, LLVM emits
/// wide loads and a byte-compress store. Measured ~1.2x faster than the previous
/// `vec![0; n]` + per-byte stores, and clearly faster than per-pixel
/// `extend_from_slice`, whose store sits behind an opaque capacity check that
/// blocks vectorisation.
///
/// The one-off zero-fill of a fresh buffer is the price of that vectorisation.
/// Packing four pixels into three `u32` stores (12-byte output groups) or a
/// `wide`/`std::simd` compress shuffle is the next step if this ever lands on the
/// Linux path; today it is only the macOS `BGR`/`RGB` frame builders.
#[inline(always)]
fn append_rgb(src: &[u8], dst: &mut Vec<u8>, shuffle: impl Fn(u32) -> u32) {
    let pixels = src.len() / 4;
    let start = dst.len();
    // Grows `dst` once and fills the new tail with zeros so the fixed-size
    // windows below can be written in place; no second buffer is allocated.
    dst.resize(start + pixels * 3, 0);

    let out = &mut dst[start..];
    for (pixel, window) in src.chunks_exact(4).zip(out.chunks_exact_mut(3)) {
        let v = u32::from_le_bytes([pixel[0], pixel[1], pixel[2], pixel[3]]);
        window.copy_from_slice(&shuffle(v).to_le_bytes()[..3]);
    }
}

// ---------------------------------------------------------------------------
// Layout converters. `*_into` appends to `dst` (callers size or reserve it);
// none of them allocate a second buffer internally.
// ---------------------------------------------------------------------------

/// Append tightly-packed RGBx pixels to `dst` as opaque BGRA.
#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub(crate) fn rgbx_to_bgra_into(src: &[u8], dst: &mut Vec<u8>) {
    append_bgra::<4>(src, dst, rgb_to_bgra_word);
}

/// Append tightly-packed RGB pixels to `dst` as opaque BGRA.
#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub(crate) fn rgb_to_bgra_into(src: &[u8], dst: &mut Vec<u8>) {
    append_bgra::<3>(src, dst, rgb_to_bgra_word);
}

/// Append tightly-packed XBGR pixels to `dst` as opaque BGRA.
#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub(crate) fn xbgr_to_bgra_into(src: &[u8], dst: &mut Vec<u8>) {
    append_bgra::<4>(src, dst, xbgr_to_bgra_word);
}

/// Append tightly-packed BGRx pixels to `dst` as opaque BGRA.
#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub(crate) fn bgrx_to_bgra_into(src: &[u8], dst: &mut Vec<u8>) {
    append_bgra::<4>(src, dst, bgrx_to_bgra_word);
}

/// Append BGRA pixels to `dst` as RGB (alpha dropped, channels reordered).
#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub(crate) fn bgra_to_rgb_into(src: &[u8], dst: &mut Vec<u8>) {
    append_rgb(src, dst, bgra_to_rgb_word);
}

/// Append BGRA pixels to `dst` as BGR (alpha dropped, channels unchanged).
#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub(crate) fn drop_alpha_into(src: &[u8], dst: &mut Vec<u8>) {
    append_rgb(src, dst, bgra_to_bgr_word);
}

/// Append the first `width` columns of each of the first `height` rows of a
/// `cur_width`-wide, 4-bytes-per-pixel buffer to `dst`.
///
/// Row-wise `copy_from_slice` replaces the previous byte-at-a-time walk that
/// computed `i % (cur_width * 4)` plus a bounds check for every byte: that is
/// `height` memcpys per frame instead of ~8.3M modulo/branch pairs.
///
/// A buffer whose length disagrees with `cur_width * height * 4` is not the
/// layout the caller claims, so `dst` is left untouched and the caller keeps its
/// original buffer (the behaviour of the old `get_cropped_data`). `width` is
/// clamped to `cur_width`: cropping cannot invent columns that are not in the
/// source row.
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
    dst.reserve(copy * height);

    if copy == src_stride {
        // Full-width crop: one memcpy for the whole frame instead of `height` of
        // them (same bytes, a third of the call overhead).
        dst.extend_from_slice(&src[..src_len]);
        return;
    }

    for row in src.chunks_exact(src_stride).take(height) {
        dst.extend_from_slice(&row[..copy]);
    }
}

// ---------------------------------------------------------------------------
// Public `Vec`-in/`Vec`-out API. These keep their signatures; they only size the
// output and delegate, so there is exactly one implementation to keep correct.
// ---------------------------------------------------------------------------

/// Convert BGRA to BGR by dropping the alpha byte.
pub fn remove_alpha_channel(frame_data: Vec<u8>) -> Vec<u8> {
    let mut data: Vec<u8> = Vec::with_capacity(frame_data.len() / 4 * 3);
    drop_alpha_into(&frame_data, &mut data);
    data
}

/// Convert BGRA to RGB (channel order flipped, alpha dropped).
pub fn convert_bgra_to_rgb(frame_data: Vec<u8>) -> Vec<u8> {
    let mut data: Vec<u8> = Vec::with_capacity(frame_data.len() / 4 * 3);
    bgra_to_rgb_into(&frame_data, &mut data);
    data
}

/// Convert tightly-packed RGBx bytes to opaque BGRA.
///
/// PipeWire negotiates whatever the compositor prefers (KDE serves RGBx/BGRx,
/// others RGB/XBGR) while consumers ask for one layout. These four converters
/// normalise to BGRA at the engine boundary, so downstream code never branches
/// on the compositor. Alpha is always opaque: screen pixels have no translucency.
pub fn convert_rgbx_to_bgra(frame_data: Vec<u8>) -> Vec<u8> {
    let mut data: Vec<u8> = Vec::with_capacity(frame_data.len());
    rgbx_to_bgra_into(&frame_data, &mut data);
    data
}

/// Convert tightly-packed RGB bytes to opaque BGRA.
pub fn convert_rgb_to_bgra(frame_data: Vec<u8>) -> Vec<u8> {
    let mut data: Vec<u8> = Vec::with_capacity(frame_data.len() / 3 * 4);
    rgb_to_bgra_into(&frame_data, &mut data);
    data
}

/// Convert tightly-packed XBGR bytes to opaque BGRA.
pub fn convert_xbgr_to_bgra(frame_data: Vec<u8>) -> Vec<u8> {
    let mut data: Vec<u8> = Vec::with_capacity(frame_data.len());
    xbgr_to_bgra_into(&frame_data, &mut data);
    data
}

/// Convert tightly-packed BGRx bytes to opaque BGRA.
pub fn convert_bgrx_to_bgra(frame_data: Vec<u8>) -> Vec<u8> {
    let mut data: Vec<u8> = Vec::with_capacity(frame_data.len());
    bgrx_to_bgra_into(&frame_data, &mut data);
    data
}

/// Crop a `width`-wide window out of `cur_width`-wide rows.
///
/// `data` is returned unchanged when its length does not match the declared
/// layout (`height * cur_width * 4`), as before. `width` wider than `cur_width`
/// is clamped rather than producing a ragged buffer. A zero `cur_width` yields an
/// empty buffer: there are no columns to copy.
pub fn get_cropped_data(data: Vec<u8>, cur_width: i32, height: i32, width: i32) -> Vec<u8> {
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

    let mut cropped_data: Vec<u8> = Vec::with_capacity(width.min(cur_width) * 4 * height);
    crop_rows_into(&data, cur_width, width, height, &mut cropped_data);
    cropped_data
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
