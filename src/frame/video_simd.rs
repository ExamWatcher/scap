//! SIMD and packed-scalar pixel-format conversion kernels.
//!
//! Uses only `std::arch` (no external dependencies) with runtime feature
//! detection on `x86_64`, always-on NEON on `aarch64`, and a packed scalar
//! fallback elsewhere (and for unaligned/short tails).
//!
//! Every kernel guarantees:
//! - exact byte-for-byte equivalence with the scalar `*_word` shuffles;
//! - zero out-of-bounds reads or writes (even on the final tail bytes);
//! - safe operation when `src == dst` for the `*_in_place` entry points.

// ---------------------------------------------------------------------------
// Scalar word shuffles (also the canonical reference for tests).
// ---------------------------------------------------------------------------

/// `[r,g,b,_]` -> `[b,g,r,255]`.
#[inline(always)]
pub(crate) const fn rgb_to_bgra_word(v: u32) -> u32 {
    (v & 0x0000_ff00) | ((v >> 16) & 0x0000_00ff) | ((v & 0x0000_00ff) << 16) | 0xff00_0000
}

/// `[_,b,g,r]` (XBGR) -> `[b,g,r,255]`.
#[inline(always)]
pub(crate) const fn xbgr_to_bgra_word(v: u32) -> u32 {
    (v >> 8) | 0xff00_0000
}

/// `[b,g,r,_]` (BGRx) -> `[b,g,r,255]`.
#[inline(always)]
pub(crate) const fn bgrx_to_bgra_word(v: u32) -> u32 {
    (v & 0x00ff_ffff) | 0xff00_0000
}

/// `[b,g,r,_]` -> `[b,g,r]` (low three bytes).
#[inline(always)]
pub(crate) const fn bgra_to_bgr_word(v: u32) -> u32 {
    v & 0x00ff_ffff
}

/// `[b,g,r,_]` -> `[r,g,b]` (low three bytes).
#[inline(always)]
pub(crate) const fn bgra_to_rgb_word(v: u32) -> u32 {
    ((v >> 16) & 0x0000_00ff) | (v & 0x0000_ff00) | ((v & 0x0000_00ff) << 16)
}

// ---------------------------------------------------------------------------
// Scalar fallback kernels (4-pixel packed where profitable).
// ---------------------------------------------------------------------------

#[cfg_attr(target_arch = "aarch64", allow(dead_code))]
#[inline]
unsafe fn map_4bpp_scalar(src: *const u8, dst: *mut u8, pixels: usize, shuffle: fn(u32) -> u32) {
    let mut i = 0;
    while i < pixels {
        let mut word = [0u8; 4];
        unsafe {
            std::ptr::copy_nonoverlapping(src.add(i * 4), word.as_mut_ptr(), 4);
            let out = shuffle(u32::from_le_bytes(word)).to_le();
            dst.add(i * 4).cast::<u32>().write_unaligned(out);
        }
        i += 1;
    }
}

#[cfg_attr(target_arch = "aarch64", allow(dead_code))]
#[inline]
unsafe fn rgb_to_bgra_scalar(src: *const u8, dst: *mut u8, pixels: usize) {
    let mut i = 0;
    while i < pixels {
        let sp = unsafe { src.add(i * 3) };
        let out = unsafe {
            let r = *sp;
            let g = *sp.add(1);
            let b = *sp.add(2);
            u32::from_le_bytes([b, g, r, 255]).to_le()
        };
        unsafe {
            dst.add(i * 4).cast::<u32>().write_unaligned(out);
        }
        i += 1;
    }
}

#[inline]
unsafe fn rgb_to_bgra_backward_scalar(buf: *mut u8, mut pixels: usize) {
    while pixels > 0 {
        pixels -= 1;
        unsafe {
            let sp = buf.add(pixels * 3);
            let r = *sp;
            let g = *sp.add(1);
            let b = *sp.add(2);
            let out = u32::from_le_bytes([b, g, r, 255]).to_le();
            buf.add(pixels * 4).cast::<u32>().write_unaligned(out);
        }
    }
}

/// Pack 4x `[b,g,r,a]` pixels into 3x `u32` (12 contiguous bytes).
///
/// Works for both disjoint `src`/`dst` and `src == dst` because all four input
/// words are loaded before any output word is stored.
#[inline]
unsafe fn pack_4to3_scalar(src: *const u8, dst: *mut u8, pixels: usize, shuffle: fn(u32) -> u32) {
    let mut i = 0;
    let simd_end = pixels & !3;
    while i < simd_end {
        unsafe {
            let sp = src.add(i * 4).cast::<u32>();
            let p0 = shuffle(u32::from_le(sp.read_unaligned()));
            let p1 = shuffle(u32::from_le(sp.add(1).read_unaligned()));
            let p2 = shuffle(u32::from_le(sp.add(2).read_unaligned()));
            let p3 = shuffle(u32::from_le(sp.add(3).read_unaligned()));
            let w0 = (p0 | (p1 << 24)).to_le();
            let w1 = ((p1 >> 8) | (p2 << 16)).to_le();
            let w2 = ((p2 >> 16) | (p3 << 8)).to_le();
            let dp = dst.add(i * 3).cast::<u32>();
            dp.write_unaligned(w0);
            dp.add(1).write_unaligned(w1);
            dp.add(2).write_unaligned(w2);
        }
        i += 4;
    }
    while i < pixels {
        unsafe {
            let sp = src.add(i * 4).cast::<u32>();
            let bytes = shuffle(u32::from_le(sp.read_unaligned())).to_le_bytes();
            let dp = dst.add(i * 3);
            *dp = bytes[0];
            *dp.add(1) = bytes[1];
            *dp.add(2) = bytes[2];
        }
        i += 1;
    }
}

