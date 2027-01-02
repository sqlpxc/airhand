//! Two small independently blurred color fields, even on a 4K desktop.
//! A drag reuses the last textures; neither blurring nor readback is on
//! the pointer path.
use super::*;
use airhand_player::overlay::{Cutouts, Overlay};
use gpui_kit::component::button::ButtonCustomVariant;

const RADIUS: f32 = 18.;
const BUTTON: f32 = 38.;
const PAD: f32 = 7.;
const GAP: f32 = 3.;
pub(super) const THICKNESS: f32 = BUTTON + PAD * 2.;

pub(in crate::remote) fn action(
    cx: &Context<Remote>,
    id: &'static str,
    glyph: &'static str,
    title: &'static str,
) -> Button {
    // A GPUI tooltip outside the island would sit *under* the video child.
    // Keep feedback in the status area and never cover another control.
    style(
        Button::new(id)
            .compact()
            .when(!glyph.is_empty(), |b| b.icon(icon(glyph, 16.)))
            .accessibility_label(title),
        cx,
    )
    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
        this.dock.hint(id, title, *hovered, cx);
    }))
}

pub(in crate::remote) fn style(b: Button, cx: &App) -> Button {
    b.rounded(px(11.)).cursor_pointer().custom(
        ButtonCustomVariant::new(cx)
            .foreground(rgb(0xf5f8ff).into())
            .hover(rgba(0xffffff26).into())
            .active(rgba(0xffffff40).into()),
    )
}

pub(in crate::remote) fn danger(b: Button, cx: &App) -> Button {
    b.custom(
        ButtonCustomVariant::new(cx)
            .color(rgb(0xf94d65).into())
            .foreground(rgb(0xffb7bd).into())
            .hover(rgb(0xdf4056).into())
            .hover_foreground(white())
            .active(rgb(0xbd3048).into()),
    )
}

pub(in crate::remote) fn selected(b: Button, cx: &App) -> Button {
    b.custom(
        ButtonCustomVariant::new(cx)
            .color(rgb(0x58b7ff).into())
            .foreground(rgb(0x9de3ff).into())
            .hover(rgba(0x62baff66).into())
            .active(rgba(0x62baff88).into()),
    )
}

// Size the island from the actions *actually available* for this session.
// The same numbers drive GPUI, input exclusion and the native cutout.
enum Item {
    Action(Box<Button>, Option<(SharedString, f32)>),
    Fixed(AnyElement, f32),
}

#[derive(Default)]
pub(in crate::remote) struct Bar {
    items: Vec<Item>,
}

fn headline(resolution: Option<(u32, u32)>, state: Option<&str>) -> String {
    match (resolution, state) {
        (Some((w, h)), Some(label)) => format!("{w} × {h} · {label}"),
        (Some((w, h)), None) => format!("{w} × {h}"),
        (None, Some(label)) => label.to_owned(),
        (None, None) => tr("等待画面…", "Waiting for video…").to_owned(),
    }
}

fn reading(value: Option<f32>) -> String {
    match value {
        Some(n) if n > 0. && n < 1. => format!("{n:.1}"),
        Some(n) => format!("{n:.0}"),
        None => "—".to_owned(),
    }
}

fn metrics(side: bool, video: bool, stats: Option<LinkStats>) -> Div {
    let metric = |value, unit: &'static str| {
        let group = if side {
            column().items_center()
        } else {
            row().gap(px(3.))
        };
        group
            .whitespace_nowrap()
            .child(
                div()
                    .text_size(px(if side { 12. } else { 11. }))
                    .line_height(px(15.))
                    .font_weight(FontWeight::MEDIUM)
                    .child(reading(value)),
            )
            .child(
                div()
                    .text_color(rgba(0xe1eafac9))
                    .text_size(px(10.))
                    .line_height(px(12.))
                    .child(unit),
            )
    };
    let group = if side {
        column()
            .size_full()
            .items_center()
            .justify_center()
            .gap(px(6.))
    } else {
        row().gap(px(10.))
    };
    group
        .when(video, |group| {
            group
                .child(metric(stats.map(|s| s.fps), "FPS"))
                .when(!side, |g| {
                    g.child(div().w(px(1.)).h(px(9.)).bg(rgba(0xffffff45)))
                })
        })
        .child(metric(stats.and_then(|s| s.rtt_ms), "ms"))
}

