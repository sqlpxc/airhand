//! Native playback. No GUI toolkit or networking runtime dependencies.

pub mod audio;
mod av1;
#[cfg(windows)]
pub mod camera;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub mod metal;
pub mod microphone;
pub mod overlay;
#[cfg(windows)]
pub mod presenter;
mod recovery;
#[cfg(any(target_os = "macos", test))]
mod redisplay;
mod riv;
mod stats;
pub use stats::PlaybackStats;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "linux")]
pub use linux::x11;
#[cfg(target_os = "linux")]
pub mod wayland;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(windows)]
use windows as platform;

use airhand_proto::media::{self, VideoHeader};
use airhand_proto::session::Codec;
use anyhow::{Context, Result, bail, ensure};
use openh264::formats::YUVSource;
use stats::{Ticket, Timing};
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Native surfaces remain leased to the player until the last GPU submission
/// using them. CPU access is an explicit, potentially expensive fallback.
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pixels: Pixels,
    ticket: Option<Box<Ticket>>,
}

#[derive(Clone)]
enum Pixels {
    Cpu(Arc<Vec<u8>>),
    #[cfg(any(windows, target_os = "macos"))]
    Desktop(Box<riv::Desktop>),
    Gpu(platform::GpuFrame),
    #[cfg(target_os = "linux")]
    Dma(linux::DmaFrame),
}

impl Frame {
    fn rgba(width: u32, height: u32, rgba: Vec<u8>) -> Self {
        Self {
            width,
            height,
            pixels: Pixels::Cpu(Arc::new(rgba)),
            ticket: None,
        }
    }

    /// A validated software source for the same pipeline as decoder frames.
    pub fn from_rgba(width: u32, height: u32, rgba: Vec<u8>) -> Result<Self> {
        Ok(Self::rgba(
            width,
            height,
            Self::validate_rgba(width, height, rgba)?,
        ))
    }

    /// Hold just the pixels for a throttled preview. This does not read back
    /// a GPU surface, duplicate a CPU raster, or retain a presentation ticket.
    pub fn preview(&self) -> Self {
        Self {
            width: self.width,
            height: self.height,
            pixels: self.pixels.clone(),
            ticket: None,
        }
    }

    pub fn is_gpu(&self) -> bool {
        match &self.pixels {
            Pixels::Cpu(_) => false,
            Pixels::Gpu(_) => true,
            #[cfg(target_os = "linux")]
            Pixels::Dma(_) => true,
            #[cfg(any(windows, target_os = "macos"))]
            Pixels::Desktop(desktop) => {
                matches!(desktop.video, Some((_, riv::Overlay::Surface(_))))
            }
        }
    }

    fn active(&self) -> bool {
        self.ticket.as_ref().is_none_or(|t| t.active())
    }

    /// Explicit CPU copy for a secondary consumer. Don't move the native
    /// surface or count this readback as the frame's presentation outcome.
    pub fn snapshot_rgba(&self) -> Result<Vec<u8>> {
        ensure!(self.active(), "retired stream");
        let rgba = self.preview().into_rgba()?;
        ensure!(self.active(), "retired stream");
        Self::validate_rgba(self.width, self.height, rgba)
    }

    fn validate_rgba(w: u32, h: u32, rgba: Vec<u8>) -> Result<Vec<u8>> {
        ensure!(
            valid_size(w, h) && rgba.len() == (w * h * 4) as usize,
            "invalid RGBA image"
        );
        Ok(rgba)
    }

    fn readback(mut self) -> Result<(Vec<u8>, Option<Box<Ticket>>)> {
        let (w, h) = (self.width, self.height);
        let ticket = self.ticket.take();
        let rgba = self
            .into_rgba()
            .and_then(|rgba| Self::validate_rgba(w, h, rgba));
        match rgba {
            Ok(rgba) => Ok((rgba, ticket)),
            Err(error) => {
                if let Some(ticket) = ticket {
                    ticket.failed();
                }
                Err(error)
            }
        }
    }

    /// Deliver a validated software image, unless this stream was retired
    /// during readback. The callback reports handoff, not on-screen display.
    pub fn deliver_rgba(self, deliver: impl FnOnce(Vec<u8>) -> bool) -> Result<()> {
        if !self.active() {
            return Ok(());
        }
        let (rgba, ticket) = self.readback()?;
        if ticket.as_ref().is_none_or(|t| t.active())
            && deliver(rgba)
            && let Some(ticket) = ticket
        {
            ticket.fallback();
        }
        Ok(())
    }

