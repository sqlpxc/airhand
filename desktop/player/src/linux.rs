//! A live, one-picture-at-a-time GStreamer pipeline. On X11 try a strict GL
//! path first. Wayland can request linear NV12 DMA-BUF. Keep system memory
//! as a separate retry, never an implicit upload.
#![deny(unsafe_code)]

pub mod x11;

use std::time::{Duration, Instant};

use crate::{Frame, Pixels};
use airhand_proto::session::Codec;
use anyhow::{Context, Result, bail, ensure};
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app::{AppSink, AppSrc};
use gstreamer_video::{
    VideoColorMatrix, VideoColorRange, VideoCropMeta, VideoFormat, VideoFrameExt, VideoFrameRef,
    VideoInfo,
};
use yuvutils_rs::{
    YuvBiPlanarImage, YuvConversionMode, YuvPlanarImage, YuvRange, YuvStandardMatrix,
};

#[derive(Clone, Copy)]
struct Format {
    codec: Codec,
    mime: &'static str,
    parser: &'static str,
}

impl Format {
    fn new(codec: Codec) -> Result<Self> {
        let (mime, parser) = match codec {
            Codec::H264 => ("video/x-h264", "h264parse"),
            Codec::H265 => ("video/x-h265", "h265parse"),
            Codec::AV1 => ("video/x-av1", "av1parse"),
            _ => bail!("unsupported GStreamer codec {codec:?}"),
        };
        Ok(Self {
            codec,
            mime,
            parser,
        })
    }

    fn input_caps(self) -> gst::Caps {
        let (stream, alignment) = match self.codec {
            Codec::AV1 => ("obu-stream", "tu"),
            _ => ("byte-stream", "au"),
        };
        gst::Caps::builder(self.mime)
            .field("stream-format", stream)
            .field("alignment", alignment)
            .build()
    }

    fn coded_caps(self, width: u32, height: u32) -> gst::Caps {
        // Bound the parsed dimensions before allocating decoder surfaces. Do
        // not force TU alignment here: nvav1dec requires frame, av1dec TU.
        let padded = |n: u32| gst::IntRange::new(n as i32, n as i32 + 64);
        let caps = gst::Caps::builder(self.mime)
            .field("parsed", true)
            .field("width", padded(width))
            .field("height", padded(height));
        match self.codec {
            Codec::AV1 => caps.field("profile", "main").build(),
            _ => caps.field("alignment", "au").build(),
        }
    }
}

// A registry entry alone doesn't establish support: a driver can fail at
// negotiation, or a decoder can buffer the only frame of a static desktop.
pub(crate) fn supported(codec: Codec) -> bool {
    let key = match codec {
        Codec::H264 => H264_KEY,
        Codec::H265 => HEVC_KEY,
        Codec::AV1 => AV1_KEY,
        _ => return false,
    };
    // A tiny local probe shouldn't wait as long as a full-size first frame
    // when a plugin needs another picture to make progress.
    Decoder::new(codec, 320, 240, false)
        .and_then(|mut decoder| {
            decoder.picture(key, gst::ClockTime::ZERO, Duration::from_millis(500))
        })
        .is_ok()
}

fn candidates(format: Format, width: u32, height: u32) -> Vec<gst::ElementFactory> {
    let coded = format.coded_caps(width, height);
    let raw = gst::Caps::builder("video/x-raw").build();
    let hardware = |f: &gst::ElementFactory| f.has_type(gst::ElementFactoryType::HARDWARE);
    // Preserve GStreamer rank within each group, including per-device
    // variants. The player already has a built-in software H.264 decoder.
    let mut factories: Vec<_> = gst::ElementFactory::factories_with_type(
        gst::ElementFactoryType::DECODER | gst::ElementFactoryType::MEDIA_VIDEO,
        gst::Rank::NONE,
    )
    .into_iter()
    .filter(|f| {
        (format.codec != Codec::H264 || hardware(f))
            && f.can_sink_any_caps(&coded)
            && f.can_src_any_caps(&raw)
    })
    .collect();
    factories.sort_by_key(|f| !hardware(f));
    factories
}

