//! Read-only tiles. Never mount a Remote in a second window: its keyboard,
//! clipboard, native video surfaces and input coordinates belong to its tab.
use super::*;
use crate::playback::Thumbnail;
use airhand_proto::session::DisplayInfo;
use gpui_kit::component::scroll::ScrollableElement;

const GAP: f32 = 8.;
const LABEL: f32 = 24.;

fn grid(count: usize, viewport: Size<Pixels>) -> (usize, VideoRect) {
    // A single host still occupies one quadrant. Beyond nine hosts add
    // rows to the scroller, never shrink the three visible rows.
    let side = if count <= 4 { 2 } else { 3 };
    let cell = |length: Pixels| {
        ((length.as_f32() - GAP) / side as f32 - GAP)
            .floor()
            .max(1.)
    };
    let tile = VideoRect {
        width: cell(viewport.width),
        height: cell(viewport.height),
        ..Default::default()
    };
    (side, tile)
}

#[derive(Default)]
struct Stream {
    lease: Option<Thumbnail>,
    image: Option<Arc<RenderImage>>,
}

impl Stream {
    fn replace(&mut self, image: Option<Arc<RenderImage>>, w: &mut Window) {
        if let Some(old) = std::mem::replace(&mut self.image, image) {
            let _ = w.drop_image(old);
        }
    }
}

struct Card {
    view: WeakEntity<Remote>,
    title: String,
    status: &'static str,
    displays: Vec<DisplayInfo>,
    streams: [Stream; MAX_STREAMS as usize],
}

impl Card {
    fn clear(&mut self, w: &mut Window) {
        for stream in &mut self.streams {
            stream.lease = None;
            stream.replace(None, w);
        }
    }

    fn refresh(&mut self, view: &Remote, w: &mut Window) -> bool {
        let title = view.launch.title();
        let status = match view.phase {
            Phase::Connecting => tr("正在连接", "Connecting"),
            Phase::Pairing(_) => tr("等待配对", "Pairing required"),
            Phase::Failed(_) => tr("连接未完成", "Connection failed"),
            Phase::Live => tr("正在等待画面…", "Waiting for video…"),
        };
        let mut changed =
            title != self.title || status != self.status || self.displays != view.screens.shown;
        self.title = title;
        self.status = status;
        self.displays.clone_from(&view.screens.shown);
        let media = view.media.upgrade();
        for (i, stream) in self.streams.iter_mut().enumerate() {
            let live = view.connection.is_some() && view.surfaces[i].is_some();
            if let Some(lease) = &stream.lease
                && (!live || lease.rx.is_closed())
            {
                stream.lease = None;
                stream.replace(None, w);
                changed = true;
            }
            if live && stream.lease.is_none() {
                stream.lease = media.as_ref().and_then(|m| m.thumbnail(i as u8));
            }
            if let Some(lease) = &mut stream.lease
                && (stream.image.is_none() || lease.rx.has_changed().unwrap_or(false))
            {
                let next = lease.rx.borrow_and_update().clone();
                if next.is_some() {
                    stream.replace(next, w);
                    changed = true;
                }
            }
        }
        changed
    }

    fn tile(&self, cell: VideoRect, scale: f32) -> Stateful<Div> {
        let view = self.view.clone();
        let area = VideoRect {
            width: cell.width - 2.,
            height: cell.height - LABEL - 2.,
            ..Default::default()
        };
        let pictures = self.streams.each_ref().map(|stream| {
            let size = stream.image.as_ref()?.size(0);
            Some([size.width.0 as u32, size.height.0 as u32])
        });
        let tiles = area.layout(&self.displays, pictures, scale, None);
        let ready = tiles.iter().any(Option::is_some);
        let mut picture = div()
            .relative()
            .overflow_hidden()
            .flex_1()
            .min_h_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgb(0x101420));
        for (stream, tile) in self.streams.iter().zip(tiles) {
            if let (Some(image), Some(rect)) = (&stream.image, tile) {
                picture = picture.child(
                    div()
                        .absolute()
                        .left(px(rect.left))
                        .top(px(rect.top))
                        .w(px(rect.width))
                        .h(px(rect.height))
                        .child(img(image.clone()).size_full().object_fit(ObjectFit::Fill)),
                );
            }
        }
        if !ready {
            picture = picture.child(div().text_color(rgb(0xb8c5da)).child(self.status));
        }
        column()
            .id(("session-card", view.entity_id()))
            .role(Role::Button)
            .aria_label(self.title.clone())
            .focusable()
            .tab_stop(true)
            .flex_none()
            .w(px(cell.width))
            .h(px(cell.height))
            .rounded(px(9.))
            .overflow_hidden()
            .cursor_pointer()
            .bg(elevated())
            .border_1()
            .border_color(shade(LINE))
            .hover(|s| s.border_color(shade(BLUE)))
            .focus_visible(|s| s.border_color(shade(BLUE)))
            .child(picture)
            .child(
                row()
                    .flex_none()
                    .h(px(LABEL))
                    .px(px(10.))
                    .child(div().flex_none().rounded_full().size(px(6.)).bg(if ready {
                        rgb(GREEN)
                    } else {
                        shade(MUTED)
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(self.title.clone()),
                    )
                    .child(icon("maximize-2", 13.).text_color(shade(MUTED))),
            )
            .on_click(move |_, _, cx| {
                let view = view.clone();
                cx.defer(move |cx| {
                    if let Some(view) = view.upgrade() {
                        Remote::activate(&view, cx);
                    }
                });
            })
    }
}

pub(super) struct Overview {
    cards: Vec<Card>,
    scroll: ScrollHandle,
    _refresh: Task<()>,
}

impl Overview {
    #[cfg(all(test, windows, debug_assertions))]
    pub(super) fn layout_info(&self) -> (usize, Pixels, Pixels) {
        (
            self.cards.len(),
            self.scroll.max_offset().y,
            self.scroll.offset().y,
        )
    }

