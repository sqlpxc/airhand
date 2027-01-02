//! 每一路一个 RIV Hybrid 会话。Airhand 负责传输、确认、丢帧恢复和限速；
//! RIV 负责桌面、视频窗口、全屏视频之间的切换及各自的参考图。

use std::io;

use airhand_proto::session::{Codec, EncoderInfo};
use anyhow::Result;
use riv_hybrid::{AccessUnit, Budget, FramePacket, Region, Sender, Session, Size, Video, VideoSet};

use super::{EncodedFrame, GpuFrame, VideoEncoder, annexb_nal_types, software::OpenH264Encoder};

#[cfg(all(windows, target_arch = "x86_64"))]
mod gpu;
#[cfg(target_os = "macos")]
mod macos;

pub(super) fn open(
    size: (u32, u32),
    fps: u8,
    kbps: u32,
    gpu: Option<&GpuFrame>,
    decoders: VideoSet,
    allow_hw: bool,
) -> Result<Box<dyn VideoEncoder>> {
    #[cfg(all(windows, target_arch = "x86_64"))]
    if let Some(frame) = gpu {
        match gpu::GpuEncoder::new(frame, size, fps, kbps, decoders) {
            Ok(enc) => return Ok(Box::new(enc)),
            Err(e) => tracing::info!("RIV GPU unavailable, using CPU: {e:#}"),
        }
    }
    #[cfg(not(any(all(windows, target_arch = "x86_64"), target_os = "macos")))]
    let _ = gpu;
    // Keep the native video encoder even without the D3D11/NVENC backend.
    // Don't open a hardware session until Hybrid actually selects motion.
    let hardware = if allow_hw && !decoders.is_empty() {
        let available = super::available_codecs();
        decoders.iter().find(|&v| match v {
            Video::H264 => super::has_hardware(Codec::H264),
            _ => available.contains(&codec(v)),
        })
    } else {
        None
    };
    let enc = match hardware {
        Some(v) => RivEncoder::portable(size, fps, kbps, Some(v), true)?,
        None => RivEncoder::new(size, fps, kbps, decoders)?,
    };
    #[cfg(target_os = "macos")]
    let enc = {
        let mut enc = enc;
        if (enc.info.hardware || enc.session.video().is_none())
            && gpu.is_some_and(|frame| frame.size() == size)
        {
            enc.native = Some(Default::default());
        }
        enc
    };
    Ok(Box::new(enc))
}

fn codec(v: Video) -> Codec {
    match v {
        Video::Av1 => Codec::AV1,
        Video::Hevc => Codec::H265,
        Video::H264 => Codec::H264,
    }
}

const SOFTWARE_VIDEO: VideoSet = VideoSet::H264;

// 更换后端时从新会话的独立记录开始。
fn session_id() -> u64 {
    rand::random::<u64>().max(1)
}

#[derive(Default)]
struct Output {
    started: bool,
}

impl Output {
    fn budget(&self, kbps: u32, session: Session) -> Budget {
        // 管线在编码前已等过发送窗口，没有额外排队的记录。
        let mut budget = Budget::from_link(kbps, session.fps(), 200, 0);
        if !self.started {
            // 仅首帧放宽无损试编。单独改 refresh，避免低帧率下连带提高增量上限。
            budget.refresh = Budget::from_link(kbps, session.fps(), 500, 0).refresh;
        }
        budget
    }

    fn finish(&mut self, packet: Option<FramePacket>) -> Option<EncodedFrame> {
        let frame = packet?;
        self.started = true;
        Some(EncodedFrame {
            data: frame.data,
            key: frame.key,
            ltr: None,
        })
    }
}

struct RivEncoder {
    info: EncoderInfo,
    session: Session,
    sender: Sender,
    output: Output,
    rgb: Vec<u8>,
    crop: Vec<u8>,
    kbps: u32,
    video: Option<Box<dyn VideoEncoder>>,
    #[cfg(target_os = "macos")]
    native: Option<macos::Native>,
}

impl RivEncoder {
    fn new(size: (u32, u32), fps: u8, kbps: u32, decoders: VideoSet) -> Result<Self> {
        Self::portable(
            size,
            fps,
            kbps,
            Video::negotiate(SOFTWARE_VIDEO, decoders),
            false,
        )
    }