pub(crate) struct Decoder {
    live: Live,
    remaining: std::vec::IntoIter<(gst::ElementFactory, Output)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Output {
    Memory,
    Gl,
    Dma,
}

// No modifier suffix means DRM_FORMAT_MOD_LINEAR. Do not try to read a
// hardware-specific tiling layout as ordinary NV12 on fallback or mirrors.
fn dma_caps() -> gst::Caps {
    gst::Caps::builder("video/x-raw")
        .features(["memory:DMABuf"])
        .field("format", "DMA_DRM")
        .field("drm-format", "NV12")
        .build()
}

#[derive(Clone)]
pub(crate) struct DmaFrame {
    pub(crate) sample: gst::Sample,
    width: u32,
    height: u32,
}

impl DmaFrame {
    fn wrap(sample: gst::Sample, width: u32, height: u32) -> Result<Frame> {
        let caps = sample.caps().context("missing DMA-BUF caps")?;
        ensure!(
            caps.is_subset(&dma_caps()),
            "non-linear or unsupported DMA-BUF"
        );
        let buffer = sample.buffer_owned().context("missing DMA-BUF")?;
        let meta = buffer
            .meta::<gstreamer_video::VideoMeta>()
            .context("missing plane layout")?;
        ensure!(
            meta.format() == VideoFormat::Nv12
                && meta.n_planes() == 2
                && (meta.width(), meta.height()) == (width, height)
                && buffer.meta::<VideoCropMeta>().is_none()
                && !buffer.flags().contains(gst::BufferFlags::CORRUPTED),
            "invalid DMA-BUF picture"
        );
        // Preserve colorimetry and VideoMeta for an explicit fallback
        // readback. The sample retains every plane, without mapping them.
        let mut raw = caps.to_owned();
        let s = raw
            .make_mut()
            .structure_mut(0)
            .context("empty DMA-BUF caps")?;
        s.remove_field("drm-format");
        s.set("format", "NV12");
        let info = VideoInfo::from_caps(&raw)?;
        ensure!(
            (info.width(), info.height()) == (width, height),
            "DMA-BUF size mismatch"
        );
        let sample = gst::Sample::builder().caps(&raw).buffer(&buffer).build();
        let frame = Self {
            sample,
            width,
            height,
        };
        crate::wayland::planes(&frame)?;
        Ok(Frame {
            width,
            height,
            pixels: Pixels::Dma(frame),
            ticket: None,
        })
    }

    pub(crate) fn into_rgba(self) -> Result<Vec<u8>> {
        read_frame(&self.sample, self.width, self.height)?.into_rgba()
    }
}

fn gl_caps(format: &str) -> gst::Caps {
    gst::Caps::builder("video/x-raw")
        .features(["memory:GLMemory"])
        .field("format", format)
        .field("texture-target", "2D")
        .build()
}

/// The sample retains its texture, sync metadata and pool. Only explicit
/// readbacks map those pixels; no GL texture names escape GStreamer.
#[derive(Clone)]
pub(crate) struct GpuFrame {
    sample: gst::Sample,
    producer: gst::Element,
    width: u32,
    height: u32,
}

impl GpuFrame {
    pub(crate) fn overlay_colors(&self, overlay: crate::overlay::Overlay) -> Option<Vec<u8>> {
        let (width, height) = (self.width, self.height);
        with_frame(&self.sample, width, height, |frame, x, y| {
            ensure!(
                frame.format() == VideoFormat::Rgba,
                "expected RGBA GL output"
            );
            let (data, stride) = plane(frame, 0, frame.width() * 4)?;
            let end = (y + height - 1) * stride + (x + width) * 4;
            ensure!(end as usize <= data.len(), "short mapped GL frame");
            Ok(overlay.sample(width, height, |u, v| {
                let i = ((y + v) * stride + (x + u) * 4) as usize;
                [data[i], data[i + 1], data[i + 2]]
            }))
        })
        .ok()
    }

    pub(crate) fn into_rgba(self) -> Result<Vec<u8>> {
        read_frame(&self.sample, self.width, self.height)?.into_rgba()
    }

