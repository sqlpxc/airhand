//! Synchronous VideoToolbox decode. A frame owns its pixel buffer independently
//! of the decoder, so reconfiguration never waits for the presentation thread.
mod image;
mod sample;
#[cfg(test)]
mod tests;

use std::ffi::c_void;
use std::mem::MaybeUninit;
use std::ptr::{self, NonNull};

use crate::{Frame, Pixels};
use airhand_proto::session::Codec;
use anyhow::{Context, Result, ensure};
pub(crate) use image::GpuFrame;

#[repr(C)]
struct Parameter {
    ptr: *const u8,
    len: usize,
}

unsafe extern "C" {
    fn ah_player_vt_supported(codec: u32) -> bool;
    fn ah_player_vt_create(
        codec: u32,
        width: u32,
        height: u32,
        gpu: bool,
        parameters: *const Parameter,
        out: *mut *mut c_void,
    ) -> i32;
    fn ah_player_vt_decode(
        session: *mut c_void,
        data: *const u8,
        len: usize,
        pts_us: i64,
        image: *mut GpuFrame,
    ) -> i32;
    fn ah_player_vt_close(session: *mut c_void);
}

fn fourcc(codec: Codec) -> Option<u32> {
    Some(u32::from_be_bytes(*match codec {
        Codec::H264 => b"avc1",
        Codec::H265 => b"hvc1",
        Codec::AV1 => b"av01",
        _ => return None,
    }))
}

pub(crate) fn supported(codec: Codec) -> bool {
    // SAFETY: Capability query only. Profile and resolution are checked on open.
    fourcc(codec).is_some_and(|code| unsafe { ah_player_vt_supported(code) })
}

struct Session(NonNull<c_void>);

#[derive(Debug)]
struct SessionError(i32);

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "VideoToolbox configuration failed: {}", self.0)
    }
}

impl std::error::Error for SessionError {}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: The session is exclusively owned and all decode calls are synchronous.
        unsafe { ah_player_vt_close(self.0.as_ptr()) }
    }
}

pub(crate) struct Decoder {
    codec: Codec,
    width: u32,
    height: u32,
    gpu: bool,
    parameters: [Vec<u8>; 3],
    session: Option<Session>,
}

impl Decoder {
    pub(crate) fn new(codec: Codec, width: u16, height: u16, gpu: bool) -> Result<Self> {
        let (width, height) = (u32::from(width), u32::from(height));
        ensure!(crate::valid_size(width, height), "invalid video dimensions");
        ensure!(supported(codec), "no {codec:?} hardware decoder");
        Ok(Self {
            codec,
            width,
            height,
            gpu,
            parameters: Default::default(),
            session: None,
        })
    }

    fn open(&self) -> Result<Session> {
        let code = fourcc(self.codec).context("unsupported VT codec")?;
        let parameters = self.parameters.each_ref().map(|p| Parameter {
            ptr: p.as_ptr(),
            len: p.len(),
        });
        let mut raw = ptr::null_mut();
        // SAFETY: CoreMedia copies the parameters during creation. Only a successful creation
        // transfers ownership of a non-null session to us.
        let status = unsafe {
            ah_player_vt_create(
                code,
                self.width,
                self.height,
                self.gpu,
                parameters.as_ptr(),
                &mut raw,
            )
        };
        ensure!(status == 0, SessionError(status));
        Ok(Session(NonNull::new(raw).context("missing VT session")?))
    }

    pub(crate) fn decode(&mut self, data: &[u8], pts_us: u64) -> Result<Option<Frame>> {
        let sample = sample::parse(self.codec, data, (self.width, self.height))
            .context("invalid video access unit")?;
        for (saved, new) in self.parameters.iter_mut().zip(sample.parameters) {
            if !new.is_empty() && *saved != new {
                *saved = new;
                self.session = None;
            }
        }
        if !sample.has_picture {
            return Ok(None);
        }
        let pts = i64::try_from(pts_us).context("invalid video PTS")?;
        if self.session.is_none() {
            self.session = Some(self.open()?);
        }
        let session = self.session.as_ref().context("missing VT session")?;
        let mut image = MaybeUninit::uninit();
        // SAFETY: The bridge copies the compressed sample and writes to image only
        // during this call. Neither Rust allocation escapes to VideoToolbox.
        let status = unsafe {
            ah_player_vt_decode(
                session.0.as_ptr(),
                sample.bytes.as_ptr(),
                sample.bytes.len(),
                pts,
                image.as_mut_ptr(),
            )
        };
        ensure!(status == 0, "VideoToolbox decode failed: {status}");
        // SAFETY: Success returns a fully initialized, validated NV12 buffer at +1.
        let image = unsafe { image.assume_init() };
        let frame = if self.gpu {
            Frame {
                width: self.width,
                height: self.height,
                ticket: None,
                pixels: Pixels::Gpu(image),
            }
        } else {
            Frame::rgba(self.width, self.height, image.into_rgba()?)
        };
        Ok(Some(frame))
    }
}