    pub fn into_rgba(self) -> Result<Vec<u8>> {
        match self.pixels {
            Pixels::Cpu(rgba) => Ok(Arc::unwrap_or_clone(rgba)),
            #[cfg(any(windows, target_os = "macos"))]
            Pixels::Desktop(desktop) => desktop.into_rgba(self.width),
            Pixels::Gpu(frame) => frame.into_rgba(),
            #[cfg(target_os = "linux")]
            Pixels::Dma(frame) => frame.into_rgba(),
        }
    }
}

/// A secondary presenter may outlive the decoder briefly while unwinding.
/// Balance COM and Media Foundation on its own thread. On Windows N the
/// software path works without either and cannot receive any MF samples.
pub fn spawn_presenter(stream: u8, run: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name(format!("airhand-present-{stream}"))
        .spawn(move || {
            #[cfg(windows)]
            let _runtime = platform::Runtime::start().ok();
            run();
        })?;
    Ok(())
}

/// Only HEVC relies entirely on a platform decoder. Probe once, not per
/// render or per packet. AV1 High is distinct from the hardware Main profile.
pub fn supported(codec: Codec) -> bool {
    match codec {
        Codec::H264 | Codec::AV1 | Codec::AV1High | Codec::Riv => true,
        Codec::H265 => {
            static HEVC: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            *HEVC.get_or_init(|| platform::supported(codec))
        }
        Codec::Unknown(_) => false,
    }
}

pub fn riv_video_mask() -> u8 {
    // Hybrid prefers AV1 to HEVC. On Macs without AV1 hardware that
    // otherwise forces software decoding even when VT can play HEVC.
    #[cfg(target_os = "macos")]
    {
        static MASK: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
        *MASK.get_or_init(|| riv::mac_video_mask(platform::supported))
    }
    #[cfg(not(target_os = "macos"))]
    riv::video_mask(supported)
}

/// The stream's keyframe, not the current UI request or a headerless delta,
/// identifies the RIV stage. `None` means a different codec or an unparseable
/// RIV session header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodeFailure {
    pub codec: Codec,
    pub riv_hybrid: Option<bool>,
}

impl DecodeFailure {
    fn keyframe(codec: Codec, payload: &[u8]) -> Self {
        let riv_hybrid = if codec == Codec::Riv {
            payload
                .get(..riv_hybrid::HEADER)
                .and_then(|header| riv_hybrid::Session::parse(header).ok())
                .map(|session| session.video().is_some())
        } else {
            None
        };
        Self { codec, riv_hybrid }
    }
}

struct Packet {
    header: VideoHeader,
    data: Vec<u8>,
    arrived: Instant,
    captured: Option<Instant>,
}

const REQUEST_INTERVAL: Duration = Duration::from_millis(500);

// Encoded deltas are not independently droppable. If the bounded queue fills,
// discard the entire prediction chain and wait for a fresh keyframe.
#[derive(Default)]
struct Queue {
    stream: u8,
    packets: VecDeque<Packet>,
    bytes: usize,
    waiting: bool,
    closed: bool,
    requested: Option<Instant>,
    retry: bool,
    force_readback: bool,
    fps: Option<u8>,
    last_output: Option<Instant>,
    stats: stats::Window,
}

impl Queue {
    // Local arrival time only: neither clock estimation error nor a long
    // static desktop should count against the decoder's two-frame budget.
    fn budget(&self) -> Duration {
        Duration::from_secs(2) / u32::from(self.fps.unwrap_or(60))
    }

    fn skip_output(&mut self, arrived: Instant, decoded: Instant) -> bool {
        if !self.packets.is_empty()
            && decoded.saturating_duration_since(arrived) > self.budget()
            && self.last_output.is_some_and(|last| {
                decoded.saturating_duration_since(last) < Duration::from_millis(100)
            })
        {
            self.stats.totals.dropped += 1;
            self.stats.totals.late += 1;
            return true;
        }
        // Preserve the last static picture and make progress even if the
        // decoder can never keep up with a continuously changing source.
        self.last_output = Some(decoded);
        false
    }

    fn reset(&mut self) {
        self.stats.totals.dropped += self.packets.len() as u64;
        self.packets.clear();
        self.bytes = 0;
        self.waiting = true;
    }

