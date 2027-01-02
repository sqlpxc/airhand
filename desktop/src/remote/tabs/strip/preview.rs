//! The raised tab follows the pointer directly. Only the change of shape
//! and the other tabs' response to it are animated.
use super::*;

const CARD: f32 = 224.;

pub(in crate::remote::tabs) struct Transfer {
    pub(in crate::remote::tabs) id: EntityId,
    screen: Point<Pixels>,
    image: Option<Arc<RenderImage>>,
}

pub(in crate::remote::tabs) struct Arrival {
    image: Arc<RenderImage>,
    at: Point<Pixels>,
    started: Instant,
}

impl Strip {
    pub(in crate::remote::tabs) fn transfer(
        &self,
        id: EntityId,
        screen: Point<Pixels>,
    ) -> Transfer {
        Transfer {
            id,
            screen,
            image: self
                .drag
                .as_ref()
                .filter(|d| d.id == id)
                .and_then(|d| d.image.clone()),
        }
    }
}

impl Transfer {
    pub(in crate::remote::tabs) fn arrive(self, w: &Window) -> Option<Arrival> {
        Some(Arrival {
            image: self.image?,
            at: self.screen - w.bounds().origin,
            started: Instant::now(),
        })
    }
}

impl Tabs {
    pub(in crate::remote::tabs) fn clear_arrival(&mut self, w: &mut Window) {
        if let Some(arrival) = self.arrival.take() {
            let _ = w.drop_image(arrival.image);
        }
    }

    // Use the last preview as the transition layer while the new native
    // presenter gets its first frame. Don't scale the actual input plane.
    pub(in crate::remote::tabs) fn arrival_overlay(
        &mut self,
        w: &mut Window,
        cx: &App,
    ) -> Option<Deferred> {
        let arrival = self.arrival.as_ref()?;
        let t = arrival.started.elapsed().as_secs_f32() / 0.21;
        if t >= 1.
            || cx.reduce_motion()
            || self
                .current()
                .is_none_or(|v| v.read(cx).connection.is_none())
        {
            self.clear_arrival(w);
            return None;
        }
        let image = arrival.image.clone();
        let size = image.size(0);
        let viewport = VideoRect::below_header(w.viewport_size(), caption_height(w));
        let end = viewport.fit(size.width.0 as f32, size.height.0 as f32)?;
        let remaining = (1. - t).powi(3);
        let width = end.width + (CARD.min(end.width) - end.width) * remaining;
        let height = end.height * width / end.width;
        let left = (arrival.at.x.as_f32() - CARD / 2.).clamp(0., (viewport.width - CARD).max(0.));
        let top = (arrival.at.y.as_f32() + 16.).max(viewport.top);
        w.request_animation_frame();
        Some(deferred(
            div()
                .absolute()
                .left(px(end.left + (left - end.left) * remaining))
                .top(px(end.top + (top - end.top) * remaining))
                .w(px(width))
                .h(px(height))
                .rounded(px(9. * remaining))
                .overflow_hidden()
                .occlude()
                .opacity((2. - t * 2.).min(1.))
                .child(img(image).size_full().object_fit(ObjectFit::Contain)),
        ))
    }

    pub(super) fn start_preview(&mut self, w: &Window, cx: &mut Context<Self>) {
        let Some(drag) = &mut self.strip.drag else {
            return;
        };
        let id = drag.id;
        let Some(view) = self.views.iter().find(|v| v.entity_id() == id) else {
            return;
        };
        // Share the overview's bounded feed. A drag never mounts a second
        // interactive Remote, copies the desktop or starts another decoder.
        let Some(mut preview) = view.read(cx).media.upgrade().and_then(|m| m.thumbnail(0)) else {
            return;
        };
        drag.preview = Some(cx.spawn_in(w, async move |tabs, cx| {
            loop {
                let image = preview.rx.borrow_and_update().clone();
                if let Some(image) = image {
                    let still_dragging = tabs.update_in(cx, |tabs, w, cx| {
                        let Some(drag) = tabs.strip.drag.as_mut().filter(|d| d.id == id) else {
                            return false;
                        };
                        if let Some(old) = drag.image.replace(image) {
                            let _ = w.drop_image(old);
                        }
                        cx.notify();
                        true
                    });
                    if !matches!(still_dragging, Ok(true)) {
                        break;
                    }
                }
                if preview.rx.changed().await.is_err() {
                    break;
                }
            }
        }));
    }

