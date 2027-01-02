//! RIV keeps the lossless desktop and the current video picture on separate
//! prediction chains. Only a transport key restarts both of them.

use std::{io, sync::Arc};

use airhand_proto::{media::VideoHeader, session::Codec};
use anyhow::{Context, Result, ensure};
use riv_hybrid::{HEADER, Region, Session, Size, SurfaceReceiver, Video, VideoSet};

use crate::{Frame, StreamDecoder};

#[cfg(windows)]
mod scroll;

fn codec(video: Video) -> Codec {
    match video {
        Video::H264 => Codec::H264,
        Video::Hevc => Codec::H265,
        Video::Av1 => Codec::AV1,
    }
}

pub(crate) fn video_mask(supported: impl Fn(Codec) -> bool) -> u8 {
    VideoSet::ALL
        .iter()
        .filter(|&v| supported(codec(v)))
        .fold(0, |mask, v| mask | VideoSet::only(v).bits())
}

#[cfg(target_os = "macos")]
pub(crate) fn mac_video_mask(hardware: impl Fn(Codec) -> bool) -> u8 {
    let hevc = hardware(Codec::H265);
    let av1 = hardware(Codec::AV1) || !(hevc || hardware(Codec::H264));
    video_mask(|codec| match codec {
        Codec::AV1 => av1,
        Codec::H265 => hevc,
        _ => true,
    })
}

pub(crate) struct Decoder {
    gpu: bool,
    stream: Option<Stream>,
    // A transport delta can contain an independent video picture, a
    // predicted one, or no video access unit at all.
    pub(super) video_key: Option<bool>,
}

struct Stream {
    session: Session,
    receiver: SurfaceReceiver<Overlay>,
    video: Option<StreamDecoder>,
    background: Option<(riv_hybrid::ScreenId, Arc<Vec<u8>>)>,
    // The presenter can still be reading the latest picture. Retain at
    // most one predecessor, and never write through an outstanding lease.
    spare: Option<(Arc<Revision>, Arc<Vec<u8>>)>,
    revision: Option<Arc<Revision>>,
}

#[derive(Clone)]
pub(crate) enum Overlay {
    Full,
    Rgba(Arc<Vec<u8>>),
    #[cfg(any(windows, target_os = "macos"))]
    Surface(crate::platform::GpuFrame),
}

// A transport refresh can reuse a session ID and tick. Use a fresh identity
// for each changed snapshot, not the address of the reusable RGBA buffer.
// Track two steps, not a linked list: both an alternating CPU canvas and a
// texture that missed one mailbox frame can catch up from the latest pixels.
pub(crate) struct Revision {
    base: std::sync::Weak<Self>,
    earlier: std::sync::Weak<Self>,
    direct: usize,
    regions: Box<[Region]>,
    #[cfg(windows)]
    scroll: Option<scroll::Scroll>,
}

impl Revision {
    fn next(prev: Option<&Arc<Self>>, screen: &riv_hybrid::ScreenUpdate<'_>) -> Arc<Self> {
        let (regions, size) = (screen.regions, screen.size);
        let mut patches = regions.to_vec();
        let mut earlier = std::sync::Weak::new();
        if let Some(prev) = prev {
            let prior = &prev.regions[..prev.direct];
            if prior == regions {
                earlier = prev.base.clone();
            } else if prior
                .iter()
                .chain(regions)
                .map(|r| r.pixels())
                .sum::<usize>()
                < size.width() * size.height()
            {
                earlier = prev.base.clone();
                patches.extend_from_slice(prior);
            }
        }
        Arc::new(Self {
            base: prev.map(Arc::downgrade).unwrap_or_default(),
            earlier,
            direct: regions.len(),
            regions: patches.into_boxed_slice(),
            #[cfg(windows)]
            scroll: scroll::Scroll::detect(screen),
        })
    }

    #[cfg(windows)]
    pub(crate) fn scroll(&self, cached: &Arc<Self>) -> Option<scroll::Scroll> {
        self.scroll
            .filter(|_| self.base.ptr_eq(&Arc::downgrade(cached)))
    }

    /// None means the destination needs a full image.
    pub(crate) fn patches(self: &Arc<Self>, cached: &Arc<Self>) -> Option<&[Region]> {
        if Arc::ptr_eq(self, cached) {
            Some(&[])
        } else if self.base.ptr_eq(&Arc::downgrade(cached)) {
            Some(&self.regions[..self.direct])
        } else if self.earlier.ptr_eq(&Arc::downgrade(cached)) {
            Some(&self.regions)
        } else {
            None
        }
    }
}