    fn wrap(
        sample: gst::Sample,
        producer: &gst::Element,
        width: u32,
        height: u32,
    ) -> Result<Frame> {
        let caps = sample.caps().context("missing GL caps")?;
        let info = VideoInfo::from_caps(caps)?;
        let buffer = sample.buffer().context("missing GL output")?;
        ensure!(
            caps.is_subset(&gl_caps("RGBA"))
                && buffer.n_memory() == 1
                && (buffer.peek_memory(0).is_type("GLMemory")
                    || buffer.peek_memory(0).is_type("GLMemoryPBO"))
                && !buffer.flags().contains(gst::BufferFlags::CORRUPTED),
            "invalid GL decoder texture"
        );
        if (info.width(), info.height()) != (width, height)
            || buffer.meta::<VideoCropMeta>().is_some()
        {
            return read_frame(&sample, width, height);
        }
        Ok(Frame {
            width,
            height,
            ticket: None,
            pixels: Pixels::Gpu(Self {
                sample,
                producer: producer.clone(),
                width,
                height,
            }),
        })
    }
}

impl Decoder {
    pub(crate) fn new(codec: Codec, width: u16, height: u16, gpu: bool) -> Result<Self> {
        let format = Format::new(codec)?;
        let (width, height) = (u32::from(width), u32::from(height));
        ensure!(crate::valid_size(width, height), "invalid video dimensions");
        gst::init().context("initializing GStreamer")?;
        let gl = gpu && x11::available();
        let mut choices = Vec::new();
        for factory in candidates(format, width, height) {
            if gl
                && factory.has_type(gst::ElementFactoryType::HARDWARE)
                && factory.can_src_any_caps(&gl_caps("NV12"))
            {
                choices.push((factory.clone(), Output::Gl));
            } else if gpu
                && !gl
                && std::env::var_os("WAYLAND_DISPLAY").is_some()
                && factory.has_type(gst::ElementFactoryType::HARDWARE)
                && factory.can_src_any_caps(&dma_caps())
            {
                choices.push((factory.clone(), Output::Dma));
            }
            // CUDA/GL interop may not be available even when the driver
            // advertises GLMemory. Retry that hardware decoder without GL.
            choices.push((factory, Output::Memory));
        }
        let mut remaining = choices.into_iter();
        let live = Live::open_next(&mut remaining, format, width, height)?;
        Ok(Self { live, remaining })
    }

    pub(crate) fn decode(&mut self, data: &[u8], pts_us: u64) -> Result<Option<Frame>> {
        ensure!(!data.is_empty(), "empty video access unit");
        ensure!(
            pts_us <= gst::ClockTime::MAX.useconds(),
            "invalid video PTS"
        );
        let pts = gst::ClockTime::from_useconds(pts_us);
        let timeout = Duration::from_millis(if self.live.started { 250 } else { 1500 });
        self.picture(data, pts, timeout).map(Some)
    }

    fn picture(&mut self, data: &[u8], pts: gst::ClockTime, timeout: Duration) -> Result<Frame> {
        loop {
            match self.live.decode(data, pts, timeout) {
                // PLAYING can succeed before any driver surfaces are allocated.
                // Replay only the initial keyframe, never an isolated delta.
                Err(e) if !self.live.started && self.remaining.len() > 0 => {
                    tracing::debug!("trying another GStreamer decoder: {e:#}");
                    self.live = Live::open_next(
                        &mut self.remaining,
                        self.live.format,
                        self.live.width,
                        self.live.height,
                    )?;
                }
                result => return result,
            }
        }
    }
}

struct Live {
    pipeline: gst::Pipeline,
    src: AppSrc,
    sink: AppSink,
    gl: Option<gst::Element>,
    dma: bool,
    format: Format,
    width: u32,
    height: u32,
    started: bool,
}

impl Live {
    fn open_next(
        factories: &mut impl Iterator<Item = (gst::ElementFactory, Output)>,
        format: Format,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        for (factory, path) in factories {
            match Self::open(&factory, format, width, height, path) {
                Ok(live) => {
                    tracing::debug!(factory = %factory.name(), ?path, "GStreamer video decoder");
                    return Ok(live);
                }
                Err(e) => tracing::debug!(factory = %factory.name(), "cannot open decoder: {e:#}"),
            }
        }
        bail!("no usable GStreamer {:?} decoder", format.codec)
    }