impl Bar {
    fn readout(&mut self, content: Div, length: f32, launcher: Option<Button>) {
        if let Some(button) = launcher {
            self.fixed(button.size_full().p_0().child(content), length);
        } else {
            self.fixed(content, length);
        }
    }

    pub(in crate::remote) fn side_metrics(
        &mut self,
        video: bool,
        stats: Option<LinkStats>,
        launcher: Option<Button>,
    ) {
        self.readout(
            metrics(true, video, stats),
            if video { 64. } else { 32. },
            launcher,
        );
    }

    pub(in crate::remote) fn status(
        &mut self,
        resolution: Option<(u32, u32)>,
        mode: ConnectionMode,
        stats: Option<LinkStats>,
        detail: Option<SharedString>,
        launcher: Option<Button>,
    ) {
        let resolution = resolution.filter(|&(w, h)| w > 0 && h > 0);
        let state = (mode != ConnectionMode::Control).then(|| mode.title());
        // Reserve the same space before the first sample and on route changes.
        let width = match mode {
            ConnectionMode::Control | ConnectionMode::Terminal | ConnectionMode::Files => 132.,
            ConnectionMode::Watch => 184.,
            ConnectionMode::Application | ConnectionMode::Extend => 214.,
        } + if airhand_host::i18n::is_zh() { 0. } else { 20. };
        let secondary = match detail {
            Some(text) => div()
                .text_size(px(11.))
                .line_height(px(15.))
                .text_color(rgba(0xf0f6ffec))
                .truncate()
                .child(text),
            None => metrics(false, mode.has_video(), stats),
        };
        self.readout(
            column()
                .size_full()
                .pl(px(4.))
                .justify_center()
                .gap(px(2.))
                .child(
                    row()
                        .gap(px(7.))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_size(px(12.5))
                                .line_height(px(16.))
                                .child(headline(resolution, state)),
                        )
                        .when_some(stats, |row, stats| {
                            row.child(
                                div()
                                    .flex_none()
                                    .rounded(px(5.))
                                    .px(px(5.))
                                    .bg(rgba(0x58ebbc26))
                                    .text_color(rgb(0x9ff9d8))
                                    .text_size(px(10.))
                                    .line_height(px(16.))
                                    .child(stats.path),
                            )
                        }),
                )
                .child(secondary),
            width,
            launcher,
        );
    }

    pub(in crate::remote) fn push(&mut self, button: Button) {
        self.items.push(Item::Action(Box::new(button), None));
    }

    pub(in crate::remote) fn caption(
        &mut self,
        button: Button,
        label: impl Into<SharedString>,
        length: f32,
    ) {
        self.items
            .push(Item::Action(Box::new(button), Some((label.into(), length))));
    }

    pub(in crate::remote) fn fixed(&mut self, element: impl IntoElement, length: f32) {
        self.items
            .push(Item::Fixed(element.into_any_element(), length));
    }

    pub(in crate::remote) fn divider(&mut self, side: bool) {
        self.fixed(
            div()
                .flex()
                .items_center()
                .justify_center()
                .size_full()
                .child(div().bg(rgba(0xffffff36)).map(|line| {
                    if side {
                        line.h(px(1.)).w(px(20.))
                    } else {
                        line.w(px(1.)).h(px(20.))
                    }
                })),
            9.,
        );
    }

    pub(in crate::remote) fn build(self, side: bool, available: f32) -> (Div, f32) {
        let mut fixed = PAD * 2. + self.items.len().saturating_sub(1) as f32 * GAP;
        let (mut count, mut extra) = (0., 0.);
        for item in &self.items {
            match item {
                Item::Action(_, label) => {
                    count += 1.;
                    extra += label.as_ref().map_or(0., |(_, w)| w - BUTTON);
                }
                Item::Fixed(_, length) => fixed += length,
            }
        }
        let budget = available - fixed;
        let labels = !side && count * BUTTON + extra <= budget;
        let button = (budget / count.max(1.)).clamp(12., BUTTON);
        let length = fixed + button * count + if labels { extra } else { 0. };
        let mut content = if side { column() } else { row() }
            .size_full()
            .items_center()
            .p(px(PAD))
            .gap(px(GAP));
        for item in self.items {
            let (child, len) = match item {
                Item::Action(b, caption) => {
                    let b = *b;
                    let (b, len) = match caption {
                        Some((text, len)) if labels => (b.label(text), len),
                        _ => (b, button),
                    };
                    (b.size_full().into_any_element(), len)
                }
                Item::Fixed(child, len) => (child, len),
            };
            let (w, h) = if side { (BUTTON, len) } else { (len, BUTTON) };
            content = content.child(div().flex_none().w(px(w)).h(px(h)).child(child));
        }
        (content, length)
    }
}