    pub(super) fn new(w: &Window, cx: &mut Context<Self>) -> Self {
        // Coalesce all streams into one UI update. Reading another window's
        // entities during render would associate them with this window.
        let refresh = cx.spawn_in(w, async move |this, cx| {
            loop {
                if this
                    .update_in(cx, |grid, w, cx| grid.refresh(w, cx))
                    .is_err()
                {
                    break;
                }
                cx.background_executor()
                    .timer(Duration::from_secs(1) / u32::from(crate::playback::THUMBNAIL_FPS))
                    .await;
            }
        });
        Self {
            cards: Vec::new(),
            scroll: ScrollHandle::new(),
            _refresh: refresh,
        }
    }

    pub(super) fn clear(&mut self, w: &mut Window) {
        for mut card in self.cards.drain(..) {
            card.clear(w);
        }
    }

    fn refresh(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if !w.is_visible() {
            self.clear(w);
            return;
        }
        let mut old = std::mem::take(&mut self.cards);
        let mut changed = false;
        for group in &cx.global::<Groups>().windows {
            let Some(tabs) = group.tabs.upgrade() else {
                continue;
            };
            for view in &tabs.read(cx).views {
                let mut card = match old
                    .iter()
                    .position(|c| c.view.entity_id() == view.entity_id())
                {
                    Some(index) => {
                        changed |= index != 0;
                        old.remove(index)
                    }
                    None => Card {
                        view: view.downgrade(),
                        title: String::new(),
                        status: "",
                        displays: Vec::new(),
                        streams: Default::default(),
                    },
                };
                changed |= card.refresh(view.read(cx), w);
                self.cards.push(card);
            }
        }
        if changed || !old.is_empty() {
            cx.notify();
        }
        for mut card in old {
            card.clear(w);
        }
    }
}

impl Render for Overview {
    fn render(&mut self, w: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let header = px(caption_height(w));
        let mut viewport = w.viewport_size();
        viewport.height -= header;
        let (side, cell) = grid(self.cards.len(), viewport);
        let scale = w.scale_factor();
        let rows = column()
            .size_full()
            .id("all-session-rows")
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .gap(px(GAP))
            .p(px(GAP))
            .children(self.cards.chunks(side).map(|cards| {
                row()
                    .flex_none()
                    .gap(px(GAP))
                    .children(cards.iter().map(|card| card.tile(cell, scale)))
            }));
        column()
            .size_full()
            .pt(header)
            .bg(session_material())
            .text_color(shade(TEXT))
            .text_size(px(13.))
            .child(
                div()
                    .size_full()
                    .min_h_0()
                    .child(rows)
                    .vertical_scrollbar(&self.scroll),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{GAP, grid, px, size};

    #[test]
    fn overview_grows_at_five_and_scrolls_at_ten() {
        for (width, height) in [(850., 506.), (1120., 686.), (1440., 900.)] {
            let viewport = size(px(width), px(height));
            for (n, expected) in [
                (1, 2),
                (2, 2),
                (3, 2),
                (4, 2),
                (5, 3),
                (9, 3),
                (10, 3),
                (17, 3),
            ] {
                let (side, cell) = grid(n, viewport);
                assert_eq!(side, expected);
                for (tile, available) in [(cell.width, width), (cell.height, height)] {
                    let occupied = GAP + side as f32 * (tile + GAP);
                    assert!(occupied <= available && available - occupied < side as f32);
                }
                let used = GAP + n.div_ceil(side) as f32 * (cell.height + GAP);
                assert_eq!(used > height, n > 9);
            }
        }
    }
}