    pub(super) fn placeholder(index: usize, title: Option<SharedString>) -> Div {
        let ghost = row()
            .size_full()
            .rounded(px(TAB_RADIUS))
            .border_1()
            .border_color(shade(BLUE).opacity(0.45))
            .bg(shade(BLUE).opacity(0.1))
            .text_color(shade(BLUE))
            .px_2()
            .gap_1()
            .text_size(px(TAB_TEXT))
            .when_some(title, |r, title| {
                r.child(icon("plus", 14.))
                    .child(div().min_w_0().truncate().child(title))
            });
        div()
            .absolute()
            .size_full()
            .pr(px(GAP))
            .child(ghost.with_animation(
                ("insert-slot", index),
                Animation::new(Duration::from_millis(130)),
                |r, t| r.opacity(0.25 + 0.75 * t),
            ))
    }

    pub(in crate::remote::tabs) fn drag_overlay(
        &self,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Deferred> {
        // Sample the rest state too, so even a fast first move across the
        // tear-off threshold has a tab-sized starting point.
        let at = self.strip.drag.as_ref().and_then(|drag| drag.at);
        let outside = at.is_some_and(|p| tear_off(p, w.viewport_size().width));
        let docking = cx
            .global::<Groups>()
            .drop_target
            .as_ref()
            .is_some_and(|t| t.source == w.window_handle().window_id());
        let expanded = transition(
            "tab-tear",
            if outside { 1. } else { 0. },
            Transition::new(Duration::from_millis(155)),
            w,
            cx,
        );
        let opacity = transition(
            "tab-dock",
            if docking { 0. } else { 1. },
            Transition::new(Duration::from_millis(100)),
            w,
            cx,
        );
        if opacity <= 0. {
            return None;
        }

        let drag = self.strip.drag.as_ref()?;
        let at = at?;
        let from = self.views.iter().position(|v| v.entity_id() == drag.id)?;
        let scroll = &self.strip.scroll;
        let pitch = self.strip.pitch();
        let left = scroll.bounds().left()
            + scroll.offset().x
            + pitch * self.strip.drag_slot(from, at.x, self.views.len());
        let held = at.x - drag.start.x
            + scroll.bounds().left()
            + drag.initial_scroll
            + pitch * from as f32;
        let width = pitch - px(GAP);
        let width = width + (px(CARD) - width) * expanded;
        let x = left + (held - left) * expanded;
        let y = px(2.) + (at.y + px(15.)) * expanded;
        let height = 28. + 126. * expanded;
        let mut card = column()
            .w(width)
            .h(px(height))
            .opacity(opacity)
            .bg(color(0xffffff, 0x293854))
            .border_1()
            .border_color(shade(BLUE).opacity(0.55))
            .rounded(px(8.))
            .shadow_md()
            .overflow_hidden()
            .child(
                row()
                    .h(px(26.))
                    .flex_none()
                    .px_2()
                    .gap_1()
                    .text_size(px(12.))
                    .text_color(shade(BLUE))
                    .child(icon(if outside { "external-link" } else { "monitor" }, 14.))
                    .child(div().min_w_0().truncate().child(drag.title.clone())),
            );
        if expanded > 0. {
            let preview = div()
                .flex_1()
                .min_h_0()
                .flex()
                .items_center()
                .justify_center()
                .overflow_hidden()
                .bg(rgb(0x101420))
                .text_size(px(12.))
                .text_color(white());
            card = card.child(if let Some(image) = &drag.image {
                preview.child(
                    img(image.clone())
                        .size_full()
                        .object_fit(ObjectFit::Contain),
                )
            } else if self.views.len() > 1 {
                preview.child(tr("松开以移到独立窗口", "Release to detach"))
            } else {
                preview.child(tr("拖入其他会话窗口", "Drag to another session window"))
            });
        }
        let ghost = deferred(
            anchored()
                .position(point(x, y))
                .snap_to_window()
                .child(card),
        )
        .with_priority(2);
        // GPUI Fast can keep the preview on screen after the pointer leaves
        // the source window. It has no hitboxes, so it is never a drop target.
        #[cfg(windows)]
        let ghost = if outside {
            ghost.beyond_window()
        } else {
            ghost
        };
        Some(ghost)
    }
}