// ---------------------------------------------------------------------------
// x86_64 SIMD (runtime AVX2 / SSSE3 / SSE2 dispatch).
// ---------------------------------------------------------------------------

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::*;
    use std::arch::x86_64::*;

    #[inline(always)]
    fn shuf_rgbx_128() -> __m128i {
        unsafe { _mm_setr_epi8(2, 1, 0, -1, 6, 5, 4, -1, 10, 9, 8, -1, 14, 13, 12, -1) }
    }

    #[inline(always)]
    fn shuf_rgb3_128() -> __m128i {
        unsafe { _mm_setr_epi8(2, 1, 0, -1, 5, 4, 3, -1, 8, 7, 6, -1, 11, 10, 9, -1) }
    }

    #[inline(always)]
    fn shuf_drop_alpha_128() -> __m128i {
        unsafe { _mm_setr_epi8(0, 1, 2, 4, 5, 6, 8, 9, 10, 12, 13, 14, -1, -1, -1, -1) }
    }

    #[inline(always)]
    fn shuf_bgra_to_rgb_128() -> __m128i {
        unsafe { _mm_setr_epi8(2, 1, 0, 6, 5, 4, 10, 9, 8, 14, 13, 12, -1, -1, -1, -1) }
    }

    #[target_feature(enable = "avx2")]
    pub unsafe fn bgrx_to_bgra_avx2(src: *const u8, dst: *mut u8, pixels: usize) {
        unsafe {
            let alpha = _mm256_set1_epi32(0xff00_0000u32 as i32);
            let mut i = 0;
            let unroll_end = pixels & !31;
            while i < unroll_end {
                let sp = src.add(i * 4);
                let dp = dst.add(i * 4);
                let v0 = _mm256_loadu_si256(sp.cast());
                let v1 = _mm256_loadu_si256(sp.add(32).cast());
                let v2 = _mm256_loadu_si256(sp.add(64).cast());
                let v3 = _mm256_loadu_si256(sp.add(96).cast());
                _mm256_storeu_si256(dp.cast(), _mm256_or_si256(v0, alpha));
                _mm256_storeu_si256(dp.add(32).cast(), _mm256_or_si256(v1, alpha));
                _mm256_storeu_si256(dp.add(64).cast(), _mm256_or_si256(v2, alpha));
                _mm256_storeu_si256(dp.add(96).cast(), _mm256_or_si256(v3, alpha));
                i += 32;
            }
            let avx_end = pixels & !7;
            while i < avx_end {
                let v = _mm256_loadu_si256(src.add(i * 4).cast());
                _mm256_storeu_si256(dst.add(i * 4).cast(), _mm256_or_si256(v, alpha));
                i += 8;
            }
            map_4bpp_scalar(
                src.add(i * 4),
                dst.add(i * 4),
                pixels - i,
                bgrx_to_bgra_word,
            );
        }
    }

    #[target_feature(enable = "sse2")]
    pub unsafe fn bgrx_to_bgra_sse2(src: *const u8, dst: *mut u8, pixels: usize) {
        unsafe {
            let alpha = _mm_set1_epi32(0xff00_0000u32 as i32);
            let mut i = 0;
            let sse_end = pixels & !3;
            while i < sse_end {
                let v = _mm_loadu_si128(src.add(i * 4).cast());
                _mm_storeu_si128(dst.add(i * 4).cast(), _mm_or_si128(v, alpha));
                i += 4;
            }
            map_4bpp_scalar(
                src.add(i * 4),
                dst.add(i * 4),
                pixels - i,
                bgrx_to_bgra_word,
            );
        }
    }

    #[target_feature(enable = "avx2")]
    pub unsafe fn xbgr_to_bgra_avx2(src: *const u8, dst: *mut u8, pixels: usize) {
        unsafe {
            let alpha = _mm256_set1_epi32(0xff00_0000u32 as i32);
            let mut i = 0;
            let unroll_end = pixels & !31;
            while i < unroll_end {
                let sp = src.add(i * 4);
                let dp = dst.add(i * 4);
                let v0 = _mm256_loadu_si256(sp.cast());
                let v1 = _mm256_loadu_si256(sp.add(32).cast());
                let v2 = _mm256_loadu_si256(sp.add(64).cast());
                let v3 = _mm256_loadu_si256(sp.add(96).cast());
                _mm256_storeu_si256(
                    dp.cast(),
                    _mm256_or_si256(_mm256_srli_epi32::<8>(v0), alpha),
                );
                _mm256_storeu_si256(
                    dp.add(32).cast(),
                    _mm256_or_si256(_mm256_srli_epi32::<8>(v1), alpha),
                );
                _mm256_storeu_si256(
                    dp.add(64).cast(),
                    _mm256_or_si256(_mm256_srli_epi32::<8>(v2), alpha),
                );
                _mm256_storeu_si256(
                    dp.add(96).cast(),
                    _mm256_or_si256(_mm256_srli_epi32::<8>(v3), alpha),
                );
                i += 32;
            }
            let avx_end = pixels & !7;
            while i < avx_end {
                let v = _mm256_loadu_si256(src.add(i * 4).cast());
                _mm256_storeu_si256(
                    dst.add(i * 4).cast(),
                    _mm256_or_si256(_mm256_srli_epi32::<8>(v), alpha),
                );
                i += 8;
            }
            map_4bpp_scalar(
                src.add(i * 4),
                dst.add(i * 4),
                pixels - i,
                xbgr_to_bgra_word,
            );
        }
    }

    #[target_feature(enable = "sse2")]
    pub unsafe fn xbgr_to_bgra_sse2(src: *const u8, dst: *mut u8, pixels: usize) {
        unsafe {
            let alpha = _mm_set1_epi32(0xff00_0000u32 as i32);
            let mut i = 0;
            let sse_end = pixels & !3;
            while i < sse_end {
                let v = _mm_loadu_si128(src.add(i * 4).cast());
                _mm_storeu_si128(
                    dst.add(i * 4).cast(),
                    _mm_or_si128(_mm_srli_epi32::<8>(v), alpha),
                );
                i += 4;
            }
            map_4bpp_scalar(
                src.add(i * 4),
                dst.add(i * 4),
                pixels - i,
                xbgr_to_bgra_word,
            );
        }
    }

    #[target_feature(enable = "avx2")]
    pub unsafe fn rgbx_to_bgra_avx2(src: *const u8, dst: *mut u8, pixels: usize) {
        unsafe {
            let shuf = _mm256_broadcastsi128_si256(shuf_rgbx_128());
            let alpha = _mm256_set1_epi32(0xff00_0000u32 as i32);
            let mut i = 0;
            let unroll_end = pixels & !31;
            while i < unroll_end {
                let sp = src.add(i * 4);
                let dp = dst.add(i * 4);
                let v0 = _mm256_loadu_si256(sp.cast());
                let v1 = _mm256_loadu_si256(sp.add(32).cast());
                let v2 = _mm256_loadu_si256(sp.add(64).cast());
                let v3 = _mm256_loadu_si256(sp.add(96).cast());
                _mm256_storeu_si256(
                    dp.cast(),
                    _mm256_or_si256(_mm256_shuffle_epi8(v0, shuf), alpha),
                );
                _mm256_storeu_si256(
                    dp.add(32).cast(),
                    _mm256_or_si256(_mm256_shuffle_epi8(v1, shuf), alpha),
                );
                _mm256_storeu_si256(
                    dp.add(64).cast(),
                    _mm256_or_si256(_mm256_shuffle_epi8(v2, shuf), alpha),
                );
                _mm256_storeu_si256(
                    dp.add(96).cast(),
                    _mm256_or_si256(_mm256_shuffle_epi8(v3, shuf), alpha),
                );
                i += 32;
            }
            let avx_end = pixels & !7;
            while i < avx_end {
                let v = _mm256_loadu_si256(src.add(i * 4).cast());
                _mm256_storeu_si256(
                    dst.add(i * 4).cast(),
                    _mm256_or_si256(_mm256_shuffle_epi8(v, shuf), alpha),
                );
                i += 8;
            }
            map_4bpp_scalar(src.add(i * 4), dst.add(i * 4), pixels - i, rgb_to_bgra_word);
        }
    }

    #[target_feature(enable = "ssse3")]
    pub unsafe fn rgbx_to_bgra_ssse3(src: *const u8, dst: *mut u8, pixels: usize) {
        unsafe {
            let shuf = shuf_rgbx_128();
            let alpha = _mm_set1_epi32(0xff00_0000u32 as i32);
            let mut i = 0;
            let sse_end = pixels & !3;
            while i < sse_end {
                let v = _mm_loadu_si128(src.add(i * 4).cast());
                _mm_storeu_si128(
                    dst.add(i * 4).cast(),
                    _mm_or_si128(_mm_shuffle_epi8(v, shuf), alpha),
                );
                i += 4;
            }
            map_4bpp_scalar(src.add(i * 4), dst.add(i * 4), pixels - i, rgb_to_bgra_word);
        }
    }

    /// Converts 16 RGB pixels (48 bytes) into 16 BGRA pixels (64 bytes) with
    /// zero over-read: 3x 16-byte loads + `alignr` + `pshufb`.
    #[target_feature(enable = "ssse3")]
    pub unsafe fn rgb_to_bgra_ssse3(src: *const u8, dst: *mut u8, pixels: usize) {
        unsafe {
            let shuf = shuf_rgb3_128();
            let alpha = _mm_set1_epi32(0xff00_0000u32 as i32);
            let mut i = 0;
            let vec_end = pixels & !15;
            while i < vec_end {
                let sp = src.add(i * 3);
                let dp = dst.add(i * 4);
                let v0 = _mm_loadu_si128(sp.cast());
                let v1 = _mm_loadu_si128(sp.add(16).cast());
                let v2 = _mm_loadu_si128(sp.add(32).cast());

                let g0 = v0;
                let g1 = _mm_alignr_epi8::<12>(v1, v0);
                let g2 = _mm_alignr_epi8::<8>(v2, v1);
                let g3 = _mm_srli_si128::<4>(v2);

                _mm_storeu_si128(dp.cast(), _mm_or_si128(_mm_shuffle_epi8(g0, shuf), alpha));
                _mm_storeu_si128(
                    dp.add(16).cast(),
                    _mm_or_si128(_mm_shuffle_epi8(g1, shuf), alpha),
                );
                _mm_storeu_si128(
                    dp.add(32).cast(),
                    _mm_or_si128(_mm_shuffle_epi8(g2, shuf), alpha),
                );
                _mm_storeu_si128(
                    dp.add(48).cast(),
                    _mm_or_si128(_mm_shuffle_epi8(g3, shuf), alpha),
                );
                i += 16;
            }
            rgb_to_bgra_scalar(src.add(i * 3), dst.add(i * 4), pixels - i);
        }
    }

    /// Converts 32 RGB pixels (96 bytes) into 32 BGRA pixels (128 bytes) per
    /// iteration using 3x 256-bit loads, `vperm2i128`, `vpermd`, and `vpshufb`,
    /// with zero over-read. Falls through to 16 px and scalar tails.
    #[target_feature(enable = "avx2")]
    pub unsafe fn rgb_to_bgra_avx2(src: *const u8, dst: *mut u8, pixels: usize) {
        unsafe {
            let shuf = _mm256_broadcastsi128_si256(shuf_rgb3_128());
            let alpha = _mm256_set1_epi32(0xff00_0000u32 as i32);
            let perm_lo = _mm256_setr_epi32(0, 1, 2, 0, 3, 4, 5, 0);
            let perm_hi = _mm256_setr_epi32(2, 3, 4, 0, 5, 6, 7, 0);
            let mut i = 0;
            let unroll_end = pixels & !31;
            while i < unroll_end {
                let sp = src.add(i * 3);
                let dp = dst.add(i * 4);
                let v0 = _mm256_loadu_si256(sp.cast());
                let v1 = _mm256_loadu_si256(sp.add(32).cast());
                let v2 = _mm256_loadu_si256(sp.add(64).cast());

                let m1 = _mm256_permute2x128_si256::<0x21>(v0, v1);
                let m2 = _mm256_permute2x128_si256::<0x21>(v1, v2);

                let g0 = _mm256_permutevar8x32_epi32(v0, perm_lo);
                let g1 = _mm256_permutevar8x32_epi32(m1, perm_hi);
                let g2 = _mm256_permutevar8x32_epi32(m2, perm_lo);
                let g3 = _mm256_permutevar8x32_epi32(v2, perm_hi);

                _mm256_storeu_si256(
                    dp.cast(),
                    _mm256_or_si256(_mm256_shuffle_epi8(g0, shuf), alpha),
                );
                _mm256_storeu_si256(
                    dp.add(32).cast(),
                    _mm256_or_si256(_mm256_shuffle_epi8(g1, shuf), alpha),
                );
                _mm256_storeu_si256(
                    dp.add(64).cast(),
                    _mm256_or_si256(_mm256_shuffle_epi8(g2, shuf), alpha),
                );
                _mm256_storeu_si256(
                    dp.add(96).cast(),
                    _mm256_or_si256(_mm256_shuffle_epi8(g3, shuf), alpha),
                );
                i += 32;
            }
            if i + 16 <= pixels {
                let sp = src.add(i * 3);
                let dp = dst.add(i * 4);
                let v0 = _mm_loadu_si128(sp.cast());
                let v1 = _mm_loadu_si128(sp.add(16).cast());
                let v2 = _mm_loadu_si128(sp.add(32).cast());

                let g0 = v0;
                let g1 = _mm_alignr_epi8::<12>(v1, v0);
                let g2 = _mm_alignr_epi8::<8>(v2, v1);
                let g3 = _mm_srli_si128::<4>(v2);

                let lo = _mm256_set_m128i(g1, g0);
                let hi = _mm256_set_m128i(g3, g2);

                _mm256_storeu_si256(
                    dp.cast(),
                    _mm256_or_si256(_mm256_shuffle_epi8(lo, shuf), alpha),
                );
                _mm256_storeu_si256(
                    dp.add(32).cast(),
                    _mm256_or_si256(_mm256_shuffle_epi8(hi, shuf), alpha),
                );
                i += 16;
            }
            rgb_to_bgra_scalar(src.add(i * 3), dst.add(i * 4), pixels - i);
        }
    }

    #[target_feature(enable = "avx2")]
    pub unsafe fn rgb_to_bgra_backward_avx2(buf: *mut u8, mut pixels: usize) {
        unsafe {
            let shuf = _mm256_broadcastsi128_si256(shuf_rgb3_128());
            let alpha = _mm256_set1_epi32(0xff00_0000u32 as i32);
            let perm_lo = _mm256_setr_epi32(0, 1, 2, 0, 3, 4, 5, 0);
            let perm_hi = _mm256_setr_epi32(2, 3, 4, 0, 5, 6, 7, 0);
            while pixels >= 32 {
                pixels -= 32;
                let sp = buf.add(pixels * 3);
                let dp = buf.add(pixels * 4);
                let v0 = _mm256_loadu_si256(sp.cast());
                let v1 = _mm256_loadu_si256(sp.add(32).cast());
                let v2 = _mm256_loadu_si256(sp.add(64).cast());

                let m1 = _mm256_permute2x128_si256::<0x21>(v0, v1);
                let m2 = _mm256_permute2x128_si256::<0x21>(v1, v2);

                let g0 = _mm256_permutevar8x32_epi32(v0, perm_lo);
                let g1 = _mm256_permutevar8x32_epi32(m1, perm_hi);
                let g2 = _mm256_permutevar8x32_epi32(m2, perm_lo);
                let g3 = _mm256_permutevar8x32_epi32(v2, perm_hi);

                _mm256_storeu_si256(
                    dp.cast(),
                    _mm256_or_si256(_mm256_shuffle_epi8(g0, shuf), alpha),
                );
                _mm256_storeu_si256(
                    dp.add(32).cast(),
                    _mm256_or_si256(_mm256_shuffle_epi8(g1, shuf), alpha),
                );
                _mm256_storeu_si256(
                    dp.add(64).cast(),
                    _mm256_or_si256(_mm256_shuffle_epi8(g2, shuf), alpha),
                );
                _mm256_storeu_si256(
                    dp.add(96).cast(),
                    _mm256_or_si256(_mm256_shuffle_epi8(g3, shuf), alpha),
                );
            }
            if pixels >= 16 {
                pixels -= 16;
                let sp = buf.add(pixels * 3);
                let dp = buf.add(pixels * 4);
                let v0 = _mm_loadu_si128(sp.cast());
                let v1 = _mm_loadu_si128(sp.add(16).cast());
                let v2 = _mm_loadu_si128(sp.add(32).cast());

                let g0 = v0;
                let g1 = _mm_alignr_epi8::<12>(v1, v0);
                let g2 = _mm_alignr_epi8::<8>(v2, v1);
                let g3 = _mm_srli_si128::<4>(v2);

                let lo = _mm256_set_m128i(g1, g0);
                let hi = _mm256_set_m128i(g3, g2);

                _mm256_storeu_si256(
                    dp.cast(),
                    _mm256_or_si256(_mm256_shuffle_epi8(lo, shuf), alpha),
                );
                _mm256_storeu_si256(
                    dp.add(32).cast(),
                    _mm256_or_si256(_mm256_shuffle_epi8(hi, shuf), alpha),
                );
            }
            rgb_to_bgra_backward_scalar(buf, pixels);
        }
    }

    #[target_feature(enable = "ssse3")]
    pub unsafe fn rgb_to_bgra_backward_ssse3(buf: *mut u8, mut pixels: usize) {
        unsafe {
            let shuf = shuf_rgb3_128();
            let alpha = _mm_set1_epi32(0xff00_0000u32 as i32);
            while pixels >= 16 {
                pixels -= 16;
                let sp = buf.add(pixels * 3);
                let dp = buf.add(pixels * 4);
                let v0 = _mm_loadu_si128(sp.cast());
                let v1 = _mm_loadu_si128(sp.add(16).cast());
                let v2 = _mm_loadu_si128(sp.add(32).cast());

                let g0 = v0;
                let g1 = _mm_alignr_epi8::<12>(v1, v0);
                let g2 = _mm_alignr_epi8::<8>(v2, v1);
                let g3 = _mm_srli_si128::<4>(v2);

                _mm_storeu_si128(dp.cast(), _mm_or_si128(_mm_shuffle_epi8(g0, shuf), alpha));
                _mm_storeu_si128(
                    dp.add(16).cast(),
                    _mm_or_si128(_mm_shuffle_epi8(g1, shuf), alpha),
                );
                _mm_storeu_si128(
                    dp.add(32).cast(),
                    _mm_or_si128(_mm_shuffle_epi8(g2, shuf), alpha),
                );
                _mm_storeu_si128(
                    dp.add(48).cast(),
                    _mm_or_si128(_mm_shuffle_epi8(g3, shuf), alpha),
                );
            }
            rgb_to_bgra_backward_scalar(buf, pixels);
        }
    }

    /// Packs 16x 4-byte pixels (64 bytes) into 3x 16-byte stores (48 bytes).
    ///
    /// Safe for both disjoint buffers and `src == dst`: all four input vectors
    /// are loaded before any output vector is written.
    #[target_feature(enable = "ssse3")]
    #[inline]
    unsafe fn pack_4to3_ssse3_inner(
        src: *const u8,
        dst: *mut u8,
        pixels: usize,
        shuf: __m128i,
        tail_shuffle: fn(u32) -> u32,
    ) {
        unsafe {
            let mut i = 0;
            let vec_end = pixels & !15;
            while i < vec_end {
                let sp = src.add(i * 4);
                let dp = dst.add(i * 3);
                let v0 = _mm_loadu_si128(sp.cast());
                let v1 = _mm_loadu_si128(sp.add(16).cast());
                let v2 = _mm_loadu_si128(sp.add(32).cast());
                let v3 = _mm_loadu_si128(sp.add(48).cast());

                let a = _mm_shuffle_epi8(v0, shuf);
                let b = _mm_shuffle_epi8(v1, shuf);
                let c = _mm_shuffle_epi8(v2, shuf);
                let d = _mm_shuffle_epi8(v3, shuf);

                let out0 = _mm_or_si128(a, _mm_slli_si128::<12>(b));
                let out1 = _mm_or_si128(_mm_srli_si128::<4>(b), _mm_slli_si128::<8>(c));
                let out2 = _mm_or_si128(_mm_srli_si128::<8>(c), _mm_slli_si128::<4>(d));

                _mm_storeu_si128(dp.cast(), out0);
                _mm_storeu_si128(dp.add(16).cast(), out1);
                _mm_storeu_si128(dp.add(32).cast(), out2);
                i += 16;
            }
            pack_4to3_scalar(src.add(i * 4), dst.add(i * 3), pixels - i, tail_shuffle);
        }
    }

    /// Packs 32x 4-byte pixels (128 bytes) into 3x 32-byte stores (96 bytes)
    /// using `vpshufb`, `vpermd`, and `vpblendd`. Safe for both disjoint
    /// buffers and `src == dst` because all four input vectors are loaded
    /// before any output vector is written. Falls through to 16 px and scalar
    /// tails.
    #[target_feature(enable = "avx2")]
    #[inline]
    unsafe fn pack_4to3_avx2_inner(
        src: *const u8,
        dst: *mut u8,
        pixels: usize,
        shuf_128: __m128i,
        tail_shuffle: fn(u32) -> u32,
    ) {
        unsafe {
            let shuf = _mm256_broadcastsi128_si256(shuf_128);
            let perm_a = _mm256_setr_epi32(0, 1, 2, 4, 5, 6, 7, 7);
            let perm_b = _mm256_setr_epi32(2, 4, 5, 6, 7, 7, 0, 1);
            let perm_c = _mm256_setr_epi32(5, 6, 7, 7, 0, 1, 2, 4);
            let perm_d = _mm256_setr_epi32(7, 7, 0, 1, 2, 4, 5, 6);
            let mut i = 0;
            let unroll_end = pixels & !31;
            while i < unroll_end {
                let sp = src.add(i * 4);
                let dp = dst.add(i * 3);
                let a = _mm256_shuffle_epi8(_mm256_loadu_si256(sp.cast()), shuf);
                let b = _mm256_shuffle_epi8(_mm256_loadu_si256(sp.add(32).cast()), shuf);
                let c = _mm256_shuffle_epi8(_mm256_loadu_si256(sp.add(64).cast()), shuf);
                let d = _mm256_shuffle_epi8(_mm256_loadu_si256(sp.add(96).cast()), shuf);

                let ap = _mm256_permutevar8x32_epi32(a, perm_a);
                let bp = _mm256_permutevar8x32_epi32(b, perm_b);
                let cp = _mm256_permutevar8x32_epi32(c, perm_c);
                let dp_v = _mm256_permutevar8x32_epi32(d, perm_d);

                let out0 = _mm256_blend_epi32::<0b1100_0000>(ap, bp);
                let out1 = _mm256_blend_epi32::<0b1111_0000>(bp, cp);
                let out2 = _mm256_blend_epi32::<0b1111_1100>(cp, dp_v);

                _mm256_storeu_si256(dp.cast(), out0);
                _mm256_storeu_si256(dp.add(32).cast(), out1);
                _mm256_storeu_si256(dp.add(64).cast(), out2);
                i += 32;
            }
            if i + 16 <= pixels {
                let sp = src.add(i * 4);
                let dp = dst.add(i * 3);
                let lo = _mm256_shuffle_epi8(_mm256_loadu_si256(sp.cast()), shuf);
                let hi = _mm256_shuffle_epi8(_mm256_loadu_si256(sp.add(32).cast()), shuf);

                let a = _mm256_castsi256_si128(lo);
                let b = _mm256_extracti128_si256::<1>(lo);
                let c = _mm256_castsi256_si128(hi);
                let d = _mm256_extracti128_si256::<1>(hi);

                let out0 = _mm_or_si128(a, _mm_slli_si128::<12>(b));
                let out1 = _mm_or_si128(_mm_srli_si128::<4>(b), _mm_slli_si128::<8>(c));
                let out2 = _mm_or_si128(_mm_srli_si128::<8>(c), _mm_slli_si128::<4>(d));

                _mm_storeu_si128(dp.cast(), out0);
                _mm_storeu_si128(dp.add(16).cast(), out1);
                _mm_storeu_si128(dp.add(32).cast(), out2);
                i += 16;
            }
            pack_4to3_scalar(src.add(i * 4), dst.add(i * 3), pixels - i, tail_shuffle);
        }
    }

    #[target_feature(enable = "avx2")]
    pub unsafe fn drop_alpha_avx2(src: *const u8, dst: *mut u8, pixels: usize) {
        unsafe {
            pack_4to3_avx2_inner(src, dst, pixels, shuf_drop_alpha_128(), bgra_to_bgr_word);
        }
    }

    #[target_feature(enable = "ssse3")]
    pub unsafe fn drop_alpha_ssse3(src: *const u8, dst: *mut u8, pixels: usize) {
        unsafe {
            pack_4to3_ssse3_inner(src, dst, pixels, shuf_drop_alpha_128(), bgra_to_bgr_word);
        }
    }

    #[target_feature(enable = "avx2")]
    pub unsafe fn bgra_to_rgb_avx2(src: *const u8, dst: *mut u8, pixels: usize) {
        unsafe {
            pack_4to3_avx2_inner(src, dst, pixels, shuf_bgra_to_rgb_128(), bgra_to_rgb_word);
        }
    }

    #[target_feature(enable = "ssse3")]
    pub unsafe fn bgra_to_rgb_ssse3(src: *const u8, dst: *mut u8, pixels: usize) {
        unsafe {
            pack_4to3_ssse3_inner(src, dst, pixels, shuf_bgra_to_rgb_128(), bgra_to_rgb_word);
        }
    }
}