    fn request(&mut self, now: Instant) -> bool {
        if self
            .requested
            .is_some_and(|at| now.duration_since(at) < REQUEST_INTERVAL)
        {
            self.retry = true;
            return false;
        }
        self.retry = false;
        self.requested = Some(now);
        self.stats.totals.recovery += 1;
        true
    }

    fn push(&mut self, mut packet: Packet) -> bool {
        let Packet { header, data, .. } = &mut packet;
        self.stats.totals.submitted += 1;
        self.stats.totals.keyframes += u64::from(header.key);
        if data.len() > media::MAX_VIDEO_PACKET
            || header.stream != self.stream
            || !valid_size(header.width.into(), header.height.into())
            || VideoHeader::decode(data) != Some(*header)
            || media::payload(data).is_none_or(|p| p.is_empty())
        {
            self.stats.totals.errors += 1;
            self.stats.totals.dropped += 1;
            self.reset();
            return self.request(Instant::now());
        }
        // The transport may reuse buffers with excess capacity. Charge the
        // actual allocation against the queue budget, not just its payload.
        if data.capacity() > media::MAX_VIDEO_PACKET {
            *data = std::mem::take(data).into_boxed_slice().into_vec();
        }
        if header.key
            || self.packets.len() >= 8
            || self.bytes + data.capacity() > media::MAX_VIDEO_PACKET
        {
            self.reset();
        }
        if self.waiting && !header.key {
            self.stats.totals.dropped += 1;
            return self.request(Instant::now());
        }
        if header.key {
            self.retry = false;
        }
        self.waiting = false;
        self.bytes += data.capacity();
        let arrived = packet.arrived;
        self.packets.push_back(packet);
        // A sustained backlog can be cut short by a fresh independent
        // picture. Until it arrives, keep decoding the whole reference chain.
        // A throttled *optional* refresh must not leave a delayed retry.
        self.packets.len() >= 3
            && self.packets.front().is_some_and(|p| {
                !p.header.key && arrived.saturating_duration_since(p.arrived) > self.budget()
            })
            && self
                .requested
                .is_none_or(|t| t.elapsed() >= REQUEST_INTERVAL)
            && self.request(Instant::now())
    }
}

fn valid_size(w: u32, h: u32) -> bool {
    w > 0 && h > 0 && w <= 8192 && h <= 8192 && w * h <= 8192 * 4320
}

struct Inbox {
    queue: Mutex<Queue>,
    wake: Condvar,
    recover: Box<dyn Fn() + Send + Sync>,
}

impl Inbox {
    fn recv(&self) -> Option<(Packet, bool)> {
        let mut q = self.queue.lock().unwrap();
        while !q.closed {
            // A failed recovery keyframe can be the last packet on a static
            // desktop. Defer a throttled request instead of losing it.
            if q.retry && q.request(Instant::now()) {
                drop(q);
                (self.recover)();
                q = self.queue.lock().unwrap();
                continue;
            }
            if let Some(packet) = q.packets.pop_front() {
                q.bytes -= packet.data.capacity();
                return Some((packet, q.force_readback));
            }
            q = if q.retry {
                let delay = REQUEST_INTERVAL.saturating_sub(q.requested.unwrap().elapsed());
                self.wake.wait_timeout(q, delay).unwrap().0
            } else {
                self.wake.wait(q).unwrap()
            };
        }
        None
    }