    fn open(
        factory: &gst::ElementFactory,
        format: Format,
        width: u32,
        height: u32,
        path: Output,
    ) -> Result<Self> {
        let src = AppSrc::builder()
            .caps(&format.input_caps())
            .format(gst::Format::Time)
            .is_live(true)
            .block(false)
            .max_buffers(1)
            .build();
        let parse = gst::ElementFactory::make(format.parser).build()?;
        let decode = factory.create().build()?;
        // Disable frame lookahead, not slice/tile parallelism. Property names
        // differ between NVDEC, libav and versions of dav1d.
        for (name, value) in [
            ("max-display-delay", "0"),
            ("thread-type", "slice"),
            ("max-frame-delay", "1"),
            ("n-frame-threads", "1"),
        ] {
            if let Some(spec) = decode.find_property(name)
                && spec.flags().contains(gst::glib::ParamFlags::WRITABLE)
                && !spec.flags().contains(gst::glib::ParamFlags::CONSTRUCT_ONLY)
                && let Ok(value) = gst::glib::Value::deserialize_with_pspec(value, &spec)
            {
                decode.set_property_from_value(name, &value);
            }
        }
        let gl = path == Output::Gl;
        let dma = path == Output::Dma;
        let (convert, output) = if dma {
            // No videoconvert or glupload on the export path.
            (gst::ElementFactory::make("identity").build()?, dma_caps())
        } else if gl {
            let convert = gst::ElementFactory::make("glcolorconvert").build()?;
            (convert, gl_caps("RGBA"))
        } else {
            // videoconvert passes native NV12/I420 through to convert_yuv.
            let convert = gst::ElementFactory::make("videoconvert").build()?;
            let output = gst::Caps::builder_full()
                .structure(
                    gst::Structure::builder("video/x-raw")
                        .field("format", gst::List::new(["NV12", "I420"]))
                        .build(),
                )
                .structure(
                    gst::Structure::builder("video/x-raw")
                        .field("format", "RGBA")
                        .field("colorimetry", "sRGB")
                        .build(),
                )
                .build();
            (convert, output)
        };
        let sink = AppSink::builder()
            .caps(&output)
            .sync(false)
            .async_(false)
            .enable_last_sample(false)
            .wait_on_eos(false)
            .max_buffers(1)
            .build();
        let pipeline = gst::Pipeline::new();
        pipeline.add_many([
            src.upcast_ref(),
            &parse,
            &decode,
            &convert,
            sink.upcast_ref(),
        ])?;
        src.link(&parse)?;
        parse.link_filtered(&decode, &format.coded_caps(width, height))?;
        if gl {
            decode.link_filtered(&convert, &gl_caps("NV12"))?;
        } else {
            decode.link(&convert)?;
        }
        convert.link(&sink)?;
        // Construct the guard before changing state so failures also go back to NULL.
        let decoder = Self {
            pipeline,
            src,
            sink,
            gl: gl.then_some(convert),
            dma,
            format,
            width,
            height,
            started: false,
        };
        decoder.pipeline.set_state(gst::State::Playing)?;
        Ok(decoder)
    }