#[cfg(any(windows, target_os = "macos"))]
#[derive(Clone)]
pub(crate) struct Desktop {
    pub(crate) size: Size,
    pub(crate) background: Arc<Vec<u8>>,
    pub(crate) revision: Arc<Revision>,
    pub(crate) video: Option<(riv_hybrid::Region, Overlay)>,
}

#[cfg(any(windows, target_os = "macos"))]
impl Desktop {
    pub(crate) fn into_rgba(self, width: u32) -> Result<Vec<u8>> {
        let mut rgba = Arc::unwrap_or_clone(self.background);
        if let Some((region, video)) = self.video {
            let pixels = match video {
                Overlay::Rgba(bytes) => bytes,
                Overlay::Surface(surface) => Arc::new(surface.into_rgba()?),
                Overlay::Full => anyhow::bail!("unexpected full-screen RIV overlay"),
            };
            composite(&mut rgba, width as usize, region, &pixels)?;
        }
        Ok(rgba)
    }
}

fn composite(
    rgba: &mut [u8],
    width: usize,
    rect: riv_hybrid::Region,
    overlay: &[u8],
) -> Result<()> {
    ensure!(
        (1..=8192).contains(&width)
            && rect.left < rect.right
            && rect.top < rect.bottom
            && rect.right <= width
            && rect.bottom <= rgba.len() / (width * 4),
        "invalid RIV overlay rectangle"
    );
    let stride = (rect.right - rect.left) * 4;
    ensure!(
        overlay.len() == stride * (rect.bottom - rect.top),
        "invalid RIV overlay size"
    );
    for (y, row) in (rect.top..rect.bottom).zip(overlay.chunks_exact(stride)) {
        let start = (y * width + rect.left) * 4;
        rgba[start..start + stride].copy_from_slice(row);
    }
    Ok(())
}

// The RGB input has no alpha channel. yuvutils 0.8.3's NEON converter
// writes zero alpha in its short tail. Keep the SIMD path for complete
// blocks and expand at most 15 trailing pixels ourselves.
fn opaque_rgb(rgb: &[u8], rgba: &mut [u8]) -> Result<()> {
    let bulk = rgb.len() / (16 * 3) * 16;
    let (src, tail) = rgb.split_at(bulk * 3);
    let (dst, rest) = rgba.split_at_mut(bulk * 4);
    if bulk > 0 {
        let width = bulk as u32;
        yuvutils_rs::rgb_to_rgba(src, width * 3, dst, width * 4, width, 1)?;
    }
    for (src, dst) in tail
        .as_chunks::<3>()
        .0
        .iter()
        .zip(rest.as_chunks_mut::<4>().0)
    {
        *dst = [src[0], src[1], src[2], 255];
    }
    Ok(())
}

impl Decoder {
    pub(crate) fn new(gpu: bool) -> Self {
        Self {
            gpu,
            stream: None,
            video_key: None,
        }
    }

    pub(crate) fn decode(&mut self, h: VideoHeader, data: &[u8]) -> Result<Option<Frame>> {
        self.video_key = None;
        ensure!(h.codec == Codec::Riv, "expected a RIV packet");
        if h.key {
            let (header, record) = data
                .split_at_checked(HEADER)
                .context("missing RIV header")?;
            let session = Session::parse(header)?;
            // Validate the declared canvas before allocating a receiver.
            ensure!(
                crate::valid_size(h.width.into(), h.height.into())
                    && session.size().width() == h.width as usize
                    && session.size().height() == h.height as usize,
                "invalid RIV session dimensions"
            );
            let mut next = Stream {
                session,
                receiver: SurfaceReceiver::new(session),
                video: None,
                background: None,
                spare: None,
                revision: None,
            };
            // A corrupt refresh must not replace the last good session.
            let frame = next.apply(h, record, self.gpu, &mut self.video_key)?;
            self.stream = Some(next);
            return Ok(Some(frame));
        }
        let stream = self.stream.as_mut().context("missing RIV session")?;
        let frame = stream.apply(h, data, self.gpu, &mut self.video_key)?;
        Ok(Some(frame))
    }
}