#[derive(Default)]
struct Field {
    colors: Vec<u8>,
    image: Option<Arc<RenderImage>>,
}

#[derive(Default)]
pub(in crate::remote) struct Frost {
    bar: Field,
    flyout: Field,
    last_mirror: Option<(VideoRect, VideoRect, std::time::Instant)>,
    handle: Option<VideoRect>,
    revealed: Option<(VideoRect, std::time::Instant)>,
}

impl Frost {
    pub(in crate::remote) fn clear(&mut self, window: &mut Window) {
        self.bar.clear(window);
        self.flyout.clear(window);
        self.last_mirror = None;
    }

    pub(in crate::remote) fn mirror(
        &mut self,
        bar: VideoRect,
        tile: VideoRect,
        image: &RenderImage,
        window: &mut Window,
    ) {
        if self.last_mirror.is_some_and(|(b, t, at)| {
            b == bar && t == tile && at.elapsed() < Duration::from_millis(120)
        }) {
            return;
        }
        let grid = grid(bar);
        let field = mask(bar, tile, grid, window.scale_factor())
            .map(|mask| crate::playback::sample_image(mask, image))
            .unwrap_or_default();
        self.bar.replace(grid, field, window);
        self.last_mirror = Some((bar, tile, std::time::Instant::now()));
    }

    pub(super) fn update(
        &mut self,
        (layout, popup): (&BarLayout, Option<VideoRect>),
        moving: bool,
        tiles: &[Option<VideoRect>],
        surfaces: &mut [Option<Surface>],
        media: &Media,
        window: &mut Window,
    ) {
        let rect = layout.paint;
        let handle = layout.content.is_none();
        let paused = handle || moving;
        let scale = window.scale_factor();
        let grids = [grid(rect), popup.map(grid).unwrap_or_default()];
        let mut fields = [Vec::new(), Vec::new()];
        let mut overlaps = [false; 2];
        for (i, (surface, tile)) in surfaces.iter_mut().zip(tiles).enumerate() {
            let Some(surface) = surface else { continue };
            let sample = |r, grid| {
                tile.and_then(|tile| mask(r, tile, if paused { [0, 0] } else { grid }, scale))
            };
            let cutouts = Cutouts {
                bar: sample(rect, grids[0]),
                panel: popup.and_then(|r| sample(r, grids[1])),
                caption: None,
            };
            let colors = surface.overlay(cutouts, i as u8, media);
            for (index, mask) in cutouts.masks().into_iter().enumerate() {
                if mask.is_some() {
                    overlaps[index] = true;
                    merge(&mut fields[index], colors[index], grids[index]);
                }
            }
        }
        for (i, (target, field)) in [&mut self.bar, &mut self.flyout]
            .into_iter()
            .zip(fields)
            .enumerate()
        {
            if !overlaps[i] || (i == 0 && handle) {
                target.clear(window);
            } else if !paused && (!field.is_empty() || !target.matches(grids[i])) {
                // Keep the last same-size blur until the first fresh sample
                // arrives after a drop. Never flash a flat background.
                target.replace(grids[i], field, window);
            }
        }
    }

