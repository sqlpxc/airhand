//! Each floating control has its own bounded color field. The optional video
//! cutouts are for platforms without a transparent GPUI composition layer.
use super::*;
use airhand_player::overlay::{Cutouts, Notify, Overlay};

#[derive(Default)]
pub(super) struct Glass {
    cutouts: Cutouts,
    colors: [Vec<u8>; 2],
    sampled: [Option<Instant>; 2],
    #[cfg(not(windows))]
    pub(super) sampler: Arc<Sampler>,
}

impl Surface {
    pub fn overlay(&mut self, mut cutouts: Cutouts, stream: u8, media: &Media) -> [&[u8]; 2] {
        let masks = cutouts.samples();
        let image = self.picture.as_ref().and_then(|pic| pic.image.as_ref());
        let covered = self.placed.is_some() && self.presenter.is_some() && image.is_some();
        if let Some(([_, _, w, h], top)) = self.placed
            && (covered || top > 0)
        {
            // Keep the native child placed but fully clipped while GPUI has
            // the picture. Don't reveal stale pixels when annotation ends:
            // restore the ordinary cutouts on the next native frame.
            cutouts.caption = Some(Overlay {
                rect: [0, 0, w, if covered { h } else { top }],
                view: [w, h],
                radius: 0,
                grid: [0; 2],
            });
        }
        #[cfg(windows)]
        let cutouts = if self.layer.is_some() {
            // Dragging needs no cutouts or samples in composition mode. All
            // intermediate positions collapse to a single unchanged request.
            Cutouts {
                bar: masks[0],
                panel: masks[1],
                caption: None,
            }
        } else {
            cutouts
        };
        if self.glass.cutouts != cutouts {
            for (i, old) in self.glass.cutouts.samples().into_iter().enumerate() {
                if old != masks[i] {
                    self.glass.colors[i].clear();
                    self.glass.sampled[i] = None;
                }
            }
            self.glass.cutouts = cutouts;
            if let Some(presenter) = &mut self.presenter {
                let notify = (!covered && masks.iter().any(Option::is_some)).then(|| {
                    let tx = media.tx.tx.clone();
                    let slot = self.pending.clone();
                    Arc::new(move |mask, colors| {
                        // Decorative updates must never delay or displace
                        // reliable messages, nor accumulate behind a busy UI.
                        if tx.is_empty() {
                            let _ = tx.try_send(SessionUpdate::Backdrop(
                                stream,
                                slot.clone(),
                                mask,
                                colors,
                            ));
                        }
                    }) as Notify
                });
                #[cfg(not(windows))]
                self.glass
                    .sampler
                    .set(stream, notify.clone().map(|notify| (masks, notify)));
                // Metal uses even-odd clipping. Keep the sample positions
                // above, but never punch overlapping holes in the child.
                let native = if covered {
                    Cutouts {
                        caption: cutouts.caption,
                        ..Default::default()
                    }
                } else {
                    cutouts
                };
                if let Err(error) = presenter.overlay(native, notify) {
                    // A failed cutout must not put video over live controls.
                    tracing::warn!("native video overlay unavailable: {error:#}");
                    presenter.hide();
                    self.presenter = None;
                }
            }
        }
        if let Some(image) = image {
            for (i, mask) in masks.into_iter().enumerate() {
                if let Some(mask) = mask
                    && self.glass.sampled[i].is_none_or(|at| at.elapsed().as_millis() >= 120)
                {
                    self.glass.sampled[i] = Some(Instant::now());
                    self.glass.colors[i] = sample_image(mask, image);
                }
            }
        }
        self.glass.colors.each_ref().map(Vec::as_slice)
    }

    pub fn accept_backdrop(
        &mut self,
        slot: &Arc<PictureSlot>,
        mask: Overlay,
        colors: Vec<u8>,
    ) -> bool {
        let Some(index) = self
            .glass
            .cutouts
            .samples()
            .iter()
            .position(|&m| m == Some(mask))
        else {
            return false;
        };
        if !self.owns(slot) || self.glass.colors[index] == colors {
            return false;
        }
        self.glass.colors[index] = colors;
        true
    }
}

