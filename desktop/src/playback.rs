//! Session bridge. Native presenters report size changes and small, optional
//! toolbar color samples; only the fallback hands GPUI full decoded images.
use airhand_link::{
    Problem,
    controller::{CaptureClockSync, SessionEvent, SessionUi, UiClosed, policy::Retry},
};
use airhand_player::{DecodeFailure, Frame, PlaybackStats, Video, audio::Audio};
use airhand_proto::MAX_STREAMS;
use airhand_proto::media::{Kind, VideoHeader};
use airhand_proto::session::Codec;
use async_channel::{Receiver, Sender, TrySendError};
use gpui_kit::{RenderImage, Window};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

#[cfg(windows)]
mod composition;
mod output;
mod overlay;
use output::Feed;
pub use output::{Demand, Mirror, THUMBNAIL_FPS, Thumbnail};
use overlay::Glass;
pub(crate) use overlay::sample_image;

#[cfg(target_os = "macos")]
use airhand_player::metal as native;
#[cfg(windows)]
use airhand_player::presenter as native;
#[cfg(target_os = "linux")]
use airhand_player::x11 as native;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureDevice {
    Microphone,
    #[cfg(windows)]
    Camera,
}

pub enum SessionUpdate {
    Event(Box<SessionEvent>),
    PictureReady(u8, Arc<PictureSlot>),
    Backdrop(
        u8,
        Arc<PictureSlot>,
        airhand_player::overlay::Overlay,
        Vec<u8>,
    ),
    RequestKeyframe(u8, Arc<PictureSlot>),
    UnsupportedCodec(u8, Arc<PictureSlot>, DecodeFailure),
    Cursor {
        packet: Vec<u8>,
        _budget: OwnedSemaphorePermit,
    },
    OutputChanged {
        stream: u8,
        joined: bool,
    },
    CaptureFailed {
        device: CaptureDevice,
        generation: u32,
        error: String,
    },
    AudioOutputFailed(u64),
}

/// Closing is a separate latch, never a command behind a backlog. A dead
/// session must wake the view even if a capture callback still owns a sender.
#[derive(Clone)]
struct Updates {
    tx: Sender<SessionUpdate>,
    end: Arc<Mutex<Option<SessionEvent>>>,
}

pub struct Inbox {
    rx: Receiver<SessionUpdate>,
    end: Arc<Mutex<Option<SessionEvent>>>,
}

impl Updates {
    fn channel(limit: usize) -> (Self, Inbox) {
        let (tx, rx) = async_channel::bounded(limit);
        let end = Arc::default();
        (
            Self {
                tx,
                end: Arc::clone(&end),
            },
            Inbox { rx, end },
        )
    }

    fn post(&self, update: SessionUpdate) -> Result<(), UiClosed> {
        match self.tx.try_send(update) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => {
                // A reliable event (e.g. a permission change) cannot just be
                // skipped. Fail the session instead of continuing out of sync.
                Err(self.overflow())
            }
            Err(TrySendError::Closed(_)) => Err(UiClosed),
        }
    }

    fn overflow(&self) -> UiClosed {
        self.close(SessionEvent::closed(Problem::SessionEnded));
        UiClosed
    }

    fn close(&self, event: SessionEvent) {
        let mut end = self.end.lock().unwrap();
        if end.is_none()
            || matches!(
                event,
                SessionEvent::Closed {
                    recovery: Retry::Stop,
                    ..
                }
            )
        {
            *end = Some(event);
        }
        self.tx.close();
    }
}

impl Inbox {
    pub async fn next(&self) -> SessionUpdate {
        let item = self.rx.recv().await;
        if !self.rx.is_closed()
            && let Ok(update) = item
        {
            return update;
        }
        SessionUpdate::Event(Box::new(
            self.end
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| SessionEvent::closed(Problem::SessionEnded)),
        ))
    }
}

pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub image: Option<Arc<RenderImage>>,
}

/// A notification owns the slot, not a full frame. Replacing a decoder also
/// replaces its slot, even when a new monitor reuses the same stream number.
#[derive(Default)]
pub struct PictureSlot {
    latest: Mutex<Option<Picture>>,
    // Only needed when an opaque native child would cover a GPUI overlay.
    local_overlay: AtomicBool,
}