    fn run(
        self: Arc<Self>,
        mut gpu: bool,
        mut present: impl FnMut(Frame),
        unsupported: impl Fn(DecodeFailure),
    ) {
        let mut decoder = Pipeline::new(gpu);
        while let Some((packet, force_readback)) = self.recv() {
            let Packet {
                header,
                data,
                arrived,
                captured,
            } = packet;
            let decoding = Instant::now();
            // If the presenter or readback failed, release the old device
            // and negotiate CPU-readable output at the next safe boundary.
            if gpu && force_readback && header.key {
                gpu = false;
                decoder.restart(false);
            }
            let payload = media::payload(&data).unwrap();
            let result = decoder
                .decode(header, payload)
                .and_then(|picture| picture.context("missing display picture"));
            let decoded = Instant::now();
            let mut q = self.queue.lock().unwrap();
            // No lock spans a decode, GPU operation or callback. In particular,
            // never deliver the late result of a decoder replaced during open.
            if q.closed {
                return;
            }
            q.stats.decode(arrived, decoding, decoded);
            match result {
                Ok(mut frame) => {
                    q.stats.totals.decoded += 1;
                    if q.skip_output(arrived, decoded) {
                        drop(q);
                        continue;
                    }
                    drop(q);
                    frame.ticket = Some(Box::new(Ticket::new(
                        &self,
                        Timing {
                            header,
                            arrived,
                            captured,
                            decoding,
                            decoded,
                        },
                    )));
                    present(frame);
                }
                Err(error) => {
                    q.stats.totals.dropped += 1;
                    q.stats.totals.errors += 1;
                    let superseded = q.packets.front().is_some_and(|p| p.header.key);
                    if !superseded {
                        q.reset();
                        q.retry = true;
                    }
                    drop(q);
                    // Never retain partial software state, a poisoned MFT or
                    // RIV history after an error, even at unchanged dimensions.
                    decoder.restart(gpu);
                    let q = self.queue.lock().unwrap();
                    if q.closed {
                        continue;
                    }
                    // A slow failing decoder may already have another IDR
                    // queued on *every* attempt. Don't lose a persistent
                    // delta failure, but never condemn a replacement format.
                    let report = q.waiting
                        || (!header.key
                            && q.packets.front().is_some_and(|p| {
                                p.header.key
                                    && decoder
                                        .recovery
                                        .matches(p.header, media::payload(&p.data).unwrap())
                            }));
                    drop(q);
                    if !report {
                        continue;
                    }
                    let codec = header.codec;
                    tracing::warn!(
                        stream = header.stream,
                        ?codec,
                        "decoder needs a keyframe: {error:#}"
                    );
                    if let Some(failure) = decoder.recovery.report(header) {
                        unsupported(failure);
                    }
                }
            }
        }
    }
}

/// One stream per instance. The network task never waits for a decoder or swapchain.
pub struct Video {
    inbox: Arc<Inbox>,
}

impl Video {
    pub fn start(
        stream: u8,
        gpu: bool,
        present: impl FnMut(Frame) + Send + 'static,
        recover: impl Fn() + Send + Sync + 'static,
        unsupported: impl Fn(DecodeFailure) + Send + 'static,
    ) -> Result<Self> {
        ensure!(stream < airhand_proto::MAX_STREAMS, "invalid stream");
        let inbox = Arc::new(Inbox {
            queue: Mutex::new(Queue {
                stream,
                waiting: true,
                ..Default::default()
            }),
            wake: Condvar::new(),
            recover: Box::new(recover),
        });
        let worker = inbox.clone();
        std::thread::Builder::new()
            .name(format!("airhand-decode-{stream}"))
            .spawn(move || worker.run(gpu, present, unsupported))?;
        Ok(Self { inbox })
    }

    pub fn submit(&self, header: VideoHeader, packet: Vec<u8>) {
        self.submit_at(header, packet, Instant::now(), None);
    }

    pub fn set_frame_rate(&self, fps: u8) {
        self.inbox.queue.lock().unwrap().fps = Some(fps.clamp(1, 120));
    }

    pub fn submit_at(
        &self,
        header: VideoHeader,
        data: Vec<u8>,
        arrived: Instant,
        captured: Option<Instant>,
    ) {
        let request = self.inbox.queue.lock().unwrap().push(Packet {
            header,
            data,
            arrived,
            captured,
        });
        self.inbox.wake.notify_one();
        if request {
            (self.inbox.recover)();
        }
    }

    /// Start a fresh per-stream window before computing the old percentiles.
    pub fn sample(&self) -> PlaybackStats {
        let (window, end) = self.inbox.queue.lock().unwrap().stats.restart();
        window.finish(end)
    }
}

impl Drop for Video {
    fn drop(&mut self) {
        let mut q = self.inbox.queue.lock().unwrap();
        q.closed = true;
        q.reset();
        self.inbox.wake.notify_one();
    }
}

struct Pipeline {
    video: StreamDecoder,
    riv: Option<riv::Decoder>,
    recovery: recovery::Recovery,
}

impl Pipeline {
    fn new(gpu: bool) -> Self {
        Self {
            video: StreamDecoder::new(gpu),
            riv: None,
            recovery: Default::default(),
        }
    }

    fn restart(&mut self, gpu: bool) {
        self.video = StreamDecoder::new(gpu);
        self.riv = None;
    }