    pub(super) fn flyout(&self, rect: VideoRect, content: AnyElement) -> Div {
        self.flyout.material(rect, true).child(content)
    }

    pub(in crate::remote) fn panel(&mut self, layout: BarLayout) -> Div {
        let BarLayout {
            hit,
            paint,
            content,
        } = layout;
        let target = div()
            .absolute()
            .left(px(hit.left))
            .top(px(hit.top))
            .w(px(hit.width))
            .h(px(hit.height))
            .occlude();
        // Only GPUI children use local coordinates. The native cutout and
        // blur sample use the original viewport-relative paint rectangle.
        let paint = VideoRect {
            left: paint.left - hit.left,
            top: paint.top - hit.top,
            ..paint
        };
        let Some(content) = content else {
            self.handle = Some(hit);
            self.revealed = None;
            // No glass plate around the handle. Only the line cuts through a
            // native video surface; the remaining hit area stays transparent.
            return target.cursor_pointer().child(
                div()
                    .absolute()
                    .left(px(paint.left))
                    .top(px(paint.top))
                    .w(px(paint.width))
                    .h(px(paint.height))
                    .rounded_full()
                    .bg(rgba(0xffffff80))
                    .border_1()
                    .border_color(rgba(0x10192e42)),
            );
        };
        // A quick click on the handle can arrive immediately *after* hover
        // opened the bar. Never interpret it as a click on a new action.
        if let Some(previous) = self.handle.take() {
            self.revealed = Some((previous, std::time::Instant::now()));
        }
        let guard = self.revealed;
        target
            .capture_any_mouse_down(move |e, _, cx| {
                if let Some((old, since)) = guard
                    && since.elapsed() < Duration::from_millis(300)
                    && old.contains(e.position)
                {
                    cx.stop_propagation();
                }
            })
            .child(
                self.bar
                    .material(paint, false)
                    .text_color(white())
                    .child(content.relative()),
            )
    }
}

fn merge(field: &mut Vec<u8>, colors: &[u8], grid: [u32; 2]) {
    if colors.is_empty() || colors.len() != (grid[0] * grid[1] * 4) as usize {
        return;
    }
    if field.is_empty() {
        *field = [16, 20, 32, 255].repeat(colors.len() / 4);
    }
    for (dst, src) in field
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(colors.as_chunks::<4>().0)
    {
        if src[3] != 0 {
            *dst = *src;
        }
    }
}

impl Field {
    fn clear(&mut self, window: &mut Window) {
        if let Some(old) = self.image.take() {
            let _ = window.drop_image(old);
        }
        self.colors.clear();
    }

    fn matches(&self, [w, h]: [u32; 2]) -> bool {
        self.image.as_ref().is_some_and(|image| {
            let size = image.size(0);
            size.width.0 == w as i32 && size.height.0 == h as i32
        })
    }

    fn replace(&mut self, grid: [u32; 2], field: Vec<u8>, window: &mut Window) {
        if self.colors == field && (field.is_empty() || self.matches(grid)) {
            return;
        }
        self.clear(window);
        if !field.is_empty() {
            let image = image::RgbaImage::from_raw(grid[0], grid[1], field).unwrap();
            self.image = Some(render_image(image::imageops::fast_blur(&image, 3.2)));
            self.colors = image.into_raw();
        }
    }