impl PictureSlot {
    fn post(self: &Arc<Self>, tx: &Updates, stream: u8, picture: Picture) -> bool {
        let mut slot = self.latest.lock().unwrap();
        if slot.replace(picture).is_none()
            && tx
                .post(SessionUpdate::PictureReady(stream, self.clone()))
                .is_err()
        {
            slot.take();
            return false;
        }
        true
    }

    fn take(self: &Arc<Self>, notification: &Arc<Self>) -> Option<Picture> {
        if !Arc::ptr_eq(self, notification) {
            return None;
        }
        self.latest.lock().unwrap().take()
    }
}

pub struct Surface {
    presenter: Option<native::Presenter>,
    #[cfg(target_os = "linux")]
    underlay: Option<airhand_player::wayland::Presenter>,
    #[cfg(windows)]
    layer: Option<composition::Layer>,
    pub picture: Option<Picture>,
    pending: Arc<PictureSlot>,
    // Full picture bounds and the number of pixels above the video viewport.
    placed: Option<([i32; 4], i32)>,
    glass: Glass,
}

impl Surface {
    pub fn new(window: &Window, _single_fit: bool) -> Self {
        #[cfg(windows)]
        let layer = composition::Layer::new(window)
            .map_err(|e| tracing::debug!("using HWND video fallback: {e:#}"))
            .ok();
        let create = native::Presenter::new;
        #[cfg(windows)]
        let create = if layer.is_some() {
            native::Presenter::composited
        } else {
            create
        };
        let presenter = {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            HasWindowHandle::window_handle(window)
                .ok()
                .and_then(|handle| {
                    let parent = match handle.as_raw() {
                        #[cfg(windows)]
                        RawWindowHandle::Win32(win) => win.hwnd.get(),
                        #[cfg(target_os = "macos")]
                        RawWindowHandle::AppKit(app) => app.ns_view.as_ptr() as isize,
                        #[cfg(target_os = "linux")]
                        RawWindowHandle::Xlib(x) => isize::try_from(x.window).ok()?,
                        #[cfg(target_os = "linux")]
                        RawWindowHandle::Xcb(x) => x.window.get() as isize,
                        _ => return None,
                    };
                    // SAFETY: called from the GPUI window's own UI thread. Surface
                    // belongs to the view, never to a session task or the decoder.
                    unsafe { create(parent) }
                        .map_err(|e| tracing::warn!("using GPUI video output: {e:#}"))
                        .ok()
                })
        };
        #[cfg(target_os = "linux")]
        let underlay = if _single_fit
            && std::env::var_os("AIRHAND_VIDEO_READBACK").as_deref() != Some("1".as_ref())
        {
            use raw_window_handle::{
                HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle,
            };
            match (
                window.display_handle(),
                HasWindowHandle::window_handle(window),
            ) {
                (Ok(display), Ok(view)) => match (display.as_raw(), view.as_raw()) {
                    (RawDisplayHandle::Wayland(d), RawWindowHandle::Wayland(w)) => {
                        // SAFETY: the view owns this presenter. Its drop
                        // retires even the worker's sink before GPUI exits.
                        unsafe { airhand_player::wayland::Presenter::new(d, w) }
                            .map_err(|e| tracing::debug!("using GPUI on Wayland: {e:#}"))
                            .ok()
                    }
                    _ => None,
                },
                _ => None,
            }
        } else {
            None
        };
        Self {
            presenter,
            #[cfg(target_os = "linux")]
            underlay,
            #[cfg(windows)]
            layer,
            picture: None,
            pending: Arc::default(),
            placed: None,
            glass: Glass::default(),
        }
    }

    #[cfg(target_os = "linux")]
    pub fn underlay_visible(&self) -> bool {
        self.underlay.is_some() && self.picture.as_ref().is_some_and(|p| p.image.is_none())
    }

    // A subsurface isn't clipped by GPUI. Retire it before switching to
    // a layout that would require clipping, even on a static picture.
    #[cfg(target_os = "linux")]
    pub fn position_underlay(&mut self, rect: Option<[i32; 4]>, cx: &mut gpui_kit::App) -> bool {
        let Some(presenter) = &mut self.underlay else {
            return false;
        };
        if self.picture.is_none() {
            return false;
        }
        if let Some(driver) = presenter.take_driver() {
            cx.spawn(async move |cx| {
                while let Some(delay) = driver.tick() {
                    cx.background_executor().timer(delay).await;
                }
            })
            .detach();
        }
        if !rect.is_some_and(|r| presenter.place(r)) {
            let lost = self.underlay_visible();
            self.underlay = None;
            self.placed = None;
            if lost {
                self.picture = None;
            }
            return lost;
        }
        false
    }