    fn decode(&mut self, h: VideoHeader, data: &[u8]) -> Result<Option<Frame>> {
        let software = self.recovery.begin(h, data);
        // Some backends discard their native instance on the error path.
        let native = self.video.native.is_some();
        let result = self.picture(h, data, software);
        let video_key = self.riv.as_ref().and_then(|r| r.video_key);
        if matches!(result, Ok(Some(_))) {
            self.recovery.decoded(h, video_key);
        } else {
            self.recovery.failed(h, native, video_key);
        }
        result
    }

    fn picture(&mut self, h: VideoHeader, data: &[u8], software: bool) -> Result<Option<Frame>> {
        if h.codec == Codec::Riv {
            if self.riv.is_none() {
                ensure!(h.key, "missing RIV session header");
                self.video = StreamDecoder::new(self.video.gpu);
            }
            return self
                .riv
                .get_or_insert_with(|| riv::Decoder::new(self.video.gpu))
                .decode(h, data);
        }
        self.riv = None;
        self.video.decode(h, data, software)
    }
}

/// Used by both ordinary streams and the video substream of RIV. A keyframe
/// can switch codecs without changing dimensions. Never feed one codec's
/// deltas to another codec's decoder, even during recovery.
struct StreamDecoder {
    gpu: bool,
    format: Option<(Codec, u16, u16)>,
    native: Option<platform::Decoder>,
    h264: Option<openh264::decoder::Decoder>,
    av1: Option<av1::Decoder>,
}

impl StreamDecoder {
    fn new(gpu: bool) -> Self {
        Self {
            gpu,
            format: None,
            native: None,
            h264: None,
            av1: None,
        }
    }