    fn portable(
        (width, height): (u32, u32),
        fps: u8,
        kbps: u32,
        video: Option<Video>,
        hardware: bool,
    ) -> Result<Self> {
        let session = Session::new(
            session_id(),
            Size::new(width as usize, height as usize)?,
            fps.into(),
            video,
        )?;
        Ok(Self {
            info: EncoderInfo {
                codec: Codec::Riv,
                name: match video {
                    Some(v) if hardware => format!(
                        "RIV Hybrid / {} {v}",
                        if cfg!(target_os = "macos") {
                            "VideoToolbox"
                        } else if cfg!(windows) {
                            "Media Foundation"
                        } else {
                            "GStreamer"
                        }
                    ),
                    Some(_) => "RIV Hybrid / OpenH264".into(),
                    None => "RIV / Lossless".into(),
                },
                hardware,
                width,
                height,
                stream: 0,
            },
            session,
            sender: Sender::new(session),
            output: Output::default(),
            rgb: vec![0; session.size().bytes()],
            crop: Vec::new(),
            kbps,
            video: None,
            #[cfg(target_os = "macos")]
            native: None,
        })
    }

    fn submit(&mut self, bgra: &[u8], force_key: bool) -> Result<Option<EncodedFrame>> {
        let packet = self.sender.submit_framed(
            &self.rgb,
            self.output.budget(self.kbps, self.session),
            force_key,
            &mut VideoBackend {
                bgra,
                hardware: self.info.hardware,
                crop: &mut self.crop,
                session: self.session,
                kbps: self.kbps,
                encoder: &mut self.video,
            },
        )?;
        Ok(self.output.finish(packet))
    }
}

impl VideoEncoder for RivEncoder {
    fn info(&self) -> &EncoderInfo {
        &self.info
    }

    fn set_bitrate(&mut self, kbps: u32) {
        self.kbps = kbps;
    }

    fn request_refinement(&mut self) -> bool {
        self.sender.request_refinement()
    }

    fn encode(&mut self, bgra: &[u8], force_key: bool) -> Result<Option<EncodedFrame>> {
        let (w, h) = (self.info.width, self.info.height);
        // CPU captures and hardware fallback only. Keep small frames serial;
        // split by whole rows so SIMD tails and alpha handling stay identical.
        anyhow::ensure!(
            bgra.len() == w as usize * h as usize * 4,
            "invalid RIV BGRA size"
        );
        let n = (self.rgb.len() / (2 * 1024 * 1024)).clamp(1, super::pixel_threads());
        let rows = (h as usize).div_ceil(n);
        let stride = w as usize * 3;
        let bands = bgra
            .chunks(rows * w as usize * 4)
            .zip(self.rgb.chunks_mut(rows * stride));
        super::process_bands(bands, |(src, dst)| {
            yuvutils_rs::bgra_to_rgb(src, w * 4, dst, w * 3, w, (dst.len() / stride) as u32)?;
            Ok(())
        })?;
        self.submit(bgra, force_key)
    }

    #[cfg(target_os = "macos")]
    fn takes_gpu(&self) -> bool {
        self.native.is_some()
    }

    #[cfg(target_os = "macos")]
    fn encode_gpu(&mut self, frame: &GpuFrame, force_key: bool) -> Result<Option<EncodedFrame>> {
        self.submit_native(frame, force_key)
    }
}

// submit 的 RGB24 和这里的 BGRA 来自同一张已缩放的采集图。仅在 RIV 选中视频时
// 才建编码器、转 YUV；更换裁剪尺寸时从 IDR 开始，不允许跳帧或延迟输出。
struct VideoBackend<'a> {
    bgra: &'a [u8],
    hardware: bool,
    crop: &'a mut Vec<u8>,
    session: Session,
    kbps: u32,
    encoder: &'a mut Option<Box<dyn VideoEncoder>>,
}