    /// True once when losing a native-only picture. A static host will not
    /// produce another frame unless the session asks for one.
    pub fn place(&mut self, rect: Option<[i32; 4]>, viewport_top: i32) -> bool {
        let rect = rect.filter(|[_, _, w, h]| *w > 0 && *h > 0);
        // A software image can replace a native frame at identical bounds.
        // Hide the old visual in that case, and rebind when D3D comes back.
        #[cfg(windows)]
        let rect = rect.filter(|_| {
            self.layer.is_none()
                || (self.presenter.is_some()
                    && self.picture.as_ref().is_some_and(|p| p.image.is_none()))
        });
        let placement = rect.map(|r| (r, (viewport_top - r[1]).clamp(0, r[3])));
        if placement == self.placed {
            return false;
        }
        self.placed = placement;
        if let Some(p) = &mut self.presenter {
            match rect {
                Some([x, y, w, h]) => {
                    if let Err(e) = p.place(x, y, w as u32, h as u32) {
                        tracing::warn!("native layout: {e:#}");
                        self.presenter = None;
                    }
                }
                None => p.hide(),
            }
        }
        #[cfg(windows)]
        if let Some(layer) = &mut self.layer {
            if let (Some(p), Some((rect, clip_top))) = (&self.presenter, placement) {
                if let Err(e) = layer.place(p, rect, clip_top) {
                    tracing::warn!("native composition: {e:#}");
                    layer.hide();
                    self.presenter = None;
                }
            } else {
                layer.hide();
            }
        }
        #[cfg(target_os = "linux")]
        if self.underlay_visible() {
            return false;
        }
        if self.presenter.is_none() && self.picture.as_ref().is_some_and(|p| p.image.is_none()) {
            self.picture = None;
            return true;
        }
        false
    }

    pub fn retire(mut self, window: &mut Window) {
        self.place(None, 0);
        #[cfg(windows)]
        if let Some(layer) = self.layer.take() {
            layer.remove(window);
        }
        self.replace(None, window);
    }

    fn replace(&mut self, picture: Option<Picture>, window: &mut Window) {
        if let Some(image) = self.picture.take().and_then(|p| p.image) {
            let _ = window.drop_image(image);
        }
        self.picture = picture;
    }

    pub fn receive(&mut self, slot: Arc<PictureSlot>, window: &mut Window) {
        if let Some(picture) = self.pending.take(&slot) {
            let native = self.presenter.is_some();
            #[cfg(target_os = "linux")]
            let native = native || self.underlay.is_some();
            if picture.image.is_some() || native {
                self.replace(Some(picture), window);
            }
        }
    }

    pub fn owns(&self, slot: &Arc<PictureSlot>) -> bool {
        Arc::ptr_eq(&self.pending, slot)
    }

    /// Metal, X11 and legacy HWND children sit *above* GPUI. Use the
    /// existing image fallback for the duration of annotation on those
    /// presenters only. A static desktop needs one frame on entry.
    pub fn set_local_overlay(&self, active: bool) -> bool {
        #[cfg(windows)]
        if self.layer.is_some() {
            return false;
        }
        // Includes the Wayland underlay, which is already below GPUI.
        if self.presenter.is_none() || self.pending.local_overlay.load(Ordering::Relaxed) == active
        {
            return false;
        }
        self.pending.local_overlay.store(active, Ordering::Relaxed);
        active && self.picture.as_ref().is_some_and(|p| p.image.is_none())
    }

    #[cfg(any(windows, target_os = "linux"))]
    pub fn assignment(&self) -> Arc<PictureSlot> {
        self.pending.clone()
    }

    #[cfg(windows)]
    pub fn gpu(&self) -> Option<bool> {
        if self.picture.as_ref()?.image.is_some() {
            return Some(false);
        }
        self.presenter.as_ref()?.sink().last_frame_gpu()
    }