    fn decode(&mut self, data: &[u8], pts: gst::ClockTime, timeout: Duration) -> Result<Frame> {
        let mut buffer = gst::Buffer::from_mut_slice(data.to_vec());
        let input = buffer.get_mut().context("shared GStreamer input")?;
        // Airhand has no B frames: one complete picture, in display order.
        input.set_pts(pts);
        input.set_dts(pts);
        input.set_flags(gst::BufferFlags::MARKER);
        self.src.push_buffer(buffer)?;

        // A static desktop may not send another AU. Do not leave the last frame queued
        // until the next input, or silently swallow negotiation/driver failures.
        let bus = self.pipeline.bus().context("missing GStreamer bus")?;
        let start = Instant::now();
        loop {
            let sample = self.sink.try_pull_sample(gst::ClockTime::from_mseconds(10));
            while let Some(msg) = bus.pop() {
                match msg.view() {
                    gst::MessageView::Error(e) => {
                        bail!("GStreamer: {} ({:?})", e.error(), e.debug())
                    }
                    gst::MessageView::Eos(_) => bail!("GStreamer decoder reached EOS"),
                    _ => (),
                }
            }
            if let Some(sample) = sample {
                let frame = match &self.gl {
                    Some(gl) => {
                        if !self.started {
                            x11::display(gl)?;
                        }
                        GpuFrame::wrap(sample, gl, self.width, self.height)?
                    }
                    None if self.dma => DmaFrame::wrap(sample, self.width, self.height)?,
                    None => read_frame(&sample, self.width, self.height)?,
                };
                self.started = true;
                return Ok(frame);
            }
            ensure!(
                start.elapsed() < timeout,
                "GStreamer {:?} decode timed out",
                self.format.codec
            );
        }
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

fn with_frame<T>(
    sample: &gst::Sample,
    width: u32,
    height: u32,
    read: impl FnOnce(&VideoFrameRef<&gst::BufferRef>, u32, u32) -> Result<T>,
) -> Result<T> {
    let info = VideoInfo::from_caps(sample.caps().context("missing GStreamer caps")?)?;
    let buffer = sample.buffer().context("missing GStreamer output")?;
    ensure!(
        !buffer.flags().contains(gst::BufferFlags::CORRUPTED),
        "corrupt GStreamer video output"
    );
    let frame = VideoFrameRef::from_buffer_ref_readable(buffer, &info)?;
    ensure!(
        matches!(
            frame.format(),
            VideoFormat::Rgba | VideoFormat::Nv12 | VideoFormat::I420
        ) && (width..=width + 64).contains(&frame.width())
            && (height..=height + 64).contains(&frame.height()),
        "unexpected GStreamer output format or dimensions"
    );
    // VideoMeta can override both the plane offset and stride from the caps. The
    // mapped plane starts at its actual offset; remove any remaining crop/padding.
    let (x, y, w, h) = buffer
        .meta::<VideoCropMeta>()
        .map(|meta| meta.rect())
        .unwrap_or((0, 0, frame.width(), frame.height()));
    ensure!(
        w >= width
            && h >= height
            && x.checked_add(w).is_some_and(|end| end <= frame.width())
            && y.checked_add(h).is_some_and(|end| end <= frame.height()),
        "invalid GStreamer crop"
    );
    read(&frame, x, y)
}

fn read_frame(sample: &gst::Sample, width: u32, height: u32) -> Result<Frame> {
    with_frame(sample, width, height, |frame, x, y| {
        let row_len = (width * 4) as usize;
        let rgba = if frame.format() == VideoFormat::Rgba {
            let (data, stride) = plane(frame, 0, frame.width() * 4)?;
            let mut rgba = Vec::with_capacity(row_len * height as usize);
            for row in y..y + height {
                let start = (row * stride + x * 4) as usize;
                rgba.extend_from_slice(&data[start..start + row_len]);
            }
            rgba
        } else {
            // Crop *after* conversion for odd origins and subsampled chroma. The
            // usual uncropped case needs no second RGBA buffer or row copies.
            let mut rgba = convert_yuv(frame)?;
            if x != 0 || y != 0 || frame.width() != width {
                for row in 0..height {
                    let start = (((row + y) * frame.width() + x) * 4) as usize;
                    rgba.copy_within(start..start + row_len, row as usize * row_len);
                }
            }
            rgba.truncate(row_len * height as usize);
            rgba
        };
        Ok(Frame::rgba(width, height, rgba))
    })
}

fn plane<'a>(
    frame: &'a VideoFrameRef<&gst::BufferRef>,
    index: u32,
    min_stride: u32,
) -> Result<(&'a [u8], u32)> {
    let stride = u32::try_from(frame.plane_stride()[index as usize])?;
    ensure!(
        stride >= min_stride && stride.checked_mul(frame.plane_height(index)).is_some(),
        "invalid GStreamer plane stride"
    );
    Ok((frame.plane_data(index)?, stride))
}

fn convert_yuv(frame: &VideoFrameRef<&gst::BufferRef>) -> Result<Vec<u8>> {
    let (width, height) = (frame.width(), frame.height());
    let color = frame.info().colorimetry();
    let range = match color.range() {
        VideoColorRange::Range0_255 => YuvRange::Full,
        _ => YuvRange::Limited,
    };
    let matrix = match color.matrix() {
        VideoColorMatrix::Bt601 => YuvStandardMatrix::Bt601,
        VideoColorMatrix::Bt2020 => YuvStandardMatrix::Bt2020,
        _ => YuvStandardMatrix::Bt709,
    };
    let (y_plane, y_stride) = plane(frame, 0, width)?;
    let mut rgba = vec![0; (width * height * 4) as usize];
    if frame.format() == VideoFormat::Nv12 {
        let uv_stride = width.next_multiple_of(2);
        let (uv, stride) = plane(frame, 1, uv_stride)?;
        // yuvutils-rs 0.8 accepts padded luma but requires packed NV12 chroma.
        let mut packed;
        let uv_plane = if stride == uv_stride {
            uv
        } else {
            packed = Vec::with_capacity((uv_stride * height.div_ceil(2)) as usize);
            for row in uv.chunks_exact(stride as usize) {
                packed.extend_from_slice(&row[..uv_stride as usize]);
            }
            &packed
        };
        let image = YuvBiPlanarImage {
            y_plane,
            y_stride,
            uv_plane,
            uv_stride,
            width,
            height,
        };
        let mode = YuvConversionMode::Balanced;
        yuvutils_rs::yuv_nv12_to_rgba(&image, &mut rgba, width * 4, range, matrix, mode)?;
    } else {
        let (u_plane, u_stride) = plane(frame, 1, width.div_ceil(2))?;
        let (v_plane, v_stride) = plane(frame, 2, width.div_ceil(2))?;
        let image = YuvPlanarImage {
            y_plane,
            y_stride,
            u_plane,
            u_stride,
            v_plane,
            v_stride,
            width,
            height,
        };
        yuvutils_rs::yuv420_to_rgba(&image, &mut rgba, width * 4, range, matrix)?;
    }
    Ok(rgba)
}

// Probe one 320x240 solid red keyframe per codec. Generated with libx264 and
// libx265 (zerolatency, no SEI) and libaom (realtime, lag-in-frames=0).
const H264_KEY: &[u8] = &[
    0, 0, 0, 1, 103, 100, 0, 13, 172, 178, 2, 131, 246, 2, 32, 0, 0, 3, 0, 32, 0, 0, 7, 145, 226,
    133, 73, 0, 0, 0, 1, 104, 235, 195, 203, 34, 192, 0, 0, 1, 101, 136, 132, 4, 191, 254, 232,
    201, 252, 203, 43, 47, 227, 212, 55, 179, 70, 41, 179, 73, 167, 28, 194, 61, 29, 48, 234, 245,
    28, 163, 228, 54, 140, 69, 229, 17, 12, 0, 6, 2, 40, 161, 35, 195, 108, 136, 139, 213, 59, 3,
    144, 0, 0, 34, 96, 255, 142, 45, 148, 201, 102, 241, 97, 36, 230, 113,
];
const HEVC_KEY: &[u8] = &[
    0, 0, 0, 1, 64, 1, 12, 1, 255, 255, 1, 96, 0, 0, 3, 0, 144, 0, 0, 3, 0, 0, 3, 0, 60, 186, 2,
    64, 0, 0, 0, 1, 66, 1, 1, 1, 96, 0, 0, 3, 0, 144, 0, 0, 3, 0, 0, 3, 0, 60, 160, 10, 8, 15, 22,
    91, 164, 164, 194, 240, 22, 128, 128, 0, 0, 3, 0, 128, 0, 0, 15, 4, 0, 0, 0, 1, 68, 1, 192,
    113, 129, 18, 0, 0, 1, 40, 1, 173, 224, 199, 167, 255, 134, 171, 255, 186, 226, 151, 117, 178,
    62, 240, 242, 62, 184, 71, 109, 64, 0, 0, 3, 0, 0, 3, 0, 0, 3, 0, 0, 3, 0, 0, 3, 0, 0, 199, 0,
    0, 3, 0, 50, 96,
];
const AV1_KEY: &[u8] = &[
    18, 0, 10, 11, 0, 0, 0, 4, 60, 255, 188, 218, 249, 0, 64, 50, 56, 16, 0, 132, 0, 2, 8, 32, 136,
    0, 0, 193, 180, 229, 193, 162, 80, 62, 200, 214, 93, 255, 167, 152, 94, 41, 47, 162, 55, 239,
    59, 54, 193, 162, 72, 175, 60, 55, 26, 201, 240, 171, 137, 187, 151, 122, 58, 142, 136, 46,
    160, 224, 63, 80, 7, 12, 224,
];

#[cfg(test)]
mod tests {
    use super::*;
    use gstreamer_video::{VideoFrameFlags, VideoMeta};