    fn decode(&mut self, h: VideoHeader, data: &[u8], software: bool) -> Result<Option<Frame>> {
        let format = (h.codec, h.width, h.height);
        if self.format != Some(format) {
            ensure!(h.key, "codec or size changed without a keyframe");
            ensure!(
                valid_size(h.width.into(), h.height.into()),
                "invalid dimensions"
            );
            *self = Self::new(self.gpu);
            if !software && matches!(h.codec, Codec::H264 | Codec::H265 | Codec::AV1) {
                match platform::Decoder::new(h.codec, h.width, h.height, self.gpu) {
                    Ok(decoder) => self.native = Some(decoder),
                    Err(e) if h.codec == Codec::H265 => return Err(e),
                    Err(e) => tracing::warn!(codec = ?h.codec, "using software decoder: {e:#}"),
                }
            }
            self.format = Some(format);
        }

        if let Some(native) = &mut self.native {
            match native.decode(data, h.capture_us) {
                Ok(Some(frame))
                    if (frame.width, frame.height) == (h.width.into(), h.height.into()) =>
                {
                    return Ok(Some(frame));
                }
                Ok(Some(_)) => tracing::warn!(codec = ?h.codec, "wrong platform picture size"),
                // A static screen may have no next packet. A delayed IDR on
                // these no-B-frame streams is not a usable low-latency decoder.
                Ok(None) if !h.key => {
                    self.format = None;
                    bail!("missing display picture; restart at next keyframe");
                }
                Ok(None) => {
                    tracing::warn!(codec = ?h.codec, "platform decoder buffered a keyframe")
                }
                Err(e) => {
                    tracing::warn!(codec = ?h.codec, "platform decoder failed: {e:#}");
                }
            }
            self.native = None;
            if h.codec == Codec::H265 {
                self.format = None;
                bail!("HEVC decoder failed");
            }
            ensure!(h.key, "cannot switch decoder mid-GOP");
        }
        if matches!(h.codec, Codec::AV1 | Codec::AV1High) {
            if self.av1.is_none() {
                ensure!(h.key, "waiting for first AV1 keyframe");
                self.av1 = Some(av1::Decoder::new(h.codec, h.width, h.height)?);
            }
            return self.av1.as_mut().unwrap().decode(data);
        }
        ensure!(h.codec == Codec::H264, "unsupported stream codec");
        if self.h264.is_none() {
            ensure!(h.key, "waiting for first keyframe");
            self.h264 = Some(openh264::decoder::Decoder::new()?);
        }
        let Some(yuv) = self.h264.as_mut().unwrap().decode(data)? else {
            return Ok(None);
        };
        let (width, height) = yuv.dimensions();
        ensure!(
            (width, height) == (h.width as usize, h.height as usize)
                && width.is_multiple_of(2)
                && height.is_multiple_of(2),
            "invalid decoded H.264 dimensions"
        );
        let mut rgba = vec![0; width * height * 4];
        yuv.write_rgba8(&mut rgba);
        Ok(Some(Frame::rgba(width as u32, height as u32, rgba)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // One 64x64 red picture, FFmpeg libaom-av1, -lag-in-frames 0 -f obu.
    pub(super) const RED_AV1: &[u8] = &[
        18, 0, 10, 10, 0, 0, 0, 2, 175, 255, 155, 95, 32, 8, 50, 21, 16, 0, 144, 0, 0, 2, 0, 0, 0,
        0, 235, 200, 110, 136, 17, 38, 197, 101, 55, 175, 164,
    ];

    fn packet(key: bool) -> Packet {
        let h = VideoHeader {
            width: 1920,
            height: 1080,
            key,
            ..Default::default()
        };
        let mut data = h.encode().to_vec();
        data.push(1);
        Packet {
            header: h,
            data,
            arrived: Instant::now(),
            captured: None,
        }
    }

    #[test]
    fn overflow_never_decodes_a_broken_chain() {
        let mut q = Queue::default();
        for i in 0..8 {
            assert!(!q.push(packet(i == 0)));
        }
        assert!(q.push(packet(false)));
        assert!(q.packets.is_empty() && q.waiting);
        assert_eq!(q.bytes, 0);
        assert!(!q.push(packet(false)));
        assert!(q.packets.is_empty());
        assert!(!q.push(packet(true)));
        assert_eq!(q.packets.len(), 1);
        assert!(!q.waiting);
        assert!(!q.retry);
        assert_eq!(q.stats.totals.submitted, 11);
        assert_eq!(q.stats.totals.dropped, 10);
        assert_eq!(q.stats.totals.errors, 0);
        assert_eq!(q.stats.totals.recovery, 1);
    }

    #[test]
    fn budget_requests_refresh_but_preserves_predictions_and_the_last_picture() {
        let mut q = Queue {
            fps: Some(60),
            ..Default::default()
        };
        let t = Instant::now();
        let ms = |n| t + Duration::from_millis(n);
        let at = |n| Packet {
            arrived: ms(n),
            ..packet(false)
        };
        assert!(!q.push(at(0)));
        assert!(!q.push(at(17)));
        assert!(q.push(at(34)));
        assert!(!q.push(at(51)));
        assert_eq!(q.packets.len(), 4);
        assert!(!q.waiting && !q.retry);
        assert_eq!(q.stats.totals.recovery, 1);
        assert!(!q.skip_output(t, ms(60))); // first image
        assert!(q.skip_output(ms(17), ms(65)));
        assert!(!q.skip_output(ms(34), ms(160))); // periodic progress
        q.fps = Some(30);
        assert!(!q.skip_output(ms(120), ms(165))); // new frame rate
        q.packets.clear();
        assert!(!q.skip_output(ms(100), ms(180))); // last static image
        assert_eq!((q.stats.totals.late, q.stats.totals.dropped), (1, 1));
    }

    #[test]
    fn backlog_age_cannot_backdate_the_recovery_throttle() {
        let mut q = Queue::default();
        for ms in [2000, 1960, 1920] {
            let request = q.push(Packet {
                arrived: Instant::now() - Duration::from_millis(ms),
                ..packet(false)
            });
            assert_eq!(request, ms == 1920);
        }
        let mut bad = packet(false);
        bad.data.clear();
        assert!(!q.push(bad));
        assert!(q.retry);
        assert_eq!(q.stats.totals.recovery, 1);
    }

    #[test]
    fn keyframe_supersedes_backlog_and_bad_packets_are_rejected() {
        let mut q = Queue::default();
        q.push(packet(true));
        q.push(packet(false));
        q.push(packet(true));
        assert_eq!(q.packets.len(), 1);
        let mut bad = packet(true);
        bad.data[3] = 255;
        assert!(q.push(bad));
        assert!(q.packets.is_empty());
        let mut wrong = packet(true);
        wrong.header.width += 1;
        assert!(!q.push(wrong));
        let mut empty = packet(true);
        empty.data.pop();
        assert!(!q.push(empty));
        assert_eq!(q.stats.totals.errors, 3);
        assert_eq!(q.stats.totals.dropped, 6);
    }

    fn lossless_key(stream: u8) -> Result<Packet> {
        use riv_hybrid::{Budget, NoVideo, Sender, Session, Size};
        let session = Session::new(1, Size::new(64, 64)?, 30, None)?;
        let key = Sender::new(session)
            .submit_framed(
                &vec![7; session.size().bytes()],
                Budget {
                    refresh: 500_000,
                    delta: 500_000,
                },
                false,
                &mut NoVideo,
            )?
            .context("missing synthetic key")?;
        let header = VideoHeader {
            codec: Codec::Riv,
            stream,
            seq: 7,
            key: true,
            width: 64,
            height: 64,
            ..Default::default()
        };
        let mut data = header.encode().to_vec();
        data.extend(key.data);
        let arrived = Instant::now() - Duration::from_millis(10);
        Ok(Packet {
            header,
            data,
            arrived,
            captured: arrived.checked_sub(Duration::from_millis(5)),
        })
    }

    #[test]
    fn synthetic_snapshots_are_validated_copies() -> Result<()> {
        let frame = Frame::rgba(1, 1, vec![1, 2, 3, 255]);
        let mut copy = frame.snapshot_rgba()?;
        copy[0] = 99;
        assert_eq!(frame.into_rgba()?, [1, 2, 3, 255]);
        assert!(Frame::rgba(1, 1, vec![1, 2, 3]).snapshot_rgba().is_err());
        Ok(())
    }

    #[test]
    fn handoff_is_not_presentation_and_a_late_frame_cannot_revive_a_stream() -> Result<()> {
        let (tx, rx) = std::sync::mpsc::channel();
        let video = Video::start(
            1,
            false,
            move |frame| tx.send(frame).unwrap(),
            || {},
            |_| {},
        )?;
        let other = Video::start(0, false, |_| {}, || {}, |_| {})?;
        let submit = || -> Result<Frame> {
            let p = lossless_key(1)?;
            video.submit_at(p.header, p.data, p.arrived, p.captured);
            Ok(rx.recv_timeout(Duration::from_secs(2))?)
        };
        let frame = submit()?;
        assert_eq!(&frame.snapshot_rgba()?[..4], &[7, 7, 7, 255]);
        assert_eq!((frame.width, frame.height), (64, 64));
        frame.deliver_rgba(|pixels| {
            assert_eq!(&pixels[..4], &[7, 7, 7, 255]);
            true
        })?;
        let s = video.sample();
        assert_eq!(
            (s.submitted, s.decoded, s.keyframes, s.fallback),
            (1, 1, 1, 1)
        );
        assert_eq!((s.dropped, s.presented, s.errors), (0, 0, 0));
        assert!(s.queue_ms.unwrap() >= 10. && s.decode_ms.is_some());
        assert_eq!(s.fps, 0.);
        assert_eq!(
            (s.present_ms, s.arrival_mean_ms, s.capture_mean_ms),
            (None, None, None)
        );
        assert_eq!(video.sample(), PlaybackStats::default());
        assert_eq!(other.sample(), PlaybackStats::default());

        let stale = submit()?;
        drop(video); // retired while a handoff was still outstanding
        assert!(stale.snapshot_rgba().is_err());
        stale.deliver_rgba(|_| panic!("delivered a retired frame"))?;
        assert_eq!(other.sample(), PlaybackStats::default());
        Ok(())
    }

    #[test]
    fn readback_failure_requests_recovery_without_double_counting() -> Result<()> {
        let (tx, rx) = std::sync::mpsc::channel();
        let (recover, request) = std::sync::mpsc::channel();
        let video = Video::start(
            0,
            false,
            move |frame| tx.send(frame).unwrap(),
            move || recover.send(()).unwrap(),
            |_| {},
        )?;
        let p = lossless_key(0)?;
        video.submit(p.header, p.data);
        let mut frame = rx.recv_timeout(Duration::from_secs(2))?;
        frame.height = 0;
        assert!(frame.deliver_rgba(|_| panic!("invalid image")).is_err());
        request.recv_timeout(Duration::from_secs(2))?;
        let stats = video.sample();
        assert_eq!((stats.dropped, stats.errors, stats.recovery), (1, 1, 1));
        assert_eq!((stats.fallback, stats.presented), (0, 0));
        Ok(())
    }

    #[test]
    fn consecutive_failed_riv_keys_report_once_per_stage_without_a_good_frame() -> Result<()> {
        use riv_hybrid::{Session, Size, Video as Layer};
        let (report, failures) = std::sync::mpsc::channel();
        let (recover, requests) = std::sync::mpsc::channel();
        let video = Video::start(
            0,
            false,
            |_| panic!("corrupt RIV record produced a picture"),
            move || {
                let _ = recover.send(());
            },
            move |failure| {
                let _ = report.send(failure);
            },
        )?;
        let size = Size::new(64, 64)?;
        let hybrid = Session::new(1, size, 30, Some(Layer::H264))?;
        let lossless = Session::new(2, size, 30, None)?;
        for (seq, session) in [(1, hybrid), (2, hybrid), (3, lossless)] {
            let header = VideoHeader {
                seq,
                codec: Codec::Riv,
                key: true,
                width: 64,
                height: 64,
                ..Default::default()
            };
            let mut packet = header.encode().to_vec();
            packet.extend(session.header());
            packet.push(0); // Valid session header but an incomplete record.
            video.submit(header, packet);
            // The worker reports failures before requesting another keyframe.
            requests.recv_timeout(Duration::from_secs(2))?;
        }
        let riv = |hybrid| DecodeFailure {
            codec: Codec::Riv,
            riv_hybrid: Some(hybrid),
        };
        assert_eq!(
            failures.try_iter().collect::<Vec<_>>(),
            [riv(true), riv(false)]
        );
        let stats = video.sample();
        assert_eq!((stats.errors, stats.decoded), (3, 0));
        assert_eq!(DecodeFailure::keyframe(Codec::Riv, &[0]).riv_hybrid, None);
        Ok(())
    }

    #[test]
    fn discard_and_readback_failure_are_distinct_and_recovery_is_local() -> Result<()> {
        let (tx, rx) = std::sync::mpsc::channel();
        let (request, requested) = std::sync::mpsc::channel();
        let video = Video::start(
            0,
            false,
            move |frame| tx.send(frame).unwrap(),
            move || request.send(()).unwrap(),
            |_| {},
        )?;
        for fail in [false, true] {
            let p = lossless_key(0)?;
            video.submit(p.header, p.data);
            let mut frame = rx.recv_timeout(Duration::from_secs(2))?;
            if fail {
                frame.width = u32::MAX;
                assert!(frame.deliver_rgba(|_| panic!("invalid readback")).is_err());
            }
        }
        requested.recv_timeout(Duration::from_secs(2))?;
        let s = video.sample();
        assert_eq!((s.decoded, s.dropped, s.errors, s.recovery), (2, 2, 1, 1));
        assert_eq!((s.fallback, s.presented), (0, 0));
        Ok(())
    }

    #[test]
    fn an_undecodable_recovery_keyframe_still_notifies_the_session() -> Result<()> {
        let (send, recv) = std::sync::mpsc::channel();
        let (retry, request) = std::sync::mpsc::channel();
        let video = Video::start(
            2,
            false,
            |frame| {
                frame.deliver_rgba(|_| true).unwrap();
            },
            move || {
                let _ = retry.send(());
            },
            move |failure| {
                let _ = send.send(failure.codec);
            },
        )?;
        for key in [false, true] {
            let h = VideoHeader {
                stream: 2,
                width: 320,
                height: 256,
                codec: Codec::Riv,
                key,
                ..Default::default()
            };
            let mut data = h.encode().to_vec();
            data.push(0);
            video.submit(h, data);
        }
        assert_eq!(recv.recv_timeout(Duration::from_secs(2))?, Codec::Riv);
        // The failed IDR was inside the 500 ms throttle; no further incoming
        // packet should be needed to recover from a static desktop.
        request.recv_timeout(Duration::from_secs(2))?;
        request.recv_timeout(Duration::from_secs(2))?;
        let s = video.sample();
        assert_eq!((s.errors, s.recovery, s.dropped), (1, 2, 2));
        assert_eq!(s.decoded, 0);
        let p = lossless_key(2)?;
        video.submit(p.header, p.data);
        let deadline = Instant::now() + Duration::from_secs(2);
        while video.inbox.queue.lock().unwrap().stats.totals.fallback == 0 {
            ensure!(Instant::now() < deadline, "decoder did not recover");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(video.sample().decoded, 1);
        Ok(())
    }
}