    fn output(&self, stream: u8, tx: Updates) -> impl Fn(Frame) + Send + 'static + use<> {
        let sink = self.presenter.as_ref().map(|p| p.sink());
        #[cfg(target_os = "linux")]
        let wayland = self.underlay.as_ref().map(|p| p.sink());
        #[cfg(not(windows))]
        let sampler = self.glass.sampler.clone();
        let pending = self.pending.clone();
        let last_native_size = std::cell::Cell::new(None);
        move |frame| {
            let (width, height) = (frame.width, frame.height);
            let result = match &sink {
                Some(_) if pending.local_overlay.load(Ordering::Relaxed) => Err(frame),
                Some(sink) => {
                    #[cfg(not(windows))]
                    sampler.offer(&frame);
                    sink.submit(frame)
                }
                #[cfg(target_os = "linux")]
                None if wayland.is_some() => wayland.as_ref().unwrap().submit(frame),
                None => Err(frame),
            };
            let frame = match result {
                Ok(()) => {
                    let size = Some((width, height));
                    if last_native_size.get() != size
                        && pending.post(
                            &tx,
                            stream,
                            Picture {
                                width,
                                height,
                                image: None,
                            },
                        )
                    {
                        last_native_size.set(size);
                    }
                    return;
                }
                Err(frame) => frame,
            };
            last_native_size.set(None);
            if let Err(e) = frame.deliver_rgba(|rgba| {
                let Some(image) = image::RgbaImage::from_raw(width, height, rgba) else {
                    return false;
                };
                pending.post(
                    &tx,
                    stream,
                    Picture {
                        width,
                        height,
                        image: Some(crate::ui::render_image(image)),
                    },
                )
            }) {
                tracing::warn!("stream {stream} video readback: {e:#}");
            }
        }
    }
}

// A tab move replaces only the window-bound sink. The decoder, output
// subscriptions and stream sequence gate all survive. Never hold this lock
// while presenting or reading back a frame.
type Present = Box<dyn Fn(Frame) + Send>;

struct Destination {
    slot: Arc<PictureSlot>,
    replacement: Option<Present>,
}

struct Stream {
    first_seq: Option<u32>,
    // Encoder announcements are optional. Show the actual incoming codec,
    // not the requested one, and forget it when this assignment is retired.
    codec: Option<Codec>,
    video: Video,
    feed: Arc<Feed>,
    destination: Arc<Mutex<Destination>>,
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.feed.retire();
    }
}

#[derive(Default)]
struct Sound {
    generation: u64,
    device: Option<Audio>,
}

pub struct Media {
    tx: Updates,
    cursor_budget: Arc<Semaphore>,
    video: [Mutex<Option<Stream>>; MAX_STREAMS as usize],
    audio: Mutex<Sound>,
    clock: Mutex<Option<CaptureClockSync>>,
}

impl Media {
    pub fn channel(limit: usize) -> (Arc<Self>, Inbox) {
        let (tx, rx) = Updates::channel(limit);
        (
            Arc::new(Self {
                tx,
                // Cursor images use a slot protocol; silently evicting one
                // invalidates later references. Bound bytes as well as count.
                cursor_budget: Arc::new(Semaphore::new(12 * 1024 * 1024)),
                video: Default::default(),
                audio: Default::default(),
                clock: Default::default(),
            }),
            rx,
        )
    }