    #[test]
    fn reject_unnegotiated_profiles_and_invalid_sizes() {
        for codec in [Codec::AV1High, Codec::Riv, Codec::Unknown(99)] {
            assert!(!supported(codec));
            assert!(Decoder::new(codec, 320, 240, true).is_err());
        }
        assert!(Decoder::new(Codec::H265, 0, 240, false).is_err());
        assert!(Decoder::new(Codec::AV1, 8192, 8192, false).is_err());
    }

    #[test]
    fn wire_caps_distinguish_annex_b_and_av1_temporal_units() {
        gst::init().unwrap();
        for (codec, mime, stream, alignment) in [
            (Codec::H264, "video/x-h264", "byte-stream", "au"),
            (Codec::H265, "video/x-h265", "byte-stream", "au"),
            (Codec::AV1, "video/x-av1", "obu-stream", "tu"),
        ] {
            let caps = Format::new(codec).unwrap().input_caps();
            let input = caps.structure(0).unwrap();
            assert_eq!(input.name(), mime);
            assert_eq!(input.get::<&str>("stream-format").unwrap(), stream);
            assert_eq!(input.get::<&str>("alignment").unwrap(), alignment);
        }
    }

    #[test]
    fn decoder_order_preserves_hardware_preference_and_h264_fallback() {
        gst::init().unwrap();
        for codec in [Codec::H264, Codec::H265, Codec::AV1] {
            let mut software = false;
            for factory in candidates(Format::new(codec).unwrap(), 320, 240) {
                if factory.has_type(gst::ElementFactoryType::HARDWARE) {
                    assert!(!software);
                } else {
                    assert_ne!(codec, Codec::H264);
                    software = true;
                }
            }
        }
    }