// ---------------------------------------------------------------------------
// aarch64 NEON SIMD (always available on aarch64 targets).
// ---------------------------------------------------------------------------

#[cfg(target_arch = "aarch64")]
mod neon {
    use super::*;
    use std::arch::aarch64::*;

    pub unsafe fn bgrx_to_bgra_neon(src: *const u8, dst: *mut u8, pixels: usize) {
        unsafe {
            let alpha = vreinterpretq_u8_u32(vdupq_n_u32(0xff00_0000u32.to_le()));
            let mut i = 0;
            let unroll_end = pixels & !15;
            while i < unroll_end {
                let sp = src.add(i * 4);
                let dp = dst.add(i * 4);
                let v0 = vld1q_u8(sp);
                let v1 = vld1q_u8(sp.add(16));
                let v2 = vld1q_u8(sp.add(32));
                let v3 = vld1q_u8(sp.add(48));
                vst1q_u8(dp, vorrq_u8(v0, alpha));
                vst1q_u8(dp.add(16), vorrq_u8(v1, alpha));
                vst1q_u8(dp.add(32), vorrq_u8(v2, alpha));
                vst1q_u8(dp.add(48), vorrq_u8(v3, alpha));
                i += 16;
            }
            let vec_end = pixels & !3;
            while i < vec_end {
                let v = vld1q_u8(src.add(i * 4));
                vst1q_u8(dst.add(i * 4), vorrq_u8(v, alpha));
                i += 4;
            }
            while i < pixels {
                let mut word = [0u8; 4];
                std::ptr::copy_nonoverlapping(src.add(i * 4), word.as_mut_ptr(), 4);
                let out = bgrx_to_bgra_word(u32::from_le_bytes(word)).to_le();
                dst.add(i * 4).cast::<u32>().write_unaligned(out);
                i += 1;
            }
        }
    }