    pub fn start_decoder(
        &self,
        stream: u8,
        surface: &Surface,
        first_seq: Option<u32>,
        fps: u8,
    ) -> anyhow::Result<()> {
        let output = self
            .video
            .get(stream as usize)
            .ok_or_else(|| anyhow::anyhow!("invalid video stream {stream}"))?;
        let gpu = surface.presenter.is_some();
        #[cfg(target_os = "linux")]
        let gpu = (gpu && airhand_player::x11::available())
            || surface.underlay.as_ref().is_some_and(|p| p.dma);
        let destination = Arc::new(Mutex::new(Destination {
            slot: surface.pending.clone(),
            replacement: None,
        }));
        let recover = self.tx.clone();
        let recovery_slot = destination.clone();
        let unsupported = self.tx.clone();
        let slot = destination.clone();
        let feed = Feed::new(stream, self.tx.clone());
        #[cfg(feature = "loopback-bench")]
        if stream == 0
            && std::env::var_os("AIRHAND_QPC_BENCH_V1").is_some()
            && std::env::var_os("AIRHAND_BENCH_MIRROR").as_deref() == Some("1".as_ref())
        {
            // Exercise real readback + conversion, without a second window
            // or USB device. The subscription ends with this stream.
            let mut mirror = feed.mirror().expect("first mirror");
            tokio::spawn(async move {
                while mirror.rx.changed().await.is_ok() {
                    if mirror.rx.borrow_and_update().is_some() {
                        tracing::info!(target: "airhand_frames", "loopback mirror frame");
                    }
                }
            });
        }
        let mut sink: Present = Box::new(surface.output(stream, self.tx.clone()));
        let target = destination.clone();
        let present = feed.presenter(move |frame| {
            if let Some(next) = target.lock().unwrap().replacement.take() {
                sink = next;
            }
            sink(frame);
        });
        let video = Video::start(
            stream,
            gpu && std::env::var_os("AIRHAND_VIDEO_READBACK").as_deref() != Some("1".as_ref()),
            present,
            move || {
                let _ = recover.post(SessionUpdate::RequestKeyframe(
                    stream,
                    recovery_slot.lock().unwrap().slot.clone(),
                ));
            },
            move |failure| {
                let _ = unsupported.post(SessionUpdate::UnsupportedCodec(
                    stream,
                    slot.lock().unwrap().slot.clone(),
                    failure,
                ));
            },
        )?;
        video.set_frame_rate(fps);
        *output.lock().unwrap() = Some(Stream {
            first_seq,
            codec: None,
            video,
            feed,
            destination,
        });
        Ok(())
    }

    pub fn move_surface(&self, stream: u8, surface: &Surface) {
        let slot = self.video[stream as usize].lock().unwrap();
        if let Some(active) = slot.as_ref() {
            *active.destination.lock().unwrap() = Destination {
                slot: surface.pending.clone(),
                replacement: Some(Box::new(surface.output(stream, self.tx.clone()))),
            };
        }
    }

    pub fn set_frame_rate(&self, fps: u8) {
        for stream in &self.video {
            if let Some(stream) = stream.lock().unwrap().as_ref() {
                stream.video.set_frame_rate(fps);
            }
        }
    }

    pub fn stop_decoder(&self, stream: u8) {
        if let Some(slot) = self.video.get(stream as usize) {
            slot.lock().unwrap().take();
        }
    }

    pub fn sample(&self, stream: u8) -> Option<(Option<Codec>, PlaybackStats)> {
        let slot = self.video.get(stream as usize)?.lock().unwrap();
        let stream = slot.as_ref()?;
        Some((stream.codec, stream.video.sample()))
    }

    /// A capture worker can only report its own failure, not post arbitrary
    /// session updates or retain the decoder/audio state across reconnects.
    pub fn capture_error_handler(
        &self,
        device: CaptureDevice,
        generation: u32,
    ) -> impl Fn(String) + Send + Sync + 'static + use<> {
        let tx = self.tx.clone();
        move |error| {
            let _ = tx.post(SessionUpdate::CaptureFailed {
                device,
                generation,
                error,
            });
        }
    }

    pub fn clock_sync(&self) -> Option<CaptureClockSync> {
        *self.clock.lock().unwrap()
    }

    pub fn audio(&self, generation: u64) -> bool {
        self.audio.lock().unwrap().generation == generation
    }

    pub fn set_audio(self: &Arc<Self>, enabled: bool) {
        let generation = {
            let mut sound = self.audio.lock().unwrap();
            sound.generation = sound.generation.wrapping_add(1);
            sound.device = None;
            sound.generation
        };
        if !enabled {
            return;
        }
        let weak = Arc::downgrade(self);
        let fail = self.tx.clone();
        tokio::task::spawn_blocking(move || {
            let opened = Audio::new(move || {
                let _ = fail.post(SessionUpdate::AudioOutputFailed(generation));
            });
            if let Some(media) = weak.upgrade() {
                let mut sound = media.audio.lock().unwrap();
                if sound.generation != generation {
                    return;
                }
                match opened {
                    Ok(audio) => {
                        sound.device = Some(audio);
                    }
                    Err(e) => {
                        tracing::warn!("audio output: {e:#}");
                        let _ = media.tx.post(SessionUpdate::AudioOutputFailed(generation));
                    }
                }
            }
        });
    }
}

