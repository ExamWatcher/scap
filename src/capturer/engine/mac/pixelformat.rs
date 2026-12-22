use std::time::SystemTime;

use cidre::{cm, cv};

use crate::frame::{
    BGRAFrame, BGRFrame, RGBFrame, YUVFrame, bgra_to_rgb_into, crop_rows_into, drop_alpha_into,
};

/// One plane of a *locked* `cv::ImageBuf`.
///
/// Holding a `Plane` is the capability "the buffer is locked for at least my
/// lifetime": the only safe constructors are [`with_plane0`] and
/// [`Plane::sibling`], and the callbacks they serve are bounded by `R: 'static`,
/// so the borrowed bytes cannot outlive the unlock.
struct Plane<'a> {
    buf: &'a cv::ImageBuf,
    bytes: &'a [u8],
    /// Pixels from `CVPixelBufferGetWidth`, *not* `stride / 4`: CV pads rows, so
    /// a 4K surface can be wider in bytes than in pixels.
    width: usize,
    height: usize,
    stride: usize,
    /// Rows the OS claims this plane has — `height / 2` for an NV12 chroma
    /// plane, hence checked separately from `height`.
    rows: usize,
}

impl<'a> Plane<'a> {
    /// # Safety
    /// `buf` must be locked via `CVPixelBufferLockBaseAddress` for all of `'a`.
    unsafe fn of(buf: &'a cv::ImageBuf, index: usize) -> Option<Self> {
        // CoreVideo reports zero planes for non-planar formats (32BGRA), where
        // plane 0 *is* the whole buffer; only higher indices need the count check.
        if index > 0 && buf.plane_count() <= index {
            return None;
        }

        let stride = buf.plane_bytes_per_row(index);
        let rows = buf.plane_height(index);
        if stride == 0 || rows == 0 {
            return None;
        }

        // Length is OS data: a wrapped multiply would hand a wild slice to the
        // converters, so refuse the frame instead of trusting it.
        let len = stride.checked_mul(rows)?;
        let base = buf.plane_base_address(index);
        if base.is_null() {
            return None;
        }

        Some(Self {
            buf,
            // Safety: locked by the caller, `len` bytes derived from the same
            // buffer's own geometry, non-null, and the slice is tied to `'a`.
            bytes: unsafe { std::slice::from_raw_parts(base, len) },
            width: buf.width(),
            height: buf.height(),
            stride,
            rows,
        })
    }

    /// Another plane of the same locked buffer (e.g. 1 for NV12 chroma).
    fn sibling(&self, index: usize) -> Option<Plane<'a>> {
        // Safety: `self` proves the buffer is locked for `'a`.
        unsafe { Plane::of(self.buf, index) }
    }

    /// True when this plane spans the whole frame, which every format we publish
    /// requires (a short plane would leave the output buffer half written).
    fn covers_frame(&self) -> bool {
        self.height > 0 && self.rows >= self.height
    }

    /// Row `index` truncated to its first `row_len` bytes, i.e. with row padding
    /// stripped; `None` when the row falls outside the OS-reported plane.
    fn row(&self, index: usize, row_len: usize) -> Option<&'a [u8]> {
        // Copy the plane slice out first so the returned row borrows the plane
        // (still locked) rather than `self`.
        let bytes: &'a [u8] = self.bytes;
        if row_len > self.stride {
            return None;
        }
        let begin = index.checked_mul(self.stride)?;
        bytes.get(begin..begin.checked_add(row_len)?)
    }
}

/// RAII wrapper for the `CVPixelBufferLockBaseAddress` / `UnlockBaseAddress`
/// pair: the unlock exists only in `Drop`, so *every* early `None` in a
/// converter releases the lock exactly once (previously the `width == 0` early
/// return leaked it and the surface stayed pinned for the buffer's lifetime).
struct BaseAddrLock<'a> {
    buf: &'a mut cv::ImageBuf,
}

impl<'a> BaseAddrLock<'a> {
    fn new(buf: &'a mut cv::ImageBuf) -> Option<Self> {
        let flags = cv::pixel_buffer::LockFlags::DEFAULT;
        // `.result()` instead of `.unwrap()`: a buffer that cannot be locked is a
        // frame to drop, not a reason to panic the capture callback.
        unsafe { buf.lock_base_addr(flags) }.result().ok()?;
        Some(Self { buf })
    }

    fn buf(&self) -> &cv::ImageBuf {
        self.buf
    }
}

impl Drop for BaseAddrLock<'_> {
    fn drop(&mut self) {
        // Never panic out of a drop (it can run during unwinding); a failed
        // unlock after a successful lock is not actionable anyway.
        let _ = unsafe {
            self.buf
                .unlock_lock_base_addr(cv::pixel_buffer::LockFlags::DEFAULT)
        }
        .result();
    }
}

/// The one place that locks, validates plane 0 and unlocks again: `f` sees the
/// plane only while the buffer is locked, and the lock is released after it
/// returns — including on every `None` path.
///
/// `R: 'static` is load-bearing: it forbids `f` from returning anything that
/// borrows the locked bytes, which is what makes `Plane` sound.
fn with_plane0<R: 'static>(
    sample_buffer: &mut cm::SampleBuf,
    f: impl FnOnce(Plane<'_>) -> Option<R>,
) -> Option<R> {
    // `image_buf_mut` is None for sample buffers without an image buffer (audio
    // or malformed video): a droppable frame rather than a panic.
    let image_buffer = sample_buffer.image_buf_mut()?;
    let lock = BaseAddrLock::new(image_buffer)?;
    // Safety: the guard holds the base-address lock for the rest of this call.
    let plane = unsafe { Plane::of(lock.buf(), 0) }?;
    if !plane.covers_frame() {
        return None;
    }
    f(plane)
    // `lock` drops here, after the last use of any borrow of its buffer.
}