    pub unsafe fn xbgr_to_bgra_neon(src: *const u8, dst: *mut u8, pixels: usize) {
        unsafe {
            let alpha = vdupq_n_u8(255);
            let mut i = 0;
            let unroll_end = pixels & !31;
            while i < unroll_end {
                let sp = src.add(i * 4);
                let dp = dst.add(i * 4);
                let px0 = vld4q_u8(sp);
                let px1 = vld4q_u8(sp.add(64));
                vst4q_u8(dp, uint8x16x4_t(px0.1, px0.2, px0.3, alpha));
                vst4q_u8(dp.add(64), uint8x16x4_t(px1.1, px1.2, px1.3, alpha));
                i += 32;
            }
            if i + 16 <= pixels {
                let px = vld4q_u8(src.add(i * 4));
                vst4q_u8(dst.add(i * 4), uint8x16x4_t(px.1, px.2, px.3, alpha));
                i += 16;
            }
            while i < pixels {
                let mut word = [0u8; 4];
                std::ptr::copy_nonoverlapping(src.add(i * 4), word.as_mut_ptr(), 4);
                let out = xbgr_to_bgra_word(u32::from_le_bytes(word)).to_le();
                dst.add(i * 4).cast::<u32>().write_unaligned(out);
                i += 1;
            }
        }
    }