impl Stream {
    fn apply(
        &mut self,
        h: VideoHeader,
        record: &[u8],
        gpu: bool,
        video_key: &mut Option<bool>,
    ) -> Result<Frame> {
        let (width, height) = (u32::from(h.width), u32::from(h.height));
        let size = self.session.size();
        ensure!(
            crate::valid_size(width, height)
                && (width as usize, height as usize) == (size.width(), size.height()),
            "invalid RIV dimensions"
        );
        let video_codec = self.session.video().map(codec);
        let mut full = None;
        self.receiver.apply_sized(record, |bytes, reset, coded| {
            *video_key = Some(reset);
            let header = VideoHeader {
                codec: video_codec.ok_or(io::ErrorKind::InvalidData)?,
                width: coded.width() as u16,
                height: coded.height() as u16,
                key: reset,
                reference: None,
                ..h
            };
            // Even at unchanged dimensions a zero video base must decode
            // independently. A buffered picture cannot be used for this tick.
            let decoder = if reset {
                self.video.insert(StreamDecoder::new(
                    gpu && (cfg!(any(windows, target_os = "macos")) || coded == size),
                ))
            } else {
                self.video.as_mut().ok_or(io::ErrorKind::InvalidData)?
            };
            let frame = decoder
                .decode(header, bytes, false)
                .map_err(io::Error::other)?
                .ok_or_else(|| io::Error::other("missing RIV video picture"))?;
            let actual = Size::new(frame.width as usize, frame.height as usize)?;
            // Only a window can be reused by a later desktop-only update.
            // Pass full-screen frames straight to the presenter, GPU lease intact.
            let overlay = if coded == size {
                full = Some(frame);
                Overlay::Full
            } else {
                #[cfg(any(windows, target_os = "macos"))]
                if let crate::Pixels::Gpu(surface) = frame.pixels {
                    return Ok((actual, Overlay::Surface(surface)));
                }
                let rgba = frame.into_rgba().map_err(io::Error::other)?;
                if rgba.len() != coded.width() * coded.height() * 4 {
                    return Err(io::Error::other("invalid RIV window"));
                }
                Overlay::Rgba(Arc::new(rgba))
            };
            Ok((actual, overlay))
        })?;
        if let Some(frame) = full {
            return Ok(frame);
        }

        // A queued presentation, thumbnail or mirror remains immutable even
        // when frames are skipped. Patch from the decoder's latest RGB.
        let screen = self
            .receiver
            .screen_update(self.background.as_ref().map(|(id, _)| *id))
            .context("missing RIV desktop")?;
        let mut desktop = match self.background.take() {
            Some((_, pixels)) => pixels,
            None => Arc::new(vec![0; size.width() * size.height() * 4]),
        };
        if !screen.regions.is_empty() {
            let full = [Region::full(size)];
            let mut patches = screen.regions;
            if gpu {
                let next = Revision::next(self.revision.as_ref(), &screen);
                let prev = self.revision.replace(next);
                if Arc::strong_count(&desktop) > 1
                    && let Some(prev) = prev
                {
                    // An old thumbnail may still own the spare. In that
                    // case fall back to copy-on-write of the latest canvas.
                    if let Some((id, pixels)) = self.spare.replace((prev, desktop.clone()))
                        && Arc::strong_count(&pixels) == 1
                    {
                        desktop = pixels;
                        patches = self
                            .revision
                            .as_ref()
                            .unwrap()
                            .patches(&id)
                            .unwrap_or(&full);
                    } else if patches == full {
                        desktop = Arc::new(vec![0; desktop.len()]);
                    }
                } else {
                    self.spare = None;
                }
            }
            let rgba = Arc::make_mut(&mut desktop);
            for r in patches {
                let w = r.right - r.left;
                // Full rows form a single contiguous span. Partial rows must
                // not overwrite the unchanged pixels between them.
                if w == size.width() {
                    let from = r.top * w;
                    let end = r.bottom * w;
                    opaque_rgb(&screen.rgb[from * 3..end * 3], &mut rgba[from * 4..end * 4])?;
                } else {
                    for y in r.top..r.bottom {
                        let start = y * size.width() + r.left;
                        let end = start + w;
                        opaque_rgb(
                            &screen.rgb[start * 3..end * 3],
                            &mut rgba[start * 4..end * 4],
                        )?;
                    }
                }
            }
        }
        // A pure CPU consumer takes ownership of its Vec. Don't retain an
        // extra Arc there just to force a full-frame copy on every handoff.
        if gpu || self.receiver.video_region().is_some() {
            self.background = Some((screen.id, desktop.clone()));
        }
        if self.receiver.video_region().is_none() {
            self.video = None;
        }
        #[cfg(any(windows, target_os = "macos"))]
        if gpu {
            let video = match self.receiver.video_region() {
                Some(rect) => Some((
                    rect,
                    self.receiver.video().context("missing RIV window")?.clone(),
                )),
                None => None,
            };
            return Ok(Frame {
                width,
                height,
                ticket: None,
                pixels: crate::Pixels::Desktop(Box::new(Desktop {
                    size,
                    background: desktop,
                    revision: self.revision.as_ref().unwrap().clone(),
                    video,
                })),
            });
        }
        if let Some(rect) = self.receiver.video_region() {
            let Some(Overlay::Rgba(overlay)) = self.receiver.video() else {
                anyhow::bail!("missing RIV window");
            };
            composite(
                Arc::make_mut(&mut desktop).as_mut_slice(),
                size.width(),
                rect,
                overlay,
            )?;
        }
        Ok(Frame {
            width,
            height,
            ticket: None,
            pixels: crate::Pixels::Cpu(desktop),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openh264::OpenH264API;
    use openh264::encoder::{Encoder, EncoderConfig, FrameType, RateControlMode};
    use openh264::formats::YUVBuffer;
    use riv_hybrid::{
        AccessUnit, Budget, FramePacket, NoVideo, Partition, Region, Sender, VideoEncoder,
    };

    const ROOM: Budget = Budget {
        refresh: 500_000,
        delta: 500_000,
    };
    const VIDEO: Budget = Budget {
        refresh: 0,
        delta: 0,
    };

    fn header(key: bool) -> VideoHeader {
        VideoHeader {
            codec: Codec::Riv,
            width: 320,
            height: 256,
            key,
            ..Default::default()
        }
    }

    fn pixels(rx: &mut Decoder, packet: &FramePacket) -> Result<Vec<u8>> {
        let frame = rx.decode(header(packet.key), &packet.data)?.unwrap();
        assert_eq!((frame.width, frame.height), (320, 256));
        frame.into_rgba()
    }

    #[test]
    fn negotiation_uses_riv_ids_and_never_implies_a_codec() {
        assert_eq!(video_mask(|_| false), 0);
        assert_eq!(video_mask(|c| c == Codec::H264), VideoSet::H264.bits());
        assert_eq!(video_mask(|c| c == Codec::H265), VideoSet::HEVC.bits());
        assert_eq!(video_mask(|c| c == Codec::AV1), VideoSet::AV1.bits());
        assert_eq!(video_mask(|c| c == Codec::AV1High), 0);
        assert_eq!(video_mask(|_| true), VideoSet::ALL.bits());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mac_prefers_hardware_video_without_removing_explicit_software_av1() {
        let old = mac_video_mask(|c| matches!(c, Codec::H264 | Codec::H265));
        assert_eq!(old, (VideoSet::H264 | VideoSet::HEVC).bits());
        assert_eq!(mac_video_mask(|_| true), VideoSet::ALL.bits());
        assert_eq!(
            mac_video_mask(|_| false),
            (VideoSet::AV1 | VideoSet::H264).bits()
        );
        assert!(crate::supported(Codec::AV1));
    }

    #[test]
    fn composite_rejects_empty_out_of_bounds_and_short_overlays() {
        let mut rgba = [0; 16];
        let rect = Region {
            left: 1,
            top: 0,
            right: 2,
            bottom: 2,
        };
        for invalid in [
            Region { right: 1, ..rect },
            Region {
                right: usize::MAX,
                ..rect
            },
            Region {
                bottom: usize::MAX,
                ..rect
            },
        ] {
            assert!(composite(&mut rgba, 2, invalid, &[1; 8]).is_err());
        }
        assert!(composite(&mut rgba, 2, rect, &[1; 7]).is_err());
        assert_eq!(rgba, [0; 16]);
    }

    #[test]
    fn desktop_patches_are_opaque_at_every_simd_boundary() -> Result<()> {
        for width in 1..=33 {
            let rgb: Vec<_> = (0..width * 3).map(|n| n as u8).collect();
            let mut rgba = vec![0; width * 4];
            opaque_rgb(&rgb, &mut rgba)?;
            for (src, dst) in rgb.as_chunks::<3>().0.iter().zip(rgba.as_chunks::<4>().0) {
                assert_eq!(*dst, [src[0], src[1], src[2], 255], "width {width}");
            }
        }
        Ok(())
    }

    #[test]
    fn incremental_desktop_preserves_queued_snapshots_and_reuses_released_storage() -> Result<()> {
        fn pixels(frame: &Frame) -> &[u8] {
            match &frame.pixels {
                crate::Pixels::Cpu(pixels) => pixels,
                #[cfg(any(windows, target_os = "macos"))]
                crate::Pixels::Desktop(d) => &d.background,
                _ => panic!("not a lossless desktop"),
            }
        }
        let session = Session::new(7, Size::new(320, 256)?, 30, None)?;
        let mut tx = Sender::new(session);
        let mut rx = Decoder::new(true);
        let mut rgb = vec![0; session.size().bytes()];
        let mut next = |rgb: &[u8]| -> Result<Frame> {
            let packet = tx.submit_framed(rgb, ROOM, false, &mut NoVideo)?.unwrap();
            Ok(rx.decode(header(packet.key), &packet.data)?.unwrap())
        };
        let initial = next(&rgb)?;
        let last = rgb.len() - 3;
        rgb[last..].copy_from_slice(&[3, 2, 1]);
        let updated = next(&rgb)?;
        let ptr = pixels(&updated).as_ptr();
        assert_eq!(pixels(&updated).last_chunk::<4>().unwrap(), &[3, 2, 1, 255]);
        drop(updated);
        rgb[0] = 12;
        let next = next(&rgb)?;
        let pixels = pixels(&next);
        assert_eq!(pixels.as_ptr(), ptr);
        assert_eq!(&pixels[..4], &[12, 0, 0, 255]);
        assert_eq!(&pixels[pixels.len() - 4..], &[3, 2, 1, 255]);
        assert_eq!(initial.into_rgba()?, [0, 0, 0, 255].repeat(320 * 256));
        Ok(())
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn redisplay_reuses_the_previous_canvas_without_losing_a_patch() -> Result<()> {
        let session = Session::new(7, Size::new(320, 256)?, 60, None)?;
        let mut tx = Sender::new(session);
        let mut rx = Decoder::new(true);
        let mut rgb = vec![0; session.size().bytes()];
        let mut next = |rgb: &[u8]| -> Result<Frame> {
            let packet = tx.submit_framed(rgb, ROOM, false, &mut NoVideo)?.unwrap();
            Ok(rx.decode(header(packet.key), &packet.data)?.unwrap())
        };
        let ptr = |f: &Frame| match &f.pixels {
            crate::Pixels::Desktop(d) => d.background.as_ptr(),
            _ => panic!("expected a desktop"),
        };
        let first = next(&rgb)?;
        let first_ptr = ptr(&first);
        rgb[0] = 42;
        let second = next(&rgb)?;
        assert_ne!(ptr(&second), first_ptr);
        drop(first);
        *rgb.last_mut().unwrap() = 81;
        let third = next(&rgb)?;
        assert_eq!(ptr(&third), first_ptr);
        let third = third.snapshot_rgba()?;
        assert_eq!(&third[..4], &[42, 0, 0, 255]);
        assert_eq!(third.last_chunk::<4>().unwrap(), &[0, 0, 81, 255]);
        assert_eq!(
            second.into_rgba()?.last_chunk::<4>().unwrap(),
            &[0, 0, 0, 255]
        );
        Ok(())
    }

    #[test]
    #[ignore = "4K RIV snapshot timings; run with --profile perf --nocapture"]
    fn riv_snapshot_bench() -> Result<()> {
        let size = Size::new(3840, 2160)?;
        let mut tx = Sender::new(Session::new(7, size, 60, None)?);
        let mut rgb = vec![0; size.bytes()];
        let mut packets = Vec::new();
        for i in 0..100 {
            rgb[3 * (i * 23171)] = i as u8;
            packets.push(tx.submit_framed(&rgb, ROOM, false, &mut NoVideo)?.unwrap());
        }
        for leased in [false, true] {
            let mut rx = Decoder::new(true);
            let mut times = Vec::new();
            let mut previous = None;
            for (i, packet) in packets.iter().enumerate() {
                let h = VideoHeader {
                    width: 3840,
                    height: 2160,
                    ..header(packet.key)
                };
                let start = std::time::Instant::now();
                let frame = rx.decode(h, &packet.data)?.unwrap();
                if i >= 10 {
                    times.push(start.elapsed().as_secs_f64() * 1e3);
                }
                if leased || i == packets.len() - 1 {
                    previous = Some(frame);
                }
            }
            let rgba = previous.unwrap().into_rgba()?;
            assert!(
                rgba.as_chunks::<4>()
                    .0
                    .iter()
                    .zip(rgb.as_chunks::<3>().0)
                    .all(|(a, b)| a[..3] == *b && a[3] == 255)
            );
            times.sort_by(f64::total_cmp);
            println!(
                "4K leased={leased} p50={:.3} p95={:.3} ms",
                times[45], times[85]
            );
        }
        Ok(())
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn texture_patches_bridge_one_missed_revision_but_never_a_restart() -> Result<()> {
        let session = Session::new(7, Size::new(320, 256)?, 60, None)?;
        let mut tx = Sender::new(session);
        let mut rx = Decoder::new(true);
        let mut rgb = vec![0; session.size().bytes()];
        let mut revision = |packet: &FramePacket| -> Result<Arc<Revision>> {
            let frame = rx.decode(header(packet.key), &packet.data)?.unwrap();
            let crate::Pixels::Desktop(d) = frame.pixels else {
                panic!()
            };
            Ok(d.revision)
        };
        let key = tx.submit_framed(&rgb, ROOM, false, &mut NoVideo)?.unwrap();
        let first = revision(&key)?;
        assert!(first.patches(&first).unwrap().is_empty());
        rgb[3 * (320 * 55 + 11)] = 123;
        let edit = tx.submit_framed(&rgb, ROOM, false, &mut NoVideo)?.unwrap();
        let second = revision(&edit)?;
        let patches = second.patches(&first).unwrap();
        assert!(!patches.is_empty());
        assert!(patches.iter().map(|r| r.pixels()).sum::<usize>() < 320 * 256);
        rgb[30] = 124;
        let third = revision(&tx.submit_framed(&rgb, ROOM, false, &mut NoVideo)?.unwrap())?;
        assert!(third.patches(&second).is_some());
        let skipped = third.patches(&first).unwrap();
        assert_eq!(
            skipped.len(),
            patches.len() + third.patches(&second).unwrap().len()
        );
        assert!(skipped.ends_with(patches));
        rgb[123] = 125;
        let fourth = revision(&tx.submit_framed(&rgb, ROOM, false, &mut NoVideo)?.unwrap())?;
        assert!(fourth.patches(&first).is_none());
        assert!(fourth.patches(&second).is_some());
        // Even identical transport keys establish distinct cache lineages.
        let restarted = revision(&key)?;
        assert!(restarted.patches(&first).is_none());
        assert!(revision(&edit)?.patches(&first).is_none());
        Ok(())
    }

    #[test]
    fn lossless_hold_delta_and_corrupt_refresh() -> Result<()> {
        let session = Session::new(7, Size::new(320, 256)?, 30, None)?;
        let mut tx = Sender::new(session);
        let mut rx = Decoder::new(false);
        let mut rgb = vec![0; session.size().bytes()];
        let key = tx.submit_framed(&rgb, ROOM, false, &mut NoVideo)?.unwrap();
        assert!(key.key);
        assert_eq!(pixels(&mut rx, &key)?, [0, 0, 0, 255].repeat(320 * 256));
        assert!(tx.submit_framed(&rgb, ROOM, false, &mut NoVideo)?.is_none());
        rgb[..3].copy_from_slice(&[12, 34, 56]);
        let edit = tx.submit_framed(&rgb, ROOM, false, &mut NoVideo)?.unwrap();
        assert!(!edit.key);
        assert!(pixels(&mut Decoder::new(false), &edit).is_err());

        for n in [0, HEADER - 1, HEADER, key.data.len() - 1] {
            assert!(rx.decode(header(true), &key.data[..n]).is_err());
        }
        let mut bad = key.data.clone();
        bad[0] ^= 1;
        assert!(rx.decode(header(true), &bad).is_err());
        let mut dependent = session.header().to_vec();
        dependent.extend_from_slice(&edit.data);
        assert!(rx.decode(header(true), &dependent).is_err());
        for packet in [&key, &edit] {
            let mut wrong = header(packet.key);
            wrong.width += 2;
            assert!(rx.decode(wrong, &packet.data).is_err());
        }
        assert_eq!(&pixels(&mut rx, &edit)?[..4], &[12, 34, 56, 255]);
        assert!(pixels(&mut rx, &edit).is_err()); // stale tick
        Ok(())
    }

    // Hand a real, independently generated access unit to the RIV sender.
    struct Picture(AccessUnit);

    impl Picture {
        fn new(enc: &mut Encoder, w: usize, h: usize, luma: u8) -> Result<Self> {
            let mut yuv = vec![128; w * h * 3 / 2];
            yuv[..w * h].fill(luma);
            let unit = enc.encode(&YUVBuffer::from_vec(yuv, w, h))?;
            Ok(Self(AccessUnit {
                bytes: unit.to_vec(),
                key: unit.frame_type() == FrameType::IDR,
            }))
        }
    }

    impl VideoEncoder for Picture {
        fn supports_regions(&self) -> bool {
            true
        }

        fn encode(&mut self, _: &[u8], _: bool) -> io::Result<AccessUnit> {
            Ok(AccessUnit {
                bytes: self.0.bytes.clone(),
                key: self.0.key,
            })
        }

        fn encode_region(&mut self, rgb: &[u8], _: Region, key: bool) -> io::Result<AccessUnit> {
            self.encode(rgb, key)
        }
    }

    fn h264() -> Result<Encoder> {
        let config = EncoderConfig::new()
            .skip_frames(false)
            .rate_control_mode(RateControlMode::Off)
            .scene_change_detect(false);
        Ok(Encoder::with_api_config(
            OpenH264API::from_source(),
            config,
        )?)
    }

    #[test]
    fn window_survives_a_desktop_edit_and_reveals_exact_pixels() -> Result<()> {
        let session = Session::new(7, Size::new(320, 256)?, 30, Some(Video::H264))?;
        let mut tx = Sender::new(session);
        let mut rx = Decoder::new(false);
        let mut rgb = vec![0; session.size().bytes()];
        let key = tx.submit_framed(&rgb, ROOM, false, &mut NoVideo)?.unwrap();
        pixels(&mut rx, &key)?;
        tx.set_partition(Partition::Fixed(Region {
            left: 192,
            top: 128,
            right: 320,
            bottom: 256,
        }))?;
        let mut picture = Picture::new(&mut h264()?, 128, 128, 235)?;
        let corner = 128 * 320 + 192;
        rgb[3 * corner] = 255;
        let window = tx.submit_framed(&rgb, ROOM, false, &mut picture)?.unwrap();
        assert!(!window.key);
        let rgba = pixels(&mut rx, &window)?;
        assert_eq!(&rgba[4 * corner - 4..4 * corner], &[0, 0, 0, 255]);
        assert!(rgba[4 * corner] > 220 && rgba[rgba.len() - 4] > 220);
        rgb[0] = 73;
        let edit = tx.submit_framed(&rgb, ROOM, false, &mut picture)?.unwrap();
        let retained = session.inspect(&edit.data)?.overlay.unwrap();
        assert!(retained.data.is_empty());
        let edited = pixels(&mut rx, &edit)?;
        assert_eq!(&edited[..4], &[73, 0, 0, 255]);
        assert_eq!(&edited[4..], &rgba[4..]);
        tx.set_partition(Partition::Whole)?;
        rgb[3 * corner] = 0;
        let reveal = tx.submit_framed(&rgb, ROOM, false, &mut NoVideo)?.unwrap();
        let mut exact = [0, 0, 0, 255].repeat(320 * 256);
        exact[0] = 73;
        assert_eq!(pixels(&mut rx, &reveal)?, exact);
        #[cfg(target_os = "macos")]
        {
            // A native window must survive a desktop-only packet without
            // being baked into the cached background or a held preview.
            let mut native = Decoder::new(true);
            native.decode(header(true), &key.data)?;
            let frame = native.decode(header(false), &window.data)?.unwrap();
            let crate::Pixels::Desktop(d) = &frame.pixels else {
                panic!("missing Metal desktop");
            };
            assert!(d.video.is_some());
            assert_eq!(&d.background[4 * corner..][..4], &[0, 0, 0, 255]);
            let colors = frame
                .overlay_colors(crate::overlay::Overlay {
                    rect: [64, 128, 256, 128],
                    view: [320, 256],
                    radius: 0,
                    grid: [2, 1],
                })
                .unwrap();
            assert_eq!(&colors[..4], &[0, 0, 0, 255]);
            assert!(colors[4] > 220);
            let held = frame.preview();
            let changed = native.decode(header(false), &edit.data)?.unwrap();
            assert_eq!(changed.is_gpu(), frame.is_gpu());
            let snapshot = changed.snapshot_rgba()?;
            assert_eq!(&snapshot[..4], &[73, 0, 0, 255]);
            assert!(snapshot[4 * corner] > 220);
            assert_eq!(pixels(&mut native, &reveal)?, exact);
            let held = held.into_rgba()?;
            assert_eq!(&held[..4], &[0, 0, 0, 255]);
            assert_eq!(&held[4..], &snapshot[4..]);
        }
        Ok(())
    }

    #[test]
    fn full_video_idr_and_delta_keep_the_earlier_desktop() -> Result<()> {
        let session = Session::new(7, Size::new(320, 256)?, 30, Some(Video::H264))?;
        let mut tx = Sender::new(session);
        let mut rx = Decoder::new(true);
        let mut rgb = vec![0; session.size().bytes()];
        let key = tx.submit_framed(&rgb, ROOM, false, &mut NoVideo)?.unwrap();
        pixels(&mut rx, &key)?;
        let mut enc = h264()?;
        for (luma, base) in [(235, 0), (16, 2)] {
            rgb.fill(luma);
            let mut picture = Picture::new(&mut enc, 320, 256, luma)?;
            let video = tx.submit_framed(&rgb, VIDEO, false, &mut picture)?.unwrap();
            assert!(!video.key);
            assert_eq!(session.inspect(&video.data)?.base, base);
            assert!(pixels(&mut rx, &video)?[0].abs_diff(luma) < 30);
        }
        assert!(tx.request_refinement());
        let exact = tx.submit_framed(&rgb, ROOM, false, &mut NoVideo)?.unwrap();
        assert_eq!(session.inspect(&exact.data)?.base, 1);
        assert_eq!(
            pixels(&mut rx, &exact)?,
            [16, 16, 16, 255].repeat(320 * 256)
        );
        Ok(())
    }

    #[test]
    fn video_reset_cannot_borrow_history_even_at_the_same_size() -> Result<()> {
        let session = Session::new(7, Size::new(320, 256)?, 30, Some(Video::H264))?;
        let mut tx = Sender::new(session);
        let mut rx = Decoder::new(false);
        let mut rgb = vec![0; session.size().bytes()];
        let mut enc = h264()?;
        let mut idr = Picture::new(&mut enc, 320, 256, 16)?;
        let first = tx.submit_framed(&rgb, VIDEO, false, &mut idr)?.unwrap();
        pixels(&mut rx, &first)?;

        // A CRC-valid record falsely advertises an ordinary P picture as independent.
        rgb.fill(255);
        let mut predicted = Picture::new(&mut enc, 320, 256, 235)?;
        assert!(!predicted.0.key);
        predicted.0.key = true;
        let reset = tx
            .submit_framed(&rgb, VIDEO, false, &mut predicted)?
            .unwrap();
        assert!(!reset.key);
        assert_eq!(session.inspect(&reset.data)?.base, 0);
        assert!(pixels(&mut rx, &reset).is_err());
        Ok(())
    }

    #[test]
    fn transport_key_can_restart_at_a_different_size_with_av1() -> Result<()> {
        let mut rx = Decoder::new(false);
        let old = Session::new(7, Size::new(320, 256)?, 30, None)?;
        let key = Sender::new(old)
            .submit_framed(&vec![0; old.size().bytes()], ROOM, false, &mut NoVideo)?
            .unwrap();
        pixels(&mut rx, &key)?;

        let mut red = Picture(AccessUnit {
            bytes: crate::tests::RED_AV1.to_vec(),
            key: true,
        });
        let new = Session::new(8, Size::new(64, 64)?, 30, Some(Video::Av1))?;
        let video = Sender::new(new)
            .submit_framed(&vec![0; new.size().bytes()], VIDEO, false, &mut red)?
            .unwrap();
        let h = VideoHeader {
            width: 64,
            height: 64,
            ..header(video.key)
        };
        let frame = rx.decode(h, &video.data)?.unwrap();
        assert_eq!((frame.width, frame.height), (64, 64));
        let pixels = frame.into_rgba()?;
        assert!(matches!(&pixels[..4], [210..=255, 0..=50, 0..=50, 255]));
        Ok(())
    }

    #[test]
    fn video_must_produce_a_complete_picture_at_the_declared_size() -> Result<()> {
        let session = Session::new(7, Size::new(320, 256)?, 30, Some(Video::H264))?;
        let mut tx = Sender::new(session);
        let mut rx = Decoder::new(false);
        let rgb = vec![0; session.size().bytes()];
        let mut picture = Picture::new(&mut h264()?, 128, 128, 235)?;
        let wrong = tx.submit_framed(&rgb, VIDEO, true, &mut picture)?.unwrap();
        assert!(pixels(&mut rx, &wrong).is_err());
        picture.0.bytes = vec![0, 0, 1, 9, 0xf0]; // access unit delimiter only
        let empty = tx.submit_framed(&rgb, VIDEO, true, &mut picture)?.unwrap();
        assert!(pixels(&mut rx, &empty).is_err());
        Ok(())
    }
}