impl SessionUi for Media {
    fn capture_clock_sync(&self, sync: Option<CaptureClockSync>) {
        *self.clock.lock().unwrap() = sync;
    }

    fn native_video_at(
        &self,
        header: &VideoHeader,
        packet: Vec<u8>,
        arrived: Instant,
        captured: Option<Instant>,
    ) -> Result<(), Vec<u8>> {
        if let Some(slot) = self.video.get(header.stream as usize)
            && let Some(stream) = slot.lock().unwrap().as_mut()
            && in_selection(stream.first_seq, header.seq)
        {
            stream.codec = Some(header.codec);
            stream.video.submit_at(*header, packet, arrived, captured);
        }
        // Even retired streams need their in-flight frames acknowledged.
        Ok(())
    }

    fn packet(&self, packet: Vec<u8>) -> Result<(), UiClosed> {
        if self.tx.tx.is_closed() {
            return Err(UiClosed);
        }
        match Kind::of(&packet) {
            Some(Kind::Cursor) => {
                let bytes = u32::try_from(packet.capacity()).map_err(|_| self.tx.overflow())?;
                let permit = self
                    .cursor_budget
                    .clone()
                    .try_acquire_many_owned(bytes)
                    .map_err(|_| self.tx.overflow())?;
                return self.tx.post(SessionUpdate::Cursor {
                    packet,
                    _budget: permit,
                });
            }
            Some(Kind::Audio) => {
                if let Some(audio) = self.audio.lock().unwrap().device.as_ref() {
                    audio.submit(packet);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn event(&self, event: SessionEvent) -> Result<(), UiClosed> {
        if matches!(event, SessionEvent::Closed { .. }) {
            self.tx.close(event);
            Ok(())
        } else {
            self.tx.post(SessionUpdate::Event(Box::new(event)))
        }
    }
}

fn in_selection(first: Option<u32>, seq: u32) -> bool {
    first.is_none_or(|first| seq.wrapping_sub(first) < (1 << 31))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picture(width: u32) -> Picture {
        Picture {
            width,
            height: 1,
            image: None,
        }
    }

    #[test]
    fn streams_coalesce_separately_and_ignore_retired_decoders() {
        let (tx, Inbox { rx, .. }) = Updates::channel(3);
        let a = Arc::new(PictureSlot::default());
        let b = Arc::new(PictureSlot::default());
        let replacement = Arc::new(PictureSlot::default());
        a.post(&tx, 0, picture(1));
        b.post(&tx, 1, picture(2));
        a.post(&tx, 0, picture(3));
        replacement.post(&tx, 1, picture(4));
        let SessionUpdate::PictureReady(0, first) = rx.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!(a.take(&first).unwrap().width, 3);
        let SessionUpdate::PictureReady(1, old) = rx.try_recv().unwrap() else {
            panic!()
        };
        assert!(replacement.take(&old).is_none());
        let SessionUpdate::PictureReady(1, current) = rx.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!(replacement.take(&current).unwrap().width, 4);
        assert!(rx.is_empty());
    }

    #[test]
    fn packets_and_recovery_are_routed_to_their_own_stream() {
        let (media, Inbox { rx, .. }) = Media::channel(4);
        let surface = || Surface {
            presenter: None,
            #[cfg(target_os = "linux")]
            underlay: None,
            #[cfg(windows)]
            layer: None,
            picture: None,
            pending: Arc::default(),
            placed: None,
            glass: Glass::default(),
        };
        let (mut a, b) = (surface(), surface());
        a.picture = Some(picture(1));
        assert!(a.place(Some([0, 0, 640, 480]), 0));
        assert!(a.picture.is_none());
        assert!(!a.place(Some([0, 0, 640, 480]), 0));
        assert!(media.start_decoder(MAX_STREAMS, &a, None, 60).is_err());
        media.start_decoder(0, &a, Some(5), 60).unwrap();
        media.start_decoder(1, &b, None, 60).unwrap();
        // A delta before the first keyframe requests recovery synchronously;
        // no display, platform decoder or valid compressed image is required.
        let delta = |stream, seq| {
            let header = VideoHeader {
                stream,
                seq,
                width: 16,
                height: 16,
                ..Default::default()
            };
            let mut packet = header.encode().to_vec();
            packet.push(1);
            media
                .native_video_at(&header, packet, Instant::now(), None)
                .unwrap();
        };
        delta(0, 4);
        delta(1, 1);
        assert!(
            matches!(rx.try_recv(), Ok(SessionUpdate::RequestKeyframe(1, slot)) if b.owns(&slot) && !a.owns(&slot))
        );
        assert_eq!(media.sample(0).unwrap(), (None, PlaybackStats::default()));
        let (codec, stats) = media.sample(1).unwrap();
        assert_eq!(codec, Some(VideoHeader::default().codec));
        assert_eq!(stats.recovery, 1);
        assert_eq!(media.sample(1).unwrap().1, PlaybackStats::default());
        media.stop_decoder(1);
        assert!(media.sample(1).is_none());
        assert!(media.sample(MAX_STREAMS).is_none());
        delta(1, 2);
        delta(MAX_STREAMS, 3);
        // A move rebinds native output without resetting the sequence gate,
        // losing the decoder, or breaking a concurrent pop-out.
        let mirror = media.mirror(0).unwrap();
        assert!(matches!(
            rx.try_recv(),
            Ok(SessionUpdate::OutputChanged { joined: true, .. })
        ));
        let moved = surface();
        media.move_surface(0, &moved);
        assert!(!mirror.rx.is_closed());
        delta(0, 4);
        assert!(rx.try_recv().is_err());
        delta(0, 5);
        assert!(
            matches!(rx.try_recv(), Ok(SessionUpdate::RequestKeyframe(0, slot)) if moved.owns(&slot) && !a.owns(&slot))
        );
        assert!(rx.is_empty());
    }

    #[test]
    fn capture_error_callback_keeps_only_the_channel_and_its_generation() {
        let (media, Inbox { rx, .. }) = Media::channel(1);
        let weak = Arc::downgrade(&media);
        let failed = media.capture_error_handler(CaptureDevice::Microphone, 42);
        drop(media);
        assert!(weak.upgrade().is_none());
        failed("unavailable".into());
        assert!(matches!(rx.try_recv(), Ok(SessionUpdate::CaptureFailed {
            device: CaptureDevice::Microphone, generation: 42, error
        }) if error == "unavailable"));
        drop(rx);
        failed("late".into());
    }

    #[tokio::test]
    async fn cursor_backlog_is_bounded_and_a_final_reason_overrides_overflow() {
        let (media, inbox) = Media::channel(8);
        let packet = airhand_proto::media::cursor_packet(&airhand_proto::media::CursorState {
            visibility: airhand_proto::session::CursorVisibility::Shown,
            shape: None,
        });
        let available = media.cursor_budget.available_permits();
        let _held = media
            .cursor_budget
            .try_acquire_many((available - packet.len()) as u32)
            .unwrap();
        media.packet(packet.clone()).unwrap();
        assert!(media.packet(packet).is_err());
        media.event(SessionEvent::closed(Problem::Kicked)).unwrap();
        let SessionUpdate::Event(event) = inbox.next().await else {
            panic!()
        };
        assert!(matches!(
            *event,
            SessionEvent::Closed {
                reason: Problem::Kicked,
                recovery: Retry::Stop
            }
        ));
    }

    #[tokio::test]
    async fn terminal_update_bypasses_a_full_mailbox_and_live_capture_senders() {
        for kicked in [false, true] {
            let (media, inbox) = Media::channel(1);
            let callback = media.capture_error_handler(CaptureDevice::Microphone, 1);
            callback("device stopped".into());
            if kicked {
                media.event(SessionEvent::closed(Problem::Kicked)).unwrap();
            } else {
                assert!(
                    media
                        .event(SessionEvent::ViewOnly {
                            on: true,
                            locked: true
                        })
                        .is_err()
                );
            }
            drop(media);
            let SessionUpdate::Event(event) = inbox.next().await else {
                panic!()
            };
            assert!(matches!(*event, SessionEvent::Closed { reason, recovery }
                if (recovery == Retry::Stop) == kicked && (reason == Problem::Kicked) == kicked));
            callback("late error".into());
        }
    }

    #[test]
    fn application_first_frame_is_inclusive_and_wrap_safe() {
        assert!(in_selection(None, 0));
        assert!(!in_selection(Some(0), u32::MAX));
        assert!(in_selection(Some(42), 42));
        assert!(in_selection(Some(u32::MAX), 0));
    }
}