    #[test]
    fn dma_negotiation_requires_linear_nv12_and_real_plane_fds() {
        gst::init().unwrap();
        let mut caps = dma_caps();
        let s = caps.make_mut().structure_mut(0).unwrap();
        s.set("width", 4i32);
        s.set("height", 4i32);
        let mut buffer = gst::Buffer::from_mut_slice(vec![0u8; 24]);
        VideoMeta::add_full(
            buffer.get_mut().unwrap(),
            VideoFrameFlags::empty(),
            VideoFormat::Nv12,
            4,
            4,
            &[0, 16],
            &[4, 4],
        )
        .unwrap();
        let sample = gst::Sample::builder().caps(&caps).buffer(&buffer).build();
        let error = DmaFrame::wrap(sample, 4, 4).err().unwrap();
        assert!(error.to_string().contains("not a DMA-BUF"), "{error:#}");
        for invalid in ["NV12:0x0100000000000002", "XR24"] {
            caps.make_mut()
                .structure_mut(0)
                .unwrap()
                .set("drm-format", invalid);
            let sample = gst::Sample::builder().caps(&caps).buffer(&buffer).build();
            let error = DmaFrame::wrap(sample, 4, 4).err().unwrap();
            assert!(error.to_string().contains("non-linear"), "{error:#}");
        }
    }

    #[test]
    fn rgba_respects_meta_stride_offset_and_crop() {
        gst::init().unwrap();
        let caps = VideoInfo::builder(VideoFormat::Rgba, 3, 2)
            .build()
            .unwrap()
            .to_caps()
            .unwrap();
        let mut buffer = gst::Buffer::from_mut_slice((0u8..40).collect::<Vec<_>>());
        let buf = buffer.get_mut().unwrap();
        VideoMeta::add_full(
            buf,
            VideoFrameFlags::empty(),
            VideoFormat::Rgba,
            3,
            2,
            &[8],
            &[16],
        )
        .unwrap();
        VideoCropMeta::add(buf, (1, 0, 2, 2));
        let sample = gst::Sample::builder().caps(&caps).buffer(&buffer).build();
        let frame = read_frame(&sample, 2, 2).unwrap();
        assert_eq!((frame.width, frame.height), (2, 2));
        assert_eq!(
            frame.into_rgba().unwrap(),
            (12..20).chain(28..36).collect::<Vec<_>>()
        );
        assert!(read_frame(&sample, 3, 2).is_err());
        assert!(read_frame(&sample, 2, 3).is_err());
    }

    #[test]
    fn native_yuv_respects_padded_planes_and_odd_crop_origins() {
        gst::init().unwrap();
        for (format, offsets, strides) in [
            (VideoFormat::Nv12, &[4, 36][..], &[8, 8][..]),
            (VideoFormat::I420, &[4, 36, 44][..], &[8, 4, 4][..]),
        ] {
            let caps = VideoInfo::builder(format, 4, 4)
                .build()
                .unwrap()
                .to_caps()
                .unwrap();
            let mut bytes = vec![128u8; 52];
            bytes[4..36].fill(16);
            bytes[13] = 235;
            bytes[22] = 235;
            let mut buffer = gst::Buffer::from_mut_slice(bytes);
            let buf = buffer.get_mut().unwrap();
            VideoMeta::add_full(
                buf,
                VideoFrameFlags::empty(),
                format,
                4,
                4,
                offsets,
                strides,
            )
            .unwrap();
            VideoCropMeta::add(buf, (1, 1, 2, 2));
            let sample = gst::Sample::builder().caps(&caps).buffer(&buffer).build();
            let rgba = read_frame(&sample, 2, 2).unwrap().into_rgba().unwrap();
            assert_eq!(rgba.len(), 16);
            let pixels = rgba.as_chunks::<4>().0;
            for (pixel, white) in pixels.iter().zip([true, false, false, true]) {
                assert!(
                    pixel[..3]
                        .iter()
                        .all(|&v| if white { v > 250 } else { v < 5 })
                );
                assert_eq!(pixel[3], 255);
            }
        }
    }