    pub unsafe fn rgbx_to_bgra_neon(src: *const u8, dst: *mut u8, pixels: usize) {
        unsafe {
            let alpha = vdupq_n_u8(255);
            let mut i = 0;
            let unroll_end = pixels & !31;
            while i < unroll_end {
                let sp = src.add(i * 4);
                let dp = dst.add(i * 4);
                let px0 = vld4q_u8(sp);
                let px1 = vld4q_u8(sp.add(64));
                vst4q_u8(dp, uint8x16x4_t(px0.2, px0.1, px0.0, alpha));
                vst4q_u8(dp.add(64), uint8x16x4_t(px1.2, px1.1, px1.0, alpha));
                i += 32;
            }
            if i + 16 <= pixels {
                let px = vld4q_u8(src.add(i * 4));
                vst4q_u8(dst.add(i * 4), uint8x16x4_t(px.2, px.1, px.0, alpha));
                i += 16;
            }
            while i < pixels {
                let mut word = [0u8; 4];
                std::ptr::copy_nonoverlapping(src.add(i * 4), word.as_mut_ptr(), 4);
                let out = rgb_to_bgra_word(u32::from_le_bytes(word)).to_le();
                dst.add(i * 4).cast::<u32>().write_unaligned(out);
                i += 1;
            }
        }
    }

    pub unsafe fn rgb_to_bgra_neon(src: *const u8, dst: *mut u8, pixels: usize) {
        unsafe {
            let alpha = vdupq_n_u8(255);
            let mut i = 0;
            let unroll_end = pixels & !31;
            while i < unroll_end {
                let sp = src.add(i * 3);
                let dp = dst.add(i * 4);
                let px0 = vld3q_u8(sp);
                let px1 = vld3q_u8(sp.add(48));
                vst4q_u8(dp, uint8x16x4_t(px0.2, px0.1, px0.0, alpha));
                vst4q_u8(dp.add(64), uint8x16x4_t(px1.2, px1.1, px1.0, alpha));
                i += 32;
            }
            if i + 16 <= pixels {
                let px = vld3q_u8(src.add(i * 3));
                vst4q_u8(dst.add(i * 4), uint8x16x4_t(px.2, px.1, px.0, alpha));
                i += 16;
            }
            while i < pixels {
                let sp = src.add(i * 3);
                let out = u32::from_le_bytes([*sp.add(2), *sp.add(1), *sp, 255]).to_le();
                dst.add(i * 4).cast::<u32>().write_unaligned(out);
                i += 1;
            }
        }
    }

    pub unsafe fn rgb_to_bgra_backward_neon(buf: *mut u8, mut pixels: usize) {
        unsafe {
            let alpha = vdupq_n_u8(255);
            while pixels >= 32 {
                pixels -= 32;
                let sp = buf.add(pixels * 3);
                let dp = buf.add(pixels * 4);
                let px0 = vld3q_u8(sp);
                let px1 = vld3q_u8(sp.add(48));
                vst4q_u8(dp, uint8x16x4_t(px0.2, px0.1, px0.0, alpha));
                vst4q_u8(dp.add(64), uint8x16x4_t(px1.2, px1.1, px1.0, alpha));
            }
            if pixels >= 16 {
                pixels -= 16;
                let px = vld3q_u8(buf.add(pixels * 3));
                vst4q_u8(buf.add(pixels * 4), uint8x16x4_t(px.2, px.1, px.0, alpha));
            }
            rgb_to_bgra_backward_scalar(buf, pixels);
        }
    }