pub unsafe fn create_yuv_frame(
    sample_buffer: &mut cm::SampleBuf,
    display_time: SystemTime,
) -> Option<YUVFrame> {
    with_plane0(sample_buffer, |luminance| {
        // ScreenCaptureKit hands us `cv::PixelFormat::_420V` (NV12) for the YUV
        // path: plane 0 is 8-bit luma, plane 1 the interleaved CbCr pair. The
        // chroma bytes used to be read from plane 0, i.e. a second copy of luma.
        let chrominance = luminance.sibling(1)?;

        Some(YUVFrame {
            display_time,
            width: i32::try_from(luminance.width).ok()?,
            height: i32::try_from(luminance.height).ok()?,
            luminance_bytes: luminance.bytes.to_vec(),
            luminance_stride: i32::try_from(luminance.stride).ok()?,
            chrominance_bytes: chrominance.bytes.to_vec(),
            chrominance_stride: i32::try_from(chrominance.stride).ok()?,
        })
    })
}

pub unsafe fn create_bgr_frame(
    sample_buffer: &mut cm::SampleBuf,
    display_time: SystemTime,
) -> Option<BGRFrame> {
    with_plane0(sample_buffer, |plane| {
        let width = i32::try_from(plane.width).ok()?;
        let height = i32::try_from(plane.height).ok()?;
        let row_len = plane.width.checked_mul(4)?;
        let plane_len = row_len.checked_mul(plane.height)?;
        let needed = plane.width.checked_mul(plane.height)?.checked_mul(3)?;

        // One allocation for the result: crop the row padding and drop alpha
        // straight into it (was: full plane copy, cropped copy, alpha pass — three
        // ~33 MB buffers for one 4K frame).
        let mut data = Vec::with_capacity(needed);
        if plane.stride == row_len {
            // Tightly packed: convert the whole plane in one call.
            drop_alpha_into(plane.bytes.get(..plane_len)?, &mut data);
        } else {
            for i in 0..plane.height {
                // `row` is bounds-checked against the OS-reported plane length.
                drop_alpha_into(plane.row(i, row_len)?, &mut data);
            }
        }

        // A short conversion means a malformed buffer; publishing it would
        // desynchronise every consumer, so drop the frame.
        if data.len() != needed {
            return None;
        }

        Some(BGRFrame {
            display_time,
            width,
            height,
            data,
        })
    })
}

pub unsafe fn create_bgra_frame(
    sample_buffer: &mut cm::SampleBuf,
    display_time: SystemTime,
) -> Option<BGRAFrame> {
    with_plane0(sample_buffer, |plane| {
        let width = i32::try_from(plane.width).ok()?;
        let height = i32::try_from(plane.height).ok()?;
        let row_len = plane.width.checked_mul(4)?;
        let needed = row_len.checked_mul(plane.height)?;

        // Preallocated: an empty `Vec` grown per row reallocates and copies the
        // whole frame O(log rows) times — ~33 MB of extra memcpy at 4K.
        let mut data = Vec::with_capacity(needed);

        if plane.stride == row_len {
            // Tightly packed (the usual case): the plane already has the layout we
            // publish, so one memcpy of the frame beats `height` row copies.
            data.extend_from_slice(plane.bytes.get(..needed)?);
        } else {
            // Padded rows: strip the padding into the same allocation.
            // `crop_rows_into` requires exactly `height` rows, so hand it the first
            // `height` rows even if the OS reports a taller plane.
            let src_len = plane.stride.checked_mul(plane.height)?;
            crop_rows_into(
                plane.bytes.get(..src_len)?,
                plane.stride / 4,
                plane.width,
                plane.height,
                &mut data,
            );
        }

        // `crop_rows_into` leaves `data` untouched when the plane is not the layout
        // it describes, and never invents columns: anything but a full frame is a
        // malformed buffer, and publishing it would desynchronise every consumer.
        if data.len() != needed {
            return None;
        }

        Some(BGRAFrame {
            display_time,
            width,
            height,
            data,
        })
    })
}

pub unsafe fn create_rgb_frame(
    sample_buffer: &mut cm::SampleBuf,
    display_time: SystemTime,
) -> Option<RGBFrame> {
    with_plane0(sample_buffer, |plane| {
        let width = i32::try_from(plane.width).ok()?;
        let height = i32::try_from(plane.height).ok()?;
        let row_len = plane.width.checked_mul(4)?;
        let plane_len = row_len.checked_mul(plane.height)?;
        let needed = plane.width.checked_mul(plane.height)?.checked_mul(3)?;

        // One allocation, one pass: crop the row padding and swap R/B straight into
        // the output instead of materialising the cropped BGRA plane first.
        let mut data = Vec::with_capacity(needed);
        if plane.stride == row_len {
            bgra_to_rgb_into(plane.bytes.get(..plane_len)?, &mut data);
        } else {
            for i in 0..plane.height {
                bgra_to_rgb_into(plane.row(i, row_len)?, &mut data);
            }
        }

        if data.len() != needed {
            return None;
        }

        Some(RGBFrame {
            display_time,
            width,
            height,
            data,
        })
    })
}