impl riv_hybrid::VideoEncoder for VideoBackend<'_> {
    fn supports_regions(&self) -> bool {
        true
    }

    fn encode(&mut self, rgb: &[u8], key: bool) -> io::Result<AccessUnit> {
        self.encode_region(rgb, Region::full(self.session.size()), key)
    }

    fn encode_region(&mut self, _rgb: &[u8], rect: Region, key: bool) -> io::Result<AccessUnit> {
        let (w, h) = (
            (rect.right - rect.left) as u32,
            (rect.bottom - rect.top) as u32,
        );
        let size = self.session.size();
        let kbps = region_kbps(self.kbps, size, rect);
        let full = rect == Region::full(size);
        let layer = self.session.video().ok_or(io::ErrorKind::Unsupported)?;
        let enc = match &mut *self.encoder {
            Some(enc) if (enc.info().width, enc.info().height) == (w, h) => enc,
            slot => {
                let fps = self.session.fps() as u8;
                slot.insert(if self.hardware {
                    super::hardware_encoder(codec(layer), (w, h), fps, kbps, None)
                        .map_err(io::Error::other)?
                } else {
                    Box::new(OpenH264Encoder::new(w, h, fps, kbps).map_err(io::Error::other)?)
                })
            }
        };
        enc.set_bitrate(kbps);
        let frame = if full {
            enc.encode(self.bgra, key)
        } else {
            self.crop.resize(rect.pixels() * 4, 0);
            for (y, dst) in (rect.top..rect.bottom).zip(self.crop.chunks_exact_mut(w as usize * 4))
            {
                let start = y * size.width() + rect.left;
                dst.copy_from_slice(&self.bgra[start * 4..][..w as usize * 4]);
            }
            enc.encode(self.crop, key)
        }
        .map_err(io::Error::other)?;
        access_unit(layer, frame)
    }
}

fn region_kbps(kbps: u32, size: Size, rect: Region) -> u32 {
    let share = (100 * rect.pixels() / (size.width() * size.height()) + 25).clamp(35, 100);
    (kbps * share as u32 / 100).max(64)
}

