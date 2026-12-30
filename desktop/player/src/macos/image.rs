//! The sole CPU readback path. Metal borrows the whole GpuFrame instead.

use std::borrow::Cow;
use std::ffi::c_void;
use std::ptr::NonNull;

use anyhow::{Result, ensure};
use yuvutils_rs::{YuvBiPlanarImage, YuvConversionMode, YuvRange, YuvStandardMatrix};

unsafe extern "C" {
    fn CFRetain(object: *const c_void) -> *const c_void;
    fn CFRelease(object: *const c_void);
    fn CVPixelBufferLockBaseAddress(buffer: *mut c_void, flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(buffer: *mut c_void, flags: u64) -> i32;
    fn CVPixelBufferGetBaseAddressOfPlane(buffer: *mut c_void, plane: usize) -> *const u8;
    fn CVPixelBufferGetBytesPerRowOfPlane(buffer: *mut c_void, plane: usize) -> usize;
}

const READ_ONLY: u64 = 1; // kCVPixelBufferLock_ReadOnly

/// AHPlayerImage (image.h), initialized only by a successful synchronous decode.
#[repr(C)]
pub(crate) struct GpuFrame {
    buffer: NonNull<c_void>,
    width: u32,
    height: u32,
    x: u32,
    y: u32,
    matrix: u32,
    full_range: u32,
}

// SAFETY: VT has finished writing. The retained CVPixelBuffer is only read,
// and CoreVideo reference counting is thread-safe. No decoder is shared.
unsafe impl Send for GpuFrame {}

impl Clone for GpuFrame {
    fn clone(&self) -> Self {
        // SAFETY: self owns a live, immutable CVPixelBuffer. Each clone
        // balances its own +1 in Drop, including a discarded preview.
        unsafe { CFRetain(self.buffer.as_ptr()) };
        Self { ..*self }
    }
}

impl Drop for GpuFrame {
    fn drop(&mut self) {
        // SAFETY: Consumes the single +1 from CVPixelBufferRetain in decoder.m.
        unsafe { CFRelease(self.buffer.as_ptr()) };
    }
}

impl GpuFrame {
    pub(crate) fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub(crate) fn overlay_colors(&self, overlay: crate::overlay::Overlay) -> Option<Vec<u8>> {
        self.sample(|pixel| overlay.sample(self.width, self.height, pixel))
    }

    pub(crate) fn sample<T>(
        &self,
        read: impl FnOnce(&dyn Fn(u32, u32) -> [u8; 3]) -> T,
    ) -> Option<T> {
        // SAFETY: a retained, immutable VT output; ReadLock balances the lock.
        if unsafe { CVPixelBufferLockBaseAddress(self.buffer.as_ptr(), READ_ONLY) } != 0 {
            return None;
        }
        let lock = ReadLock(self);
        let luma = lock.view(false).ok()?;
        let chroma = lock.view(true).ok()?;
        let (kr, kb) = match self.matrix {
            601 => (0.299_f32, 0.114_f32),
            2020 => (0.2627, 0.0593),
            _ => (0.2126, 0.0722),
        };
        let full = self.full_range != 0;
        Some(read(&|x, y| {
            let (x, y) = (x as usize, y as usize);
            let luminance = luma.row(y)[x] as f32;
            let uv = chroma.row(y / 2);
            let y = if full {
                luminance
            } else {
                (luminance - 16.) * 255. / 219.
            };
            let scale = if full { 1. } else { 255. / 224. };
            let r = (uv[x | 1] as f32 - 128.) * scale * 2. * (1. - kr);
            let b = (uv[x & !1] as f32 - 128.) * scale * 2. * (1. - kb);
            [y + r, y - (kr * r + kb * b) / (1. - kr - kb), y + b].map(|v| v as u8)
        }))
    }

    pub(crate) fn into_rgba(self) -> Result<Vec<u8>> {
        // SAFETY: The retained buffer is immutable and we pair the lock with ReadLock.
        let status = unsafe { CVPixelBufferLockBaseAddress(self.buffer.as_ptr(), READ_ONLY) };
        ensure!(status == 0, "locking NV12 frame failed: {status}");
        let lock = ReadLock(&self);
        let (width, height) = self.size();
        let image = YuvBiPlanarImage {
            y_plane: &lock.plane(false)?,
            y_stride: width,
            uv_plane: &lock.plane(true)?,
            uv_stride: width.next_multiple_of(2),
            width,
            height,
        };
        let range = if self.full_range != 0 {
            YuvRange::Full
        } else {
            YuvRange::Limited
        };
        let matrix = match self.matrix {
            601 => YuvStandardMatrix::Bt601,
            2020 => YuvStandardMatrix::Bt2020,
            _ => YuvStandardMatrix::Bt709,
        };
        let mut rgba = vec![0; (width * height * 4) as usize];
        yuvutils_rs::yuv_nv12_to_rgba(
            &image,
            &mut rgba,
            width * 4,
            range,
            matrix,
            YuvConversionMode::Balanced,
        )?;
        Ok(rgba)
    }
}

struct ReadLock<'a>(&'a GpuFrame);

