//! Optional consumers of the same decoded frame. Normal playback goes
//! straight to the native sink without GPU readback or a frame copy.
use super::{Frame, Media, RenderImage, SessionUpdate, Updates};
use airhand_host::runtime::screen::{SCREEN_FPS, Screen};
use airhand_proto::session::CameraState;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::sync::watch;

type Image = Option<Arc<RenderImage>>;

#[derive(Clone, Copy, Default, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum Demand {
    #[default]
    None,
    Thumbnail,
    Full,
}

pub const THUMBNAIL_FPS: u8 = 8;

/// All overviews share one small, rate-limited image per decoder. This is
/// independent of the full-rate pop-out and the USB screen reader.
pub struct Thumbnail {
    pub rx: watch::Receiver<Image>,
    feed: Weak<Feed>,
}

impl Drop for Thumbnail {
    fn drop(&mut self) {
        let Some(feed) = self.feed.upgrade() else {
            return;
        };
        let mut state = feed.outputs.lock().unwrap();
        if let Some((_, viewers)) = &mut state.thumbnail {
            *viewers -= 1;
            if *viewers == 0 {
                state.thumbnail = None;
                drop(state);
                feed.changed(false);
            }
        }
    }
}

/// The single pop-out window for one display owns the subscription.
pub struct Mirror {
    pub rx: watch::Receiver<Image>,
    feed: Weak<Feed>,
}

impl Drop for Mirror {
    fn drop(&mut self) {
        // A task awaiting changed() may have cloned rx. Only the window's
        // Mirror owns the lease; task cleanup must not keep video running.
        if let Some(feed) = self.feed.upgrade()
            && feed.outputs.lock().unwrap().mirror.take().is_some()
        {
            feed.changed(false);
        }
    }
}

/// Scoped to a single assignment of a stream number. Retiring the decoder
/// closes the pop-out and unplugs the virtual screen. A reused stream
/// can never feed a window or recording opened for the previous display.
pub(super) struct Feed {
    stream: u8,
    updates: Updates,
    outputs: Mutex<Outputs>,
}

#[derive(Default)]
struct Outputs {
    mirror: Option<Arc<watch::Sender<Image>>>,
    thumbnail: Option<(Arc<watch::Sender<Image>>, usize)>,
    screen: Option<Screen>,
    // A new generation for each OBS open, even on the same plugged device.
    reader: Option<Arc<()>>,
    closed: bool,
}

struct Preview {
    frame: Frame,
    mirror: Option<Weak<watch::Sender<Image>>>,
    thumbnail: Option<Weak<watch::Sender<Image>>>,
    reader: Option<Weak<()>>,
}

impl Outputs {
    fn preview(&self, frame: &Frame) -> Option<Preview> {
        // Don't pin a DXVA lease or force a RIV copy-on-write for an idle
        // virtual camera. Reader activation requests a fresh static frame.
        (self.mirror.is_some() || self.reader.is_some() || self.thumbnail.is_some()).then(|| {
            Preview {
                frame: frame.preview(),
                mirror: self.mirror.as_ref().map(Arc::downgrade),
                thumbnail: self.thumbnail.as_ref().map(|(tx, _)| Arc::downgrade(tx)),
                reader: self.reader.as_ref().map(Arc::downgrade),
            }
        })
    }
}

impl Feed {
    pub(super) fn new(stream: u8, updates: Updates) -> Arc<Self> {
        Arc::new(Self {
            stream,
            updates,
            outputs: Mutex::default(),
        })
    }

    fn changed(&self, joined: bool) {
        let _ = self.updates.post(SessionUpdate::OutputChanged {
            stream: self.stream,
            joined,
        });
    }

    pub(super) fn mirror(self: &Arc<Self>) -> Option<Mirror> {
        let mut state = self.outputs.lock().unwrap();
        if state.closed || state.mirror.is_some() {
            return None;
        }
        let (tx, rx) = watch::channel(None);
        state.mirror = Some(Arc::new(tx));
        drop(state);
        self.changed(true);
        Some(Mirror {
            rx,
            feed: Arc::downgrade(self),
        })
    }

    fn thumbnail(self: &Arc<Self>) -> Option<Thumbnail> {
        let mut state = self.outputs.lock().unwrap();
        if state.closed {
            return None;
        }
        let (tx, viewers) = state
            .thumbnail
            .get_or_insert_with(|| (Arc::new(watch::channel(None).0), 0));
        *viewers += 1;
        let first = *viewers == 1;
        let rx = tx.subscribe();
        drop(state);
        if first {
            self.changed(true);
        }
        Some(Thumbnail {
            rx,
            feed: Arc::downgrade(self),
        })
    }