    fn material(&self, rect: VideoRect, flyout: bool) -> Div {
        let r = px(radius(rect));
        // A denser neutral tint keeps controls readable over saturated video.
        let (top, bottom, edge) = if flyout && !dark() {
            (0xf9fbffdb, 0xeef3fce3, 0xffffffdc)
        } else if flyout {
            (0x263248dc, 0x121b2de8, 0xf0f6ff42)
        } else {
            (0x24304a9f, 0x0c1427c4, 0xffffff64)
        };
        let glass = |tint| {
            let mut color = rgba(tint);
            if self.image.is_none() {
                color.a = 0.92;
            }
            color
        };
        div()
            .absolute()
            .left(px(rect.left))
            .top(px(rect.top))
            .w(px(rect.width))
            .h(px(rect.height))
            .rounded(r)
            .shadow(vec![
                BoxShadow::new(px(0.), px(6.), rgba(0x02061238).into()).blur_radius(px(18.)),
                BoxShadow::new(px(0.), px(1.), rgba(0x02061232).into()).blur_radius(px(4.)),
            ])
            .when_some(self.image.clone(), |el, image| {
                // Don't let the sample grid's intrinsic aspect ratio resize
                // the image. Its antialiased corners must match the rim.
                el.child(
                    canvas(
                        |_, _, _| (),
                        move |bounds, _, w, _| {
                            let _ = w.paint_image(bounds, bounds, Corners::all(r), image, 0, false);
                        },
                    )
                    .absolute()
                    .inset_0(),
                )
            })
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .rounded(r)
                    .bg(gradient(158., glass(top), glass(bottom)))
                    .border_1()
                    .border_color(rgba(edge)),
            )
    }
}

fn grid(rect: VideoRect) -> [u32; 2] {
    [rect.width, rect.height].map(|n| (n / 6.).ceil().clamp(1., 256.) as u32)
}

fn mask(rect: VideoRect, tile: VideoRect, grid: [u32; 2], scale: f32) -> Option<Overlay> {
    let [left, top, w, h] = rect.pixels(scale);
    let [x, y, tw, th] = tile.pixels(scale);
    let mask = Overlay {
        rect: [left - x, top - y, w, h],
        view: [tw, th],
        radius: (radius(rect) * scale).round() as i32,
        grid,
    };
    mask.source(1, 1).map(|_| mask)
}

fn radius(rect: VideoRect) -> f32 {
    RADIUS.min(rect.width.min(rect.height) / 2.)
}

#[cfg(test)]
mod tests {
    use super::{headline, merge, reading};

    #[test]
    fn status_tracks_the_stream_and_preserves_non_control_states() {
        assert_eq!(headline(Some((1920, 1080)), None), "1920 × 1080");
        assert_eq!(
            headline(Some((720, 1280)), Some("View only")),
            "720 × 1280 · View only"
        );
        assert_eq!(headline(None, Some("Terminal")), "Terminal");
        assert!(!headline(None, None).contains('×'));
    }

    #[test]
    fn unavailable_latency_is_not_zero_and_rates_are_rounded() {
        assert_eq!(reading(None), "—");
        assert_eq!(reading(Some(0.)), "0");
        assert_eq!(reading(Some(0.4)), "0.4");
        assert_eq!(reading(Some(59.94)), "60");
        assert_eq!(reading(Some(121.3)), "121");
    }

    #[test]
    fn each_stream_contributes_only_its_own_part_of_the_glass() {
        let mut field = Vec::new();
        merge(&mut field, &[40, 80, 120, 255, 0, 0, 0, 0], [2, 1]);
        assert_eq!(field, [40, 80, 120, 255, 16, 20, 32, 255]);
        merge(&mut field, &[0, 0, 0, 0, 50, 90, 130, 255], [2, 1]);
        merge(&mut field, &[255; 4], [2, 1]);
        assert_eq!(field, [40, 80, 120, 255, 50, 90, 130, 255]);
    }
}