fn access_unit(layer: Video, frame: Option<EncodedFrame>) -> io::Result<AccessUnit> {
    let frame = frame.ok_or_else(|| io::Error::other("missing RIV video picture"))?;
    let independent = frame.key
        && match layer {
            Video::H264 => annexb_nal_types(&frame.data, false).any(|n| n == 5),
            Video::Hevc => annexb_nal_types(&frame.data, true).any(|n| (16..=21).contains(&n)),
            // The platform AV1 encoder already validates the sequence header and frame.
            Video::Av1 => true,
        };
    Ok(AccessUnit {
        bytes: frame.data,
        key: independent,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use openh264::formats::YUVSource;
    use riv_hybrid::{HEADER, Mode, Partition, SurfaceReceiver};

    /// Real VT sessions with synthetic, preallocated SCK-format IOSurfaces.
    /// No screen recording permission, desktop pixels or network required.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "requires VideoToolbox HEVC; run with --profile perf --nocapture"]
    fn mac_riv_motion_bench() -> Result<()> {
        use super::super::vt::VtEncoder;
        use std::time::{Duration, Instant};

        crate::runtime::capture::raise_priority();
        for (w, h, kbps) in [(1920, 1080, 8000), (2560, 1600, 12000), (3840, 2160, 20000)] {
            let mut vt = VtEncoder::new(Codec::H265, w, h, 60, kbps, None)?;
            for scene in ["full", "letterbox", "window", "window+edit"] {
                let window = matches!(scene, "window" | "window+edit");
                let mut bgra = vec![0; (w * h * 4) as usize];
                let mut frames = vec![vt.synthetic(&bgra)?];
                for i in 0..12 {
                    for (p, pixel) in bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                        let (x, y) = (p as u32 % w, p as u32 / w);
                        let moving = match scene {
                            "full" => true,
                            "letterbox" => (h / 8..h * 7 / 8).contains(&y),
                            _ => (w / 4..w * 3 / 4).contains(&x) && (h / 4..h * 3 / 4).contains(&y),
                        };
                        if moving {
                            *pixel = [
                                (x + i * 3) as u8,
                                (y + i * 5) as u8,
                                ((x ^ y) + i * 7) as u8,
                                255,
                            ];
                        } else if scene == "window+edit" && y < 32 && x < 192 {
                            *pixel = if x < 16 + i * 12 { [255; 4] } else { [0; 4] };
                        }
                    }
                    frames.push(vt.synthetic(&bgra)?);
                }
                let mut enc = open((w, h), 60, kbps, Some(&frames[0]), VideoSet::HEVC, true)?;
                assert!(enc.takes_gpu());
                let key = enc.encode_gpu(&frames[0], true)?.unwrap();
                let session = Session::parse(&key.data[..HEADER])?;
                // Amortize neither startup nor missed captures. Once warm,
                // sample the latest frame from a fixed 60 Hz timeline.
                for frame in &frames[1..=6] {
                    assert!(enc.encode_gpu(frame, false)?.is_some());
                    std::thread::sleep(Duration::from_millis(16));
                }
                let mut times = Vec::new();
                let mut bytes = 0;
                let period = Duration::from_secs_f64(1.0 / 60.0);
                let epoch = Instant::now();
                let mut tick = 0;
                const TICKS: u32 = 180;
                while tick < TICKS {
                    std::thread::sleep(
                        (epoch + period * tick).saturating_duration_since(Instant::now()),
                    );
                    tick = tick.max((epoch.elapsed().as_nanos() / period.as_nanos()) as u32);
                    if tick >= TICKS {
                        break;
                    }
                    let i = 1 + (tick as usize + 6) % 12;
                    let start = Instant::now();
                    let packet = enc.encode_gpu(&frames[i], false)?;
                    let elapsed = start.elapsed();
                    if let Some(packet) = packet {
                        let actual = session.inspect(&packet.data)?.mode;
                        assert!(
                            matches!(actual, Mode::Spatial(_)) && window
                                || actual == Mode::Video(Video::Hevc) && !window
                        );
                        times.push(elapsed.as_secs_f64() * 1000.);
                        bytes += packet.data.len();
                    }
                    tick += 1;
                }
                let seconds = epoch.elapsed().max(period * TICKS).as_secs_f64();
                times.sort_by(f64::total_cmp);
                println!(
                    "{w}x{h} {scene} {:.1} fps ({}/{TICKS}) P50={:.2} P95={:.2} ms, >16.67ms={}/{} bytes={bytes}",
                    times.len() as f64 / seconds,
                    times.len(),
                    times[times.len() / 2],
                    times[times.len() * 95 / 100],
                    times.iter().filter(|&&t| t > 1000. / 60.).count(),
                    times.len()
                );
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires a platform hardware encoder; synthetic input only"]
    fn platform_video_backend_starts_on_motion_and_recovers() -> Result<()> {
        use rand::{RngCore, SeedableRng, rngs::StdRng};
        let mut rng = StdRng::seed_from_u64(470);
        let mut pixels = vec![0; 640 * 360 * 4];
        let mut tested = 0;
        for v in VideoSet::ALL.iter() {
            let mut enc = open((640, 360), 30, 4000, None, VideoSet::only(v), true)?;
            if !enc.info().hardware {
                continue;
            }
            tested += 1;
            pixels.fill(0);
            let key = enc.encode(&pixels, true)?.unwrap();
            let s = Session::parse(&key.data[..HEADER])?;
            assert_eq!(s.video(), Some(v));
            assert_eq!(s.inspect(&key.data[HEADER..])?.mode, Mode::Screen);
            for force in [false, false, true] {
                rng.fill_bytes(&mut pixels);
                let frame = enc.encode(&pixels, force)?.unwrap();
                assert_eq!(frame.key, force);
                let r = s.inspect(&frame.data[if force { HEADER } else { 0 }..])?;
                assert_eq!(r.mode, Mode::Video(v));
                if force {
                    assert_eq!(r.base, 0);
                }
            }
        }
        assert!(tested > 0, "no hardware encoder found");
        Ok(())
    }

    #[test]
    fn no_common_software_video_stays_exact_even_over_budget() -> Result<()> {
        for decoders in [VideoSet::NONE, VideoSet::HEVC | VideoSet::AV1] {
            let mut enc = RivEncoder::new((320, 256), 30, 100, decoders)?;
            assert_eq!(enc.session.video(), None);
            assert_eq!(enc.info().name, "RIV / Lossless");
            let mut rx = SurfaceReceiver::<()>::new(enc.session);
            let mut bgra = vec![0; 320 * 256 * 4];
            for i in 0..3 {
                for (n, b) in bgra.iter_mut().enumerate() {
                    *b = n.wrapping_mul(97).wrapping_add(i) as u8;
                }
                let frame = enc.encode(&bgra, i == 2)?.unwrap();
                assert_eq!(frame.key, i != 1);
                let data = if frame.key {
                    assert_eq!(Session::parse(&frame.data[..HEADER])?.video(), None);
                    &frame.data[HEADER..]
                } else {
                    &frame.data[..]
                };
                assert_eq!(enc.session.inspect(data)?.mode, Mode::Screen);
                rx.apply_with(data, |_, _| unreachable!())?;
                assert!(rx.screen_update(None).unwrap().rgb == enc.rgb);
                assert!(enc.encode(&bgra, false)?.is_none());
                assert!(!enc.request_refinement() && enc.video.is_none());
            }
        }
        Ok(())
    }

    #[test]
    fn parallel_conversion_keeps_short_final_band_and_ignores_alpha() -> Result<()> {
        let (w, h) = (2302, 1090);
        let mut enc = RivEncoder::new((w, h), 60, 8000, VideoSet::NONE)?;
        let mut bgra = vec![0; (w * h * 4) as usize];
        for (y, row) in bgra.chunks_exact_mut(w as usize * 4).enumerate() {
            row[..4].copy_from_slice(&[1, 2, y as u8, 0]);
            row.last_chunk_mut::<4>()
                .unwrap()
                .copy_from_slice(&[3, 4, y as u8, 255]);
        }
        let mut expected = vec![0; enc.rgb.len()];
        yuvutils_rs::bgra_to_rgb(&bgra, w * 4, &mut expected, w * 3, w, h)?;
        assert!(enc.encode(&bgra, true)?.unwrap().key);
        assert!(enc.rgb == expected);
        for pixel in bgra.as_chunks_mut::<4>().0 {
            pixel[3] ^= 255;
        }
        assert!(enc.encode(&bgra, false)?.is_none());
        assert!(enc.encode(&bgra[1..], false).is_err());
        Ok(())
    }

    #[test]
    fn first_refresh_keeps_the_low_fps_delta_cap() -> Result<()> {
        let session = Session::new(1, Size::new(320, 256)?, 1, Some(Video::H264))?;
        let mut output = Output::default();
        assert!(output.finish(None).is_none());
        let budget = output.budget(4000, session);
        assert_eq!((budget.refresh, budget.delta), (250_000, 100_000));
        Ok(())
    }

    #[test]
    fn only_the_first_packet_gets_a_larger_lossless_budget() -> Result<()> {
        use rand::{RngCore, SeedableRng, rngs::StdRng};

        // 一条有细节的横幅，其余是纯色桌面。无损记录能放进 500 ms，放不进 200 ms。
        let mut bgra = vec![0; 320 * 256 * 4];
        StdRng::seed_from_u64(42).fill_bytes(&mut bgra[..320 * 40 * 4]);
        let mut enc = RivEncoder::new((320, 256), 30, 1000, VideoSet::H264)?;
        let first = enc.encode(&bgra, true)?.unwrap();
        assert!(first.key);
        let record = &first.data[HEADER..];
        assert_eq!(enc.session.inspect(record)?.mode, Mode::Screen);
        assert!((25_001..=62_500).contains(&record.len()));
        let mut rx = SurfaceReceiver::<()>::new(enc.session);
        rx.apply_with(record, |_, _| unreachable!())?;
        assert_eq!(rx.screen_update(None).unwrap().rgb, enc.rgb);

        // 同一桌面丢帧恢复时不再放宽，静止后的无损回填也仍受原预算限制。
        let recovery = enc.encode(&bgra, true)?.unwrap();
        assert!(recovery.key);
        assert_eq!(
            enc.session.inspect(&recovery.data[HEADER..])?.mode,
            Mode::Video(Video::H264)
        );
        assert!(enc.request_refinement());
        assert!(enc.encode(&bgra, false)?.is_none());
        Ok(())
    }

    #[test]
    fn screen_hold_delta_and_idle_recovery() -> Result<()> {
        let mut enc = RivEncoder::new((320, 256), 30, 4000, VideoSet::H264)?;
        let mut bgra = vec![0; 320 * 256 * 4];
        let key = enc.encode(&bgra, true)?.unwrap();
        assert!(key.key && enc.video.is_none());
        let session = Session::parse(&key.data[..HEADER])?;
        assert_eq!(session.video(), Some(Video::H264));
        let mut rx = SurfaceReceiver::<()>::new(session);
        rx.apply_with(&key.data[HEADER..], |_, _| unreachable!())?;
        assert!(!enc.request_refinement());
        bgra[3] = 255; // alpha is not part of the desktop
        assert!(enc.encode(&bgra, false)?.is_none());
        bgra[..3].copy_from_slice(&[10, 20, 30]);
        let delta = enc.encode(&bgra, false)?.unwrap();
        let r = session.inspect(&delta.data)?;
        assert_eq!(
            (delta.key, r.tick, r.base, r.mode),
            (false, 3, 1, Mode::Screen)
        );
        rx.apply_with(&delta.data, |_, _| unreachable!())?;
        assert_eq!(&rx.screen_update(None).unwrap().rgb[..3], &[30, 20, 10]);
        let mut late = SurfaceReceiver::<()>::new(session);
        assert!(late.apply_with(&delta.data, |_, _| unreachable!()).is_err());
        let refresh = enc.encode(&bgra, true)?.unwrap();
        assert!(refresh.key);
        assert_eq!(Session::parse(&refresh.data[..HEADER])?, session);
        late.apply_with(&refresh.data[HEADER..], |_, _| unreachable!())?;
        assert_eq!(
            late.screen_update(None).unwrap().rgb,
            rx.screen_update(None).unwrap().rgb
        );
        Ok(())
    }

    #[test]
    fn cropped_video_keeps_the_desktop_and_reveals_exact_pixels() -> Result<()> {
        let mut enc = RivEncoder::new((320, 256), 30, 4000, VideoSet::H264)?;
        enc.session = Session::new(7, enc.session.size(), 30, Some(Video::H264))?;
        enc.sender = Sender::new(enc.session);
        let mut bgra = vec![0; 320 * 256 * 4];
        let key = enc.encode(&bgra, true)?.unwrap();
        let rect = Region {
            left: 192,
            top: 128,
            right: 320,
            bottom: 256,
        };
        enc.sender.set_partition(Partition::Fixed(rect))?;
        for y in rect.top..rect.bottom {
            bgra[(y * 320 + rect.left) * 4..(y + 1) * 320 * 4].fill(255);
        }
        let window = enc.encode(&bgra, false)?.unwrap();
        assert!(!window.key);
        let record = enc.session.inspect(&window.data)?;
        assert_eq!(record.mode, Mode::Spatial(rect));
        let unit = record.overlay.unwrap();
        assert_eq!(unit.base, 0);
        let mut decoder = openh264::decoder::Decoder::new()?;
        let decoded = decoder.decode(unit.data)?.unwrap();
        assert_eq!(decoded.dimensions(), (128, 128));
        assert!(decoded.y()[0] > 200);
        bgra[..3].copy_from_slice(&[10, 20, 30]);
        let edit = enc.encode(&bgra, false)?.unwrap();
        assert!(
            enc.session
                .inspect(&edit.data)?
                .overlay
                .unwrap()
                .data
                .is_empty()
        );
        enc.sender.set_partition(Partition::Whole)?;
        bgra[4..].fill(0); // reveal the original black background
        let reveal = enc.encode(&bgra, false)?.unwrap();
        assert_eq!(enc.session.inspect(&reveal.data)?.mode, Mode::Screen);
        let mut rx = SurfaceReceiver::new(enc.session);
        rx.apply_with(&key.data[HEADER..], |_, _| unreachable!())?;
        for frame in [&window, &edit, &reveal] {
            rx.apply_with(&frame.data, |_, reset| {
                assert!(reset);
                Ok((Size::new(128, 128)?, ()))
            })?;
        }
        assert_eq!(rx.screen_update(None).unwrap().rgb, enc.rgb);
        Ok(())
    }

    #[test]
    fn full_video_idr_is_not_a_transport_refresh() -> Result<()> {
        let mut enc = RivEncoder::new((320, 256), 30, 4000, VideoSet::H264)?;
        let mut bgra = vec![0; 320 * 256 * 4];
        enc.encode(&bgra, true)?.unwrap();
        for (i, b) in bgra.iter_mut().enumerate() {
            *b = i.wrapping_mul(97) as u8;
        }
        let video = enc.encode(&bgra, false)?.unwrap();
        assert!(!video.key);
        let r = enc.session.inspect(&video.data)?;
        assert_eq!((r.mode, r.base), (Mode::Video(Video::H264), 0));
        assert!(enc.request_refinement());
        let refresh = enc.encode(&bgra, true)?.unwrap();
        assert!(refresh.key);
        let mut decoder = openh264::decoder::Decoder::new()?;
        let r = enc.session.inspect(&refresh.data[HEADER..])?;
        let image = decoder.decode(r.payload)?.unwrap();
        assert_eq!(image.dimensions(), (320, 256));
        Ok(())
    }
}