    fn demand(&self) -> Demand {
        let state = self.outputs.lock().unwrap();
        if state.mirror.is_some() || state.reader.is_some() {
            Demand::Full
        } else if state.thumbnail.is_some() {
            Demand::Thumbnail
        } else {
            Demand::None
        }
    }

    pub(super) fn retire(&self) {
        // A decode or readback already in progress may still hold a strong
        // reference. Window lifetime must not depend on its completion.
        let mut state = self.outputs.lock().unwrap();
        let old = std::mem::take(&mut *state);
        state.closed = true;
        drop(state);
        if old.mirror.is_some() || old.screen.is_some() || old.thumbnail.is_some() {
            self.changed(false);
        }
    }

    pub(super) fn presenter<F: FnMut(Frame) + Send + 'static>(
        self: &Arc<Self>,
        mut present: F,
    ) -> impl FnMut(Frame) + Send + 'static + use<F> {
        let (latest, rx) = async_channel::bounded::<Preview>(1);
        let mut start = Some(rx);
        let target = Arc::downgrade(self);
        move |frame: Frame| {
            let Some(feed) = target.upgrade() else { return };
            // Only the main sink owns the ticket. Submit before even waking
            // the reader, and never make the next submit wait for its copy.
            let preview = feed.outputs.lock().unwrap().preview(&frame);
            present(frame);
            let Some(preview) = preview else { return };
            if let Some(rx) = start.take() {
                let target = target.clone();
                if let Err(error) = airhand_player::spawn_presenter(feed.stream, move || {
                    let mut next = Instant::now();
                    let mut next_thumbnail = next;
                    while let Ok(mut preview) = rx.recv_blocking() {
                        let only_thumbnail = preview.mirror.is_none() && preview.reader.is_none();
                        if preview.mirror.is_none()
                            && let Some(delay) =
                                (if only_thumbnail { next_thumbnail } else { next })
                                    .checked_duration_since(Instant::now())
                        {
                            std::thread::sleep(delay);
                            if let Ok(newer) = rx.try_recv() {
                                preview = newer;
                            }
                        }
                        let Some(feed) = target.upgrade() else { break };
                        let now = Instant::now();
                        next = now + Duration::from_secs(1) / SCREEN_FPS;
                        if preview.thumbnail.is_some() {
                            if now < next_thumbnail
                                && (preview.mirror.is_some() || preview.reader.is_some())
                            {
                                preview.thumbnail = None;
                            } else {
                                next_thumbnail =
                                    now + Duration::from_secs(1) / u32::from(THUMBNAIL_FPS);
                            }
                        }
                        feed.copy(preview);
                    }
                }) {
                    feed.updates.close(super::SessionEvent::Closed {
                        reason: super::Problem::failed(error),
                        recovery: super::Retry::Stop,
                    });
                    return;
                }
            }
            // The decoder replaces obsolete leases; teardown never drops a
            // pending MF sample on the UI thread.
            let _ = latest.force_send(preview);
        }
    }

    // Weak destinations keep an in-flight readback from addressing a reopened
    // output or delaying the shutdown of a disconnected USB device.
    fn copy(
        &self,
        Preview {
            frame,
            mirror,
            thumbnail,
            reader,
        }: Preview,
    ) {
        let mirror = mirror.filter(|m| m.strong_count() != 0);
        let thumbnail = thumbnail.filter(|m| m.strong_count() != 0);
        let reader = reader.filter(|r| r.strong_count() != 0);
        if mirror.is_none() && reader.is_none() && thumbnail.is_none() {
            return;
        }
        let (w, h) = (frame.width, frame.height);
        // This is already a ticketless preview. Consume it and release the
        // hardware lease before any CPU conversion for the two destinations.
        let Ok(rgba) = frame.into_rgba() else {
            tracing::warn!("secondary output readback failed");
            return;
        };
        if let Some(reader) = reader {
            let submit = |pixels| {
                let state = self.outputs.lock().unwrap();
                if reader.strong_count() != 0
                    && let Some(screen) = &state.screen
                {
                    screen.submit(w, h, pixels);
                }
            };
            if mirror.is_none() && thumbnail.is_none() {
                return submit(rgba);
            }
            submit(rgba.clone());
        }
        let Some(image) = image::RgbaImage::from_raw(w, h, rgba) else {
            return;
        };
        if let Some(tx) = thumbnail {
            let scale = (640. / w as f32).min(360. / h as f32).min(1.);
            let tile = image::imageops::resize(
                &image,
                ((w as f32 * scale).round() as u32).max(1),
                ((h as f32 * scale).round() as u32).max(1),
                image::imageops::FilterType::Nearest,
            );
            if let Some(tx) = tx.upgrade() {
                tx.send_replace(Some(crate::ui::render_image(tile)));
            }
        }
        if let Some(tx) = mirror {
            let image = crate::ui::render_image(image);
            if let Some(tx) = tx.upgrade() {
                tx.send_replace(Some(image));
            }
        }
    }
}