    pub unsafe fn drop_alpha_neon(src: *const u8, dst: *mut u8, pixels: usize) {
        unsafe {
            let mut i = 0;
            let unroll_end = pixels & !31;
            while i < unroll_end {
                let sp = src.add(i * 4);
                let dp = dst.add(i * 3);
                let px0 = vld4q_u8(sp);
                let px1 = vld4q_u8(sp.add(64));
                vst3q_u8(dp, uint8x16x3_t(px0.0, px0.1, px0.2));
                vst3q_u8(dp.add(48), uint8x16x3_t(px1.0, px1.1, px1.2));
                i += 32;
            }
            if i + 16 <= pixels {
                let px = vld4q_u8(src.add(i * 4));
                vst3q_u8(dst.add(i * 3), uint8x16x3_t(px.0, px.1, px.2));
                i += 16;
            }
            pack_4to3_scalar(src.add(i * 4), dst.add(i * 3), pixels - i, bgra_to_bgr_word);
        }
    }

    pub unsafe fn bgra_to_rgb_neon(src: *const u8, dst: *mut u8, pixels: usize) {
        unsafe {
            let mut i = 0;
            let unroll_end = pixels & !31;
            while i < unroll_end {
                let sp = src.add(i * 4);
                let dp = dst.add(i * 3);
                let px0 = vld4q_u8(sp);
                let px1 = vld4q_u8(sp.add(64));
                vst3q_u8(dp, uint8x16x3_t(px0.2, px0.1, px0.0));
                vst3q_u8(dp.add(48), uint8x16x3_t(px1.2, px1.1, px1.0));
                i += 32;
            }
            if i + 16 <= pixels {
                let px = vld4q_u8(src.add(i * 4));
                vst3q_u8(dst.add(i * 3), uint8x16x3_t(px.2, px.1, px.0));
                i += 16;
            }
            pack_4to3_scalar(src.add(i * 4), dst.add(i * 3), pixels - i, bgra_to_rgb_word);
        }
    }
}

// ---------------------------------------------------------------------------
// Public crate-internal dispatch entry points.
// ---------------------------------------------------------------------------

/// # Safety
/// `src` must be readable for `pixels * 4` bytes and `dst` writable for
/// `pixels * 4` bytes. `src` and `dst` must either be disjoint or identical.
#[inline]
pub(crate) unsafe fn bgrx_to_bgra(src: *const u8, dst: *mut u8, pixels: usize) {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            unsafe { x86::bgrx_to_bgra_avx2(src, dst, pixels) };
            return;
        }
        unsafe { x86::bgrx_to_bgra_sse2(src, dst, pixels) };
    }
    #[cfg(target_arch = "aarch64")]
    {
        unsafe { neon::bgrx_to_bgra_neon(src, dst, pixels) };
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        unsafe { map_4bpp_scalar(src, dst, pixels, bgrx_to_bgra_word) };
    }
}

/// # Safety
/// Same contract as [`bgrx_to_bgra`].
#[inline]
pub(crate) unsafe fn xbgr_to_bgra(src: *const u8, dst: *mut u8, pixels: usize) {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            unsafe { x86::xbgr_to_bgra_avx2(src, dst, pixels) };
            return;
        }
        unsafe { x86::xbgr_to_bgra_sse2(src, dst, pixels) };
    }
    #[cfg(target_arch = "aarch64")]
    {
        unsafe { neon::xbgr_to_bgra_neon(src, dst, pixels) };
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        unsafe { map_4bpp_scalar(src, dst, pixels, xbgr_to_bgra_word) };
    }
}

/// # Safety
/// Same contract as [`bgrx_to_bgra`].
#[inline]
pub(crate) unsafe fn rgbx_to_bgra(src: *const u8, dst: *mut u8, pixels: usize) {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            unsafe { x86::rgbx_to_bgra_avx2(src, dst, pixels) };
            return;
        }
        if std::arch::is_x86_feature_detected!("ssse3") {
            unsafe { x86::rgbx_to_bgra_ssse3(src, dst, pixels) };
            return;
        }
        unsafe { map_4bpp_scalar(src, dst, pixels, rgb_to_bgra_word) };
    }
    #[cfg(target_arch = "aarch64")]
    {
        unsafe { neon::rgbx_to_bgra_neon(src, dst, pixels) };
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        unsafe { map_4bpp_scalar(src, dst, pixels, rgb_to_bgra_word) };
    }
}

/// # Safety
/// `src` must be readable for `pixels * 3` bytes, `dst` writable for
/// `pixels * 4` bytes, and the two ranges must not overlap.
#[inline]
pub(crate) unsafe fn rgb_to_bgra(src: *const u8, dst: *mut u8, pixels: usize) {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            unsafe { x86::rgb_to_bgra_avx2(src, dst, pixels) };
            return;
        }
        if std::arch::is_x86_feature_detected!("ssse3") {
            unsafe { x86::rgb_to_bgra_ssse3(src, dst, pixels) };
            return;
        }
        unsafe { rgb_to_bgra_scalar(src, dst, pixels) };
    }
    #[cfg(target_arch = "aarch64")]
    {
        unsafe { neon::rgb_to_bgra_neon(src, dst, pixels) };
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        unsafe { rgb_to_bgra_scalar(src, dst, pixels) };
    }
}

/// Expand `pixels` packed RGB pixels at the start of `buf` into BGRA pixels
/// in-place, walking backwards so unread source bytes are never overwritten.
///
/// # Safety
/// `buf` must be readable for `pixels * 3` bytes and writable for
/// `pixels * 4` bytes.
#[inline]
pub(crate) unsafe fn rgb_to_bgra_backward(buf: *mut u8, pixels: usize) {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            unsafe { x86::rgb_to_bgra_backward_avx2(buf, pixels) };
            return;
        }
        if std::arch::is_x86_feature_detected!("ssse3") {
            unsafe { x86::rgb_to_bgra_backward_ssse3(buf, pixels) };
            return;
        }
        unsafe { rgb_to_bgra_backward_scalar(buf, pixels) };
    }
    #[cfg(target_arch = "aarch64")]
    {
        unsafe { neon::rgb_to_bgra_backward_neon(buf, pixels) };
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        unsafe { rgb_to_bgra_backward_scalar(buf, pixels) };
    }
}

/// # Safety
/// `src` must be readable for `pixels * 4` bytes, `dst` writable for
/// `pixels * 3` bytes, and `src`/`dst` must either be disjoint or identical.
#[inline]
pub(crate) unsafe fn drop_alpha(src: *const u8, dst: *mut u8, pixels: usize) {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            unsafe { x86::drop_alpha_avx2(src, dst, pixels) };
            return;
        }
        if std::arch::is_x86_feature_detected!("ssse3") {
            unsafe { x86::drop_alpha_ssse3(src, dst, pixels) };
            return;
        }
        unsafe { pack_4to3_scalar(src, dst, pixels, bgra_to_bgr_word) };
    }
    #[cfg(target_arch = "aarch64")]
    {
        unsafe { neon::drop_alpha_neon(src, dst, pixels) };
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        unsafe { pack_4to3_scalar(src, dst, pixels, bgra_to_bgr_word) };
    }
}