pub(crate) fn sample_image(mask: Overlay, image: &RenderImage) -> Vec<u8> {
    let size = image.size(0);
    let (width, height) = (size.width.0 as u32, size.height.0 as u32);
    let Some(bgra) = image.as_bytes(0) else {
        return Vec::new();
    };
    mask.sample(width, height, |x, y| {
        let i = (y as usize * width as usize + x as usize) * 4;
        [bgra[i + 2], bgra[i + 1], bgra[i]]
    })
}

// Metal and GL can sample their source planes before presentation. A busy
// worker skips offers rather than queueing even one extra decoder lease.
#[cfg(not(windows))]
#[derive(Default)]
pub(super) struct Sampler(Mutex<Option<SampleJob>>);

#[cfg(not(windows))]
struct SampleJob {
    sender: std::sync::mpsc::SyncSender<(Frame, Overlay, Notify)>,
    request: Option<([Option<Overlay>; 2], Notify)>,
    index: usize,
    next: Instant,
}

#[cfg(not(windows))]
impl Sampler {
    fn set(&self, stream: u8, request: Option<([Option<Overlay>; 2], Notify)>) {
        let mut state = self.0.lock().unwrap();
        if state.is_none() && request.is_some() {
            let (sender, rx) = std::sync::mpsc::sync_channel::<(Frame, Overlay, Notify)>(0);
            if airhand_player::spawn_presenter(stream, move || {
                while let Ok((frame, mask, notify)) = rx.recv() {
                    if let Some(colors) = frame.overlay_colors(mask) {
                        notify(mask, colors);
                    }
                }
            })
            .is_err()
            {
                return;
            }
            *state = Some(SampleJob {
                sender,
                request: None,
                index: 0,
                next: Instant::now(),
            });
        }
        if let Some(job) = state.as_mut() {
            job.request = request;
        }
    }

    pub(super) fn offer(&self, frame: &Frame) {
        // The X11 sink only accepts GL textures. Software frames are already
        // sampled by GPUI; another lease would cause an unnecessary full copy.
        if cfg!(target_os = "linux") && !frame.is_gpu() {
            return;
        }
        if let Ok(mut state) = self.0.try_lock()
            && let Some(job) = state.as_mut()
            && let Some((masks, notify)) = &job.request
            && Instant::now() >= job.next
            && let Some(mask) = masks[job.index].or(masks[1 - job.index])
        {
            job.index = 1 - job.index;
            let delay = if masks.iter().all(Option::is_some) {
                100
            } else {
                200
            };
            job.next = Instant::now() + std::time::Duration::from_millis(delay);
            let _ = job.sender.try_send((frame.preview(), mask, notify.clone()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discard_old_positions_and_retired_streams() {
        let mask = Overlay {
            rect: [0, 0, 8, 4],
            view: [24, 16],
            radius: 2,
            grid: [2, 1],
        };
        let slot = Arc::new(PictureSlot::default());
        let mut surface = Surface {
            presenter: None,
            #[cfg(target_os = "linux")]
            underlay: None,
            #[cfg(windows)]
            layer: None,
            picture: None,
            pending: slot.clone(),
            placed: None,
            glass: Glass {
                cutouts: Cutouts {
                    bar: Some(mask),
                    panel: None,
                    caption: None,
                },
                ..Default::default()
            },
        };
        let colors = vec![40; 8];
        let moved = Overlay {
            rect: [0, 12, 8, 4],
            ..mask
        };
        assert!(!surface.accept_backdrop(&slot, moved, colors.clone()));
        assert!(!surface.accept_backdrop(&Arc::default(), mask, colors.clone()));
        assert!(surface.accept_backdrop(&slot, mask, colors.clone()));
        assert!(!surface.accept_backdrop(&slot, mask, colors.clone()));

        surface.glass.cutouts.panel = Some(moved);
        assert!(surface.accept_backdrop(&slot, moved, vec![60; 8]));
        assert_eq!(surface.glass.colors, [colors, vec![60; 8]]);
        surface.glass.cutouts.panel = None;
        assert!(!surface.accept_backdrop(&slot, moved, vec![90; 8]));
    }
}