impl Drop for ReadLock<'_> {
    fn drop(&mut self) {
        // SAFETY: All plane borrows have ended, the frame is still alive.
        unsafe { CVPixelBufferUnlockBaseAddress(self.0.buffer.as_ptr(), READ_ONLY) };
    }
}

struct Plane<'a> {
    _lock: &'a ReadLock<'a>,
    start: *const u8,
    stride: usize,
    width: usize,
    height: usize,
}

impl Plane<'_> {
    fn row(&self, row: usize) -> &[u8] {
        assert!(row < self.height);
        // SAFETY: view() validates the row pitch and crop. Borrow only
        // visible bytes, never row padding, while the buffer is locked.
        unsafe { std::slice::from_raw_parts(self.start.add(row * self.stride), self.width) }
    }
}

impl ReadLock<'_> {
    fn view(&self, chroma: bool) -> Result<Plane<'_>> {
        let frame = self.0;
        let buffer = frame.buffer.as_ptr();
        let index = usize::from(chroma);
        // SAFETY: decoder.m validated both planes and their dimensions before
        // handing the buffer to Rust. The read lock keeps both addresses stable.
        let (base, stride) = unsafe {
            (
                CVPixelBufferGetBaseAddressOfPlane(buffer, index),
                CVPixelBufferGetBytesPerRowOfPlane(buffer, index),
            )
        };
        let (width, height) = if chroma {
            (frame.width.next_multiple_of(2), frame.height.div_ceil(2))
        } else {
            frame.size()
        };
        let (x, y) = (frame.x as usize, (frame.y >> index) as usize);
        let (width, height) = (width as usize, height as usize);
        ensure!(
            !base.is_null() && stride >= x + width && stride <= isize::MAX as usize / (y + height),
            "invalid NV12 plane {index}"
        );
        // SAFETY: the validated aperture starts on a chroma boundary.
        Ok(Plane {
            _lock: self,
            start: unsafe { base.add(y * stride + x) },
            stride,
            width,
            height,
        })
    }

    fn plane(&self, chroma: bool) -> Result<Cow<'_, [u8]>> {
        let view = self.view(chroma)?;
        if view.stride == view.width {
            // SAFETY: contiguous visible rows, borrowed for the lock lifetime.
            return Ok(Cow::Borrowed(unsafe {
                std::slice::from_raw_parts(view.start, view.width * view.height)
            }));
        }
        // Only full YUV conversion requires a packed copy, not toolbar sampling.
        let mut packed = Vec::with_capacity(view.width * view.height);
        for row in 0..view.height {
            packed.extend_from_slice(view.row(row));
        }
        Ok(Cow::Owned(packed))
    }
}