impl Media {
    fn screen_feed(&self) -> Option<Arc<Feed>> {
        Some(self.video[0].lock().unwrap().as_ref()?.feed.clone())
    }

    pub fn mirror(&self, stream: u8) -> Option<Mirror> {
        self.video
            .get(stream as usize)?
            .lock()
            .unwrap()
            .as_ref()?
            .feed
            .mirror()
    }

    pub fn thumbnail(&self, stream: u8) -> Option<Thumbnail> {
        self.video
            .get(stream as usize)?
            .lock()
            .unwrap()
            .as_ref()?
            .feed
            .thumbnail()
    }

    pub fn demand(&self) -> Demand {
        self.video
            .iter()
            .filter_map(|s| s.lock().unwrap().as_ref().map(|slot| slot.feed.demand()))
            .max()
            .unwrap_or_default()
    }

    pub fn screen_state(&self) -> Option<CameraState> {
        Some(
            self.screen_feed()?
                .outputs
                .lock()
                .unwrap()
                .screen
                .as_ref()?
                .state(),
        )
    }

    pub fn screen(&self, size: Option<(u32, u32)>) -> anyhow::Result<()> {
        let feed = self
            .screen_feed()
            .ok_or_else(|| anyhow::anyhow!("no active video"))?;
        let mut state = feed.outputs.lock().unwrap();
        anyhow::ensure!(!state.closed, "retired video stream");
        if let Some((w, h)) = size {
            let target = Arc::downgrade(&feed);
            state.screen = Some(Screen::start(w, h, move |reading| {
                let Some(feed) = target.upgrade() else { return };
                let mut state = feed.outputs.lock().unwrap();
                if state.screen.is_some() {
                    state.reader = reading.then(|| Arc::new(()));
                    drop(state);
                    feed.changed(reading);
                }
            })?);
        } else {
            state.reader = None;
            state.screen = None;
            drop(state);
            feed.changed(false);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn overviews_share_a_bounded_preview_without_owning_the_popout() {
        let (tx, _inbox) = Updates::channel(16);
        let feed = Feed::new(0, tx);
        let a = feed.thumbnail().unwrap();
        let b = feed.thumbnail().unwrap();
        assert_eq!(feed.demand(), Demand::Thumbnail);
        let popout = feed.mirror().unwrap();
        assert_eq!(feed.demand(), Demand::Full);
        let frame = Frame::from_rgba(1280, 800, vec![42; 1280 * 800 * 4]).unwrap();
        let preview = feed.outputs.lock().unwrap().preview(&frame).unwrap();
        feed.copy(preview);
        let tile = a.rx.borrow().clone().unwrap();
        assert!(Arc::ptr_eq(&tile, b.rx.borrow().as_ref().unwrap()));
        assert_eq!(tile.size(0).width.0, 576);
        assert_eq!(tile.size(0).height.0, 360);
        assert_eq!(popout.rx.borrow().as_ref().unwrap().size(0).width.0, 1280);
        drop(popout);
        drop(a);
        assert_eq!(feed.demand(), Demand::Thumbnail);
        let stale = feed.outputs.lock().unwrap().preview(&frame).unwrap();
        drop(b);
        assert_eq!(feed.demand(), Demand::None);
        let new = feed.thumbnail().unwrap();
        feed.copy(stale);
        assert!(new.rx.borrow().is_none());
        feed.retire();
        assert!(new.rx.is_closed());
        assert!(feed.thumbnail().is_none());
    }

    #[test]
    fn popout_owns_the_subscription_even_when_a_task_clones_the_receiver() {
        let (tx, _inbox) = Updates::channel(8);
        let feed = Feed::new(0, tx);
        assert_eq!(feed.demand(), Demand::None);
        let window = feed.mirror().unwrap();
        assert_eq!(feed.demand(), Demand::Full);
        assert!(feed.mirror().is_none());
        let waiter = window.rx.clone();
        drop(window);
        assert!(waiter.is_closed());
        assert_eq!(feed.demand(), Demand::None);

        let reopened = feed.mirror().unwrap();
        let pending = Arc::downgrade(feed.outputs.lock().unwrap().mirror.as_ref().unwrap());
        feed.retire();
        assert!(pending.upgrade().is_none());
        assert_eq!(feed.demand(), Demand::None);
        assert!(reopened.rx.is_closed());
    }

    #[test]
    fn a_stalled_mirror_cannot_block_or_replace_main_frames() {
        let (tx, _inbox) = Updates::channel(8);
        let feed = Feed::new(0, tx);
        let (sent, rx) = mpsc::channel();
        let mut present = feed.presenter(move |frame| {
            let value = frame.into_rgba().unwrap()[0];
            sent.send((value, std::thread::current().id())).unwrap();
        });
        let frame = |n| Frame::from_rgba(2, 2, vec![n; 16]).unwrap();
        let caller = std::thread::current().id();
        present(frame(0));
        assert_eq!(rx.try_recv().unwrap(), (0, caller));

        let mirror = feed.mirror().unwrap();
        // Holding a watch borrow blocks send_replace, not the decoder.
        let stalled = mirror.rx.borrow();
        present(frame(1));
        assert_eq!(rx.try_recv().unwrap(), (1, caller));
        for n in 2..=120 {
            present(frame(n));
            assert_eq!(rx.try_recv().unwrap(), (n, caller));
        }
        drop(stalled);
        drop(mirror);
        present(frame(121));
        assert_eq!(rx.try_recv().unwrap(), (121, caller));
    }

    #[tokio::test]
    async fn popout_receives_each_frame_without_replaying_it_to_the_main_sink() {
        let (tx, _inbox) = Updates::channel(8);
        let feed = Feed::new(0, tx);
        let mut window = feed.mirror().unwrap();
        let (sent, rx) = mpsc::channel();
        let mut present = feed.presenter(move |frame| {
            sent.send(frame.into_rgba().unwrap()[0]).unwrap();
        });
        for value in [12, 34] {
            present(Frame::from_rgba(8, 8, vec![value; 256]).unwrap());
            assert_eq!(rx.try_recv().unwrap(), value);
            tokio::time::timeout(Duration::from_secs(3), window.rx.changed())
                .await
                .unwrap()
                .unwrap();
            let current = window.rx.borrow_and_update();
            assert_eq!(current.as_ref().unwrap().as_bytes(0).unwrap()[0], value);
        }
        assert!(rx.try_recv().is_err());
        drop(present);
        feed.retire();
        // The notification can arrive before send_replace has returned.
        // Teardown must not wait for the worker on the UI thread.
        assert!(
            tokio::time::timeout(Duration::from_secs(3), window.rx.changed())
                .await
                .unwrap()
                .is_err()
        );
    }

    #[test]
    fn delayed_readback_cannot_reach_a_new_mirror() {
        let (tx, _inbox) = Updates::channel(8);
        let feed = Feed::new(0, tx);
        let window = feed.mirror().unwrap();
        let frame = Frame::from_rgba(1, 1, vec![255; 4]).unwrap();
        let stale = feed.outputs.lock().unwrap().preview(&frame).unwrap();
        drop(window);
        let next = feed.mirror().unwrap();
        feed.copy(stale);
        assert!(next.rx.borrow().is_none());
    }

    #[test]
    fn inactive_reader_holds_no_frame_and_reopening_rejects_old_work() {
        let mut outputs = Outputs::default();
        let frame = Frame::from_rgba(1, 1, vec![255; 4]).unwrap();
        assert!(outputs.preview(&frame).is_none());
        outputs.reader = Some(Arc::new(()));
        let first = outputs.preview(&frame).unwrap();
        outputs.reader = None;
        assert!(outputs.preview(&frame).is_none());
        outputs.reader = Some(Arc::new(()));
        assert!(first.reader.unwrap().upgrade().is_none());
        assert!(
            outputs
                .preview(&frame)
                .unwrap()
                .reader
                .unwrap()
                .upgrade()
                .is_some()
        );
    }
}