/// # Safety
/// Same contract as [`drop_alpha`].
#[inline]
pub(crate) unsafe fn bgra_to_rgb(src: *const u8, dst: *mut u8, pixels: usize) {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            unsafe { x86::bgra_to_rgb_avx2(src, dst, pixels) };
            return;
        }
        if std::arch::is_x86_feature_detected!("ssse3") {
            unsafe { x86::bgra_to_rgb_ssse3(src, dst, pixels) };
            return;
        }
        unsafe { pack_4to3_scalar(src, dst, pixels, bgra_to_rgb_word) };
    }
    #[cfg(target_arch = "aarch64")]
    {
        unsafe { neon::bgra_to_rgb_neon(src, dst, pixels) };
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        unsafe { pack_4to3_scalar(src, dst, pixels, bgra_to_rgb_word) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pattern(len: usize, mul: usize) -> Vec<u8> {
        (0..len)
            .map(|i| (i.wrapping_mul(mul).wrapping_add(i / 7) & 0xff) as u8)
            .collect()
    }

    fn ref_bgrx_to_bgra(src: &[u8]) -> Vec<u8> {
        src.chunks_exact(4)
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect()
    }

    fn ref_xbgr_to_bgra(src: &[u8]) -> Vec<u8> {
        src.chunks_exact(4)
            .flat_map(|p| [p[1], p[2], p[3], 255])
            .collect()
    }

    fn ref_rgbx_to_bgra(src: &[u8]) -> Vec<u8> {
        src.chunks_exact(4)
            .flat_map(|p| [p[2], p[1], p[0], 255])
            .collect()
    }

    fn ref_rgb_to_bgra(src: &[u8]) -> Vec<u8> {
        src.chunks_exact(3)
            .flat_map(|p| [p[2], p[1], p[0], 255])
            .collect()
    }

    fn ref_drop_alpha(src: &[u8]) -> Vec<u8> {
        src.chunks_exact(4)
            .flat_map(|p| [p[0], p[1], p[2]])
            .collect()
    }

    fn ref_bgra_to_rgb(src: &[u8]) -> Vec<u8> {
        src.chunks_exact(4)
            .flat_map(|p| [p[2], p[1], p[0]])
            .collect()
    }

    #[test]
    fn dispatch_and_scalar_match_reference_for_0_to_129_pixels() {
        for pixels in 0..=129 {
            let src4 = pattern(pixels * 4, 37);
            let src3 = pattern(pixels * 3, 53);

            // 4 -> 4 (disjoint and in-place)
            let exp_bgrx = ref_bgrx_to_bgra(&src4);
            let exp_xbgr = ref_xbgr_to_bgra(&src4);
            let exp_rgbx = ref_rgbx_to_bgra(&src4);

            let mut out = vec![0xaa; pixels * 4];
            unsafe { bgrx_to_bgra(src4.as_ptr(), out.as_mut_ptr(), pixels) };
            assert_eq!(out, exp_bgrx, "bgrx disjoint pixels={pixels}");
            unsafe { xbgr_to_bgra(src4.as_ptr(), out.as_mut_ptr(), pixels) };
            assert_eq!(out, exp_xbgr, "xbgr disjoint pixels={pixels}");
            unsafe { rgbx_to_bgra(src4.as_ptr(), out.as_mut_ptr(), pixels) };
            assert_eq!(out, exp_rgbx, "rgbx disjoint pixels={pixels}");

            let mut ip = src4.clone();
            unsafe { bgrx_to_bgra(ip.as_ptr(), ip.as_mut_ptr(), pixels) };
            assert_eq!(ip, exp_bgrx, "bgrx in-place pixels={pixels}");
            let mut ip = src4.clone();
            unsafe { xbgr_to_bgra(ip.as_ptr(), ip.as_mut_ptr(), pixels) };
            assert_eq!(ip, exp_xbgr, "xbgr in-place pixels={pixels}");
            let mut ip = src4.clone();
            unsafe { rgbx_to_bgra(ip.as_ptr(), ip.as_mut_ptr(), pixels) };
            assert_eq!(ip, exp_rgbx, "rgbx in-place pixels={pixels}");

            // 3 -> 4 (disjoint and backward in-place)
            let exp_rgb = ref_rgb_to_bgra(&src3);
            let mut out = vec![0xaa; pixels * 4];
            unsafe { rgb_to_bgra(src3.as_ptr(), out.as_mut_ptr(), pixels) };
            assert_eq!(out, exp_rgb, "rgb->bgra disjoint pixels={pixels}");

            let mut bw = vec![0xaa; pixels * 4];
            bw[..src3.len()].copy_from_slice(&src3);
            unsafe { rgb_to_bgra_backward(bw.as_mut_ptr(), pixels) };
            assert_eq!(bw, exp_rgb, "rgb->bgra backward pixels={pixels}");

            // 4 -> 3 (disjoint and in-place)
            let exp_bgr = ref_drop_alpha(&src4);
            let exp_rgb3 = ref_bgra_to_rgb(&src4);
            let mut out3 = vec![0xaa; pixels * 3];
            unsafe { drop_alpha(src4.as_ptr(), out3.as_mut_ptr(), pixels) };
            assert_eq!(out3, exp_bgr, "drop_alpha disjoint pixels={pixels}");
            unsafe { bgra_to_rgb(src4.as_ptr(), out3.as_mut_ptr(), pixels) };
            assert_eq!(out3, exp_rgb3, "bgra_to_rgb disjoint pixels={pixels}");

            let mut ip = src4.clone();
            unsafe { drop_alpha(ip.as_ptr(), ip.as_mut_ptr(), pixels) };
            assert_eq!(
                &ip[..pixels * 3],
                exp_bgr,
                "drop_alpha in-place pixels={pixels}"
            );
            let mut ip = src4.clone();
            unsafe { bgra_to_rgb(ip.as_ptr(), ip.as_mut_ptr(), pixels) };
            assert_eq!(
                &ip[..pixels * 3],
                exp_rgb3,
                "bgra_to_rgb in-place pixels={pixels}"
            );

            // Scalar fallback equivalence
            let mut s4 = vec![0xaa; pixels * 4];
            unsafe { map_4bpp_scalar(src4.as_ptr(), s4.as_mut_ptr(), pixels, bgrx_to_bgra_word) };
            assert_eq!(s4, exp_bgrx, "scalar bgrx pixels={pixels}");
            unsafe { map_4bpp_scalar(src4.as_ptr(), s4.as_mut_ptr(), pixels, xbgr_to_bgra_word) };
            assert_eq!(s4, exp_xbgr, "scalar xbgr pixels={pixels}");
            unsafe { map_4bpp_scalar(src4.as_ptr(), s4.as_mut_ptr(), pixels, rgb_to_bgra_word) };
            assert_eq!(s4, exp_rgbx, "scalar rgbx pixels={pixels}");
            unsafe { rgb_to_bgra_scalar(src3.as_ptr(), s4.as_mut_ptr(), pixels) };
            assert_eq!(s4, exp_rgb, "scalar rgb->bgra pixels={pixels}");
            let mut bw = vec![0xaa; pixels * 4];
            bw[..src3.len()].copy_from_slice(&src3);
            unsafe { rgb_to_bgra_backward_scalar(bw.as_mut_ptr(), pixels) };
            assert_eq!(bw, exp_rgb, "scalar rgb->bgra backward pixels={pixels}");
            let mut s3 = vec![0xaa; pixels * 3];
            unsafe { pack_4to3_scalar(src4.as_ptr(), s3.as_mut_ptr(), pixels, bgra_to_bgr_word) };
            assert_eq!(s3, exp_bgr, "scalar drop_alpha pixels={pixels}");
            unsafe { pack_4to3_scalar(src4.as_ptr(), s3.as_mut_ptr(), pixels, bgra_to_rgb_word) };
            assert_eq!(s3, exp_rgb3, "scalar bgra_to_rgb pixels={pixels}");
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn x86_backends_match_reference_for_0_to_260_pixels() {
        let has_ssse3 = std::arch::is_x86_feature_detected!("ssse3");
        let has_avx2 = std::arch::is_x86_feature_detected!("avx2");
        for pixels in 0..=260 {
            let src4 = pattern(pixels * 4, 71);
            let src3 = pattern(pixels * 3, 29);
            let exp_bgrx = ref_bgrx_to_bgra(&src4);
            let exp_xbgr = ref_xbgr_to_bgra(&src4);
            let exp_rgbx = ref_rgbx_to_bgra(&src4);
            let exp_rgb = ref_rgb_to_bgra(&src3);
            let exp_bgr = ref_drop_alpha(&src4);
            let exp_rgb3 = ref_bgra_to_rgb(&src4);

            // SSE2 is baseline on x86_64.
            let mut out = vec![0x55; pixels * 4];
            unsafe { x86::bgrx_to_bgra_sse2(src4.as_ptr(), out.as_mut_ptr(), pixels) };
            assert_eq!(out, exp_bgrx, "sse2 bgrx pixels={pixels}");
            unsafe { x86::xbgr_to_bgra_sse2(src4.as_ptr(), out.as_mut_ptr(), pixels) };
            assert_eq!(out, exp_xbgr, "sse2 xbgr pixels={pixels}");

            if has_ssse3 {
                let mut out4 = vec![0x55; pixels * 4];
                let mut out3 = vec![0x55; pixels * 3];
                unsafe { x86::rgbx_to_bgra_ssse3(src4.as_ptr(), out4.as_mut_ptr(), pixels) };
                assert_eq!(out4, exp_rgbx, "ssse3 rgbx pixels={pixels}");
                unsafe { x86::rgb_to_bgra_ssse3(src3.as_ptr(), out4.as_mut_ptr(), pixels) };
                assert_eq!(out4, exp_rgb, "ssse3 rgb->bgra pixels={pixels}");
                let mut bw = vec![0x55; pixels * 4];
                bw[..src3.len()].copy_from_slice(&src3);
                unsafe { x86::rgb_to_bgra_backward_ssse3(bw.as_mut_ptr(), pixels) };
                assert_eq!(bw, exp_rgb, "ssse3 rgb->bgra backward pixels={pixels}");
                unsafe { x86::drop_alpha_ssse3(src4.as_ptr(), out3.as_mut_ptr(), pixels) };
                assert_eq!(out3, exp_bgr, "ssse3 drop_alpha pixels={pixels}");
                unsafe { x86::bgra_to_rgb_ssse3(src4.as_ptr(), out3.as_mut_ptr(), pixels) };
                assert_eq!(out3, exp_rgb3, "ssse3 bgra_to_rgb pixels={pixels}");
            }

            if has_avx2 {
                let mut out4 = vec![0x55; pixels * 4];
                let mut out3 = vec![0x55; pixels * 3];
                unsafe { x86::bgrx_to_bgra_avx2(src4.as_ptr(), out4.as_mut_ptr(), pixels) };
                assert_eq!(out4, exp_bgrx, "avx2 bgrx pixels={pixels}");
                unsafe { x86::xbgr_to_bgra_avx2(src4.as_ptr(), out4.as_mut_ptr(), pixels) };
                assert_eq!(out4, exp_xbgr, "avx2 xbgr pixels={pixels}");
                unsafe { x86::rgbx_to_bgra_avx2(src4.as_ptr(), out4.as_mut_ptr(), pixels) };
                assert_eq!(out4, exp_rgbx, "avx2 rgbx pixels={pixels}");
                unsafe { x86::rgb_to_bgra_avx2(src3.as_ptr(), out4.as_mut_ptr(), pixels) };
                assert_eq!(out4, exp_rgb, "avx2 rgb->bgra pixels={pixels}");
                let mut bw = vec![0x55; pixels * 4];
                bw[..src3.len()].copy_from_slice(&src3);
                unsafe { x86::rgb_to_bgra_backward_avx2(bw.as_mut_ptr(), pixels) };
                assert_eq!(bw, exp_rgb, "avx2 rgb->bgra backward pixels={pixels}");
                unsafe { x86::drop_alpha_avx2(src4.as_ptr(), out3.as_mut_ptr(), pixels) };
                assert_eq!(out3, exp_bgr, "avx2 drop_alpha pixels={pixels}");
                unsafe { x86::bgra_to_rgb_avx2(src4.as_ptr(), out3.as_mut_ptr(), pixels) };
                assert_eq!(out3, exp_rgb3, "avx2 bgra_to_rgb pixels={pixels}");

                // In-place checks for AVX2 32-px packing kernels.
                let mut ip = src4.clone();
                unsafe { x86::drop_alpha_avx2(ip.as_ptr(), ip.as_mut_ptr(), pixels) };
                assert_eq!(
                    &ip[..pixels * 3],
                    exp_bgr,
                    "avx2 drop_alpha in-place pixels={pixels}"
                );
                let mut ip = src4.clone();
                unsafe { x86::bgra_to_rgb_avx2(ip.as_ptr(), ip.as_mut_ptr(), pixels) };
                assert_eq!(
                    &ip[..pixels * 3],
                    exp_rgb3,
                    "avx2 bgra_to_rgb in-place pixels={pixels}"
                );
            }
        }
    }

    #[test]
    fn unaligned_offsets_match_reference() {
        for pixels in [0usize, 1, 15, 16, 17, 31, 32, 33, 48, 63, 64, 65, 97] {
            let src4 = pattern(pixels * 4, 43);
            let src3 = pattern(pixels * 3, 61);
            let exp_bgrx = ref_bgrx_to_bgra(&src4);
            let exp_xbgr = ref_xbgr_to_bgra(&src4);
            let exp_rgbx = ref_rgbx_to_bgra(&src4);
            let exp_rgb = ref_rgb_to_bgra(&src3);
            let exp_bgr = ref_drop_alpha(&src4);
            let exp_rgb3 = ref_bgra_to_rgb(&src4);

            for off in [1usize, 3, 7, 13, 16, 19, 31] {
                let mut s4_buf = vec![0xee; pixels * 4 + 64];
                let mut s3_buf = vec![0xee; pixels * 3 + 64];
                let mut d4_buf = vec![0x77; pixels * 4 + 64];
                let mut d3_buf = vec![0x77; pixels * 3 + 64];
                s4_buf[off..off + src4.len()].copy_from_slice(&src4);
                s3_buf[off..off + src3.len()].copy_from_slice(&src3);

                let s4 = &s4_buf[off..off + src4.len()];
                let s3 = &s3_buf[off..off + src3.len()];
                let d4 = &mut d4_buf[off..off + src4.len()];
                let d3 = &mut d3_buf[off..off + pixels * 3];

                unsafe { bgrx_to_bgra(s4.as_ptr(), d4.as_mut_ptr(), pixels) };
                assert_eq!(d4, exp_bgrx, "unaligned bgrx p={pixels} off={off}");
                unsafe { xbgr_to_bgra(s4.as_ptr(), d4.as_mut_ptr(), pixels) };
                assert_eq!(d4, exp_xbgr, "unaligned xbgr p={pixels} off={off}");
                unsafe { rgbx_to_bgra(s4.as_ptr(), d4.as_mut_ptr(), pixels) };
                assert_eq!(d4, exp_rgbx, "unaligned rgbx p={pixels} off={off}");
                unsafe { rgb_to_bgra(s3.as_ptr(), d4.as_mut_ptr(), pixels) };
                assert_eq!(d4, exp_rgb, "unaligned rgb->bgra p={pixels} off={off}");
                unsafe { drop_alpha(s4.as_ptr(), d3.as_mut_ptr(), pixels) };
                assert_eq!(d3, exp_bgr, "unaligned drop_alpha p={pixels} off={off}");
                unsafe { bgra_to_rgb(s4.as_ptr(), d3.as_mut_ptr(), pixels) };
                assert_eq!(d3, exp_rgb3, "unaligned bgra_to_rgb p={pixels} off={off}");

                let mut bw_buf = vec![0x77; pixels * 4 + 64];
                bw_buf[off..off + src3.len()].copy_from_slice(&src3);
                let bw = &mut bw_buf[off..off + pixels * 4];
                unsafe { rgb_to_bgra_backward(bw.as_mut_ptr(), pixels) };
                assert_eq!(bw, exp_rgb, "unaligned rgb->bgra bw p={pixels} off={off}");
            }
        }
    }
}