    fn test_factory(format: Format, name: &str) -> Option<gst::ElementFactory> {
        gst::ElementFactory::find(format.parser)?;
        gst::ElementFactory::find("videoconvert")?;
        gst::ElementFactory::find(name)
    }

    fn check_pictures(mut decoder: Decoder, key: &[u8], delta: &[u8]) {
        assert!(decoder.decode(key, u64::MAX).is_err());
        assert!(decoder.decode(&[], 0).is_err());
        for (data, pts) in [(key, 0), (delta, 33_333)] {
            let frame = decoder.decode(data, pts).unwrap().unwrap();
            assert_eq!((frame.width, frame.height), (320, 240));
            let rgba = frame.into_rgba().unwrap();
            assert_eq!(rgba.len(), 320 * 240 * 4);
            let rgb = &rgba[..4];
            assert!(rgb[0] > 220 && rgb[1] < 40 && rgb[2] < 40 && rgb[3] == 255);
        }
    }

    #[test]
    fn only_retry_before_the_first_picture() {
        gst::init().unwrap();
        let format = Format::new(Codec::AV1).unwrap();
        let Some(factory) = test_factory(format, "av1dec") else {
            return;
        };
        let mut decoder = Decoder {
            live: Live::open(&factory, format, 320, 240, Output::Memory).unwrap(),
            remaining: vec![(factory.clone(), Output::Memory), (factory, Output::Memory)]
                .into_iter(),
        };
        decoder.live.src.end_of_stream().unwrap();
        // Some encoders omit the optional two-byte temporal delimiter.
        assert!(decoder.decode(&AV1_KEY[2..], 0).unwrap().is_some());
        assert_eq!(decoder.remaining.len(), 1);
        decoder.live.src.end_of_stream().unwrap();
        assert!(decoder.decode(AV1_KEY, 33_333).is_err());
        assert_eq!(decoder.remaining.len(), 1);
    }

    #[test]
    fn live_pipelines_output_the_first_picture_without_waiting_for_a_delta() {
        gst::init().unwrap();
        let h264_delta = &[
            0, 0, 0, 1, 65, 154, 59, 16, 75, 255, 254, 181, 42, 128, 0, 14, 88,
        ][..];
        let hevc_delta = &[
            0, 0, 0, 1, 2, 1, 208, 9, 120, 131, 240, 152, 0, 0, 3, 0, 0, 146, 128,
        ];
        let av1_delta = &[
            18, 0, 50, 24, 48, 3, 128, 128, 253, 248, 6, 144, 0, 22, 89, 101, 138, 4, 16, 128, 0,
            151, 249, 108, 199, 221, 218, 192,
        ];
        for (codec, name, key, delta) in [
            (Codec::H264, "avdec_h264", H264_KEY, h264_delta),
            (Codec::H265, "avdec_h265", HEVC_KEY, hevc_delta),
            (Codec::AV1, "av1dec", AV1_KEY, av1_delta),
        ] {
            let available = supported(codec);
            if available {
                check_pictures(Decoder::new(codec, 320, 240, false).unwrap(), key, delta);
                // On a GL-incompatible driver this must replay the initial
                // picture on the system-memory path, not lose the keyframe.
                if x11::available() {
                    check_pictures(Decoder::new(codec, 320, 240, true).unwrap(), key, delta);
                }
            }
            // Also exercise each installed software decoder on GPU-enabled CI.
            let format = Format::new(codec).unwrap();
            let Some(factory) = test_factory(format, name) else {
                continue;
            };
            if codec != Codec::H264 {
                assert!(available);
            }
            let software = |width, height| Decoder {
                live: Live::open(&factory, format, width, height, Output::Memory).unwrap(),
                remaining: Default::default(),
            };
            check_pictures(software(320, 240), key, delta);
            assert!(software(640, 480).decode(key, 0).is_err());
        }
    }
}
