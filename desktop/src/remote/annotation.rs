//! Preview the current gesture locally. Only the completed stroke goes to
//! the host, which owns undo history and shows committed marks in the video.
use super::*;
use airhand_proto::session::Annotation;
use std::borrow::Cow;

const RED: u32 = 0xff4254;
const MAX_POINTS: usize = 2048;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tool {
    Pen,
    Line,
    Arrow,
    Rectangle,
    Ellipse,
}

#[derive(Clone, Copy)]
enum Edit {
    Tool(Tool),
    Color(u32),
    Thick,
    Undo,
    Clear,
    End,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Target {
    sid: u32,
    generation: u32,
    display: u8,
    width: u32,
    height: u32,
}

impl Target {
    fn command(self, action: Annotation) -> Command {
        Command::Annotate {
            sid: self.sid,
            generation: self.generation,
            action,
        }
    }
}

#[derive(Default)]
pub(super) struct Drawing {
    offer: Option<(u32, u32)>,
    board: Option<Board>,
}

impl Drawing {
    pub(super) fn active(&self) -> bool {
        self.board.is_some()
    }

    fn update(&mut self, sid: Option<u32>, generation: u32) {
        let offer = sid.filter(|_| generation != 0).map(|id| (id, generation));
        if self.offer != offer {
            // The host has already retired the old overlay. Never clear or
            // finish a pending stroke against the new generation.
            self.board = None;
            self.offer = offer;
        }
    }
}

struct Board {
    target: Target,
    tool: Tool,
    color: u32,
    thick: bool,
    // Empty between gestures. Geometry is in physical display pixels, not
    // video pixels or unit coordinates (which would skew arrowheads).
    points: Vec<(f64, f64)>,
}

impl Board {
    fn new(target: Target) -> Self {
        Self {
            target,
            tool: Tool::Pen,
            color: RED,
            thick: false,
            points: Vec::new(),
        }
    }

    fn sample(
        &mut self,
        tile: VideoRect,
        pos: Point<Pixels>,
        pressed: Option<bool>,
    ) -> Option<Annotation> {
        let x = (pos.x.as_f32() - tile.left) / tile.width;
        let y = (pos.y.as_f32() - tile.top) / tile.height;
        if pressed == Some(true) {
            self.points.clear();
            // Never begin a mark in the letterbox. Once started, keep a
            // drag on this screen even when released outside the picture.
            if !(0.0..1.0).contains(&x) || !(0.0..1.0).contains(&y) {
                return None;
            }
        } else if self.points.is_empty() {
            return None;
        }
        let x = f64::from(x.clamp(0., 1.)) * f64::from(self.target.width - 1);
        let y = f64::from(y.clamp(0., 1.)) * f64::from(self.target.height - 1);
        if self.tool != Tool::Pen {
            self.points.truncate(1);
            self.points.push((x, y));
        } else if self
            .points
            .last()
            .is_none_or(|&(a, b)| (x - a).hypot(y - b) >= 0.5)
        {
            if self.points.len() == MAX_POINTS {
                // Decimate in place, preserving the start and making room
                // for the latest point without splitting undo history.
                for i in 1..MAX_POINTS / 2 {
                    self.points[i] = self.points[i * 2];
                }
                self.points.truncate(MAX_POINTS / 2);
            }
            self.points.push((x, y));
        }
        if pressed == Some(false) {
            let stroke = self.stroke();
            self.points.clear();
            return stroke;
        }
        None
    }

    // Expand shapes in display pixels the same way for preview and submission.
    // In particular, don't append the arrow wings to the live gesture.
    fn stroke(&self) -> Option<Annotation> {
        let &(x, y) = self.points.first()?;
        let Target { width, height, .. } = self.target;
        let scale = f64::from(width.min(height)) / 1080.;
        let weight = if self.thick { 2. } else { 1. };
        let width_px = ((4. * scale).round().max(2.) * weight).min(32.);
        // Long pen gestures need only the normalized output, not a copy of
        // every raw sample for every frame.
        let mut points = Cow::Borrowed(self.points.as_slice());
        if self.tool == Tool::Pen {
            // Some host renderers skip a zero-length segment.
            if points.len() == 1 {
                let step = if x < f64::from(width) / 2. { 1. } else { -1. };
                points.to_mut().push((x + step, y));
            }
        } else {
            let &(u, v) = points.get(1)?;
            let (dx, dy) = (u - x, v - y);
            let length = dx.hypot(dy);
            if length < 1. {
                return None;
            }
            match self.tool {
                Tool::Rectangle => {
                    points = Cow::Owned(vec![(x, y), (u, y), (u, v), (x, v), (x, y)]);
                }
                Tool::Ellipse => {
                    let mut ellipse: Vec<_> = (0..96)
                        .map(|i| {
                            let angle = f64::from(i) * std::f64::consts::PI / 48.;
                            (
                                x + dx * (1. + angle.cos()) / 2.,
                                y + dy * (1. + angle.sin()) / 2.,
                            )
                        })
                        .collect();
                    ellipse.push(ellipse[0]);
                    points = Cow::Owned(ellipse);
                }
                Tool::Arrow => {
                    let f = (5. * width_px / length).min(0.45);
                    let wing = |side: f64| {
                        (
                            u - (dx + side * dy * 0.55) * f,
                            v - (dy - side * dx * 0.55) * f,
                        )
                    };
                    points.to_mut().extend([wing(1.), (u, v), wing(-1.)]);
                }
                Tool::Line | Tool::Pen => {}
            }
        }
        let unit = |p: f64, size: u32| {
            ((p / f64::from(size - 1)).clamp(0., 1.) * f64::from(u16::MAX)).round() as u16
        };
        Some(Annotation::Stroke {
            display: self.target.display,
            color: self.color,
            width: width_px as u8,
            points: points
                .iter()
                .map(|&(x, y)| (unit(x, width), unit(y, height)))
                .collect(),
        })
    }
}

fn preview_point(tile: VideoRect, (x, y): (u16, u16)) -> Point<Pixels> {
    let unit = |v| f32::from(v) / f32::from(u16::MAX);
    point(
        px(tile.left + unit(x) * tile.width),
        px(tile.top + unit(y) * tile.height),
    )
}

fn preview_path(tile: VideoRect, points: &[(u16, u16)], line_width: f32) -> Option<Path> {
    let (&start, rest) = points.split_first()?;
    let mut path = PathBuilder::default().with_style(PathStyle::Stroke(StrokeOptions {
        line_width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Default::default()
    }));
    path.move_to(preview_point(tile, start));
    for &p in rest {
        path.line_to(preview_point(tile, p));
    }
    path.build().ok()
}

fn privacy_blocks_marks(privacy: Option<PrivacyState>, requested: bool) -> bool {
    match privacy {
        // A pending privacy request may precede the host's Starting event.
        None | Some(PrivacyState::Off) => requested,
        Some(PrivacyState::Failed | PrivacyState::Unavailable | PrivacyState::NotAllowed) => false,
        _ => true,
    }
}

impl Remote {
    // Independent of interactive(): normal remote input is gated off while
    // drawing, but a live, permitted single desktop is still required.
    fn annotation_target(&self) -> Option<Target> {
        let (sid, generation) = self.annotation.offer?;
        let [screen] = self.screens.shown.as_slice() else {
            return None;
        };
        if self.sid() != Some(sid)
            || !matches!(self.phase, Phase::Live)
            || self.launch.mode != ConnectionMode::Control
            || !matches!(
                self.platform,
                Some(Platform::Windows | Platform::Mac | Platform::Linux)
            )
            || self.view_only
            || self.settings.video_paused
            || self.tiles[0].is_none()
            || screen.width < 2
            || screen.height < 2
            || privacy_blocks_marks(self.privacy, self.launch.device.auto_privacy)
        {
            return None;
        }
        Some(Target {
            sid,
            generation,
            display: screen.index,
            width: screen.width,
            height: screen.height,
        })
    }

    pub(super) fn annotation_status(&mut self, generation: u32) {
        if generation == 0 && self.annotation.active() {
            self.notice = Some(
                tr(
                    "对方暂时无法显示标注，已结束标注。",
                    "The host can't display annotations right now. Annotation ended.",
                )
                .into(),
            );
        }
        self.annotation.update(self.sid(), generation);
    }

    pub(super) fn stop_annotation(&mut self) {
        if let Some(board) = self.annotation.board.take()
            && self.sid() == Some(board.target.sid)
        {
            self.send(board.target.command(Annotation::Clear));
        }
    }

    pub(super) fn annotation_preview(&self) -> Option<AnyElement> {
        let board = self.annotation.board.as_ref()?;
        let target = self.annotation_target()?;
        if target != board.target {
            return None;
        }
        let tile = self.tiles[0]?;
        let Annotation::Stroke {
            color,
            width,
            points,
            ..
        } = board.stroke()?
        else {
            return None;
        };
        let scale = (tile.width / target.width as f32).min(tile.height / target.height as f32);
        Some(
            canvas(
                |_, _, _| (),
                move |_, _, window, _| {
                    // Project against the full (possibly panned) tile, then
                    // clip the ink to it and the video viewport.
                    let mask = ContentMask {
                        bounds: Bounds::new(
                            point(px(tile.left), px(tile.top)),
                            size(px(tile.width), px(tile.height)),
                        ),
                    };
                    window.with_content_mask(Some(mask), |window| {
                        // Match the host's dark outline on light backgrounds.
                        let ink = (f32::from(width) * scale).max(1.);
                        for (line_width, tint) in [(ink + 2. * scale, 0x242424), (ink, color)] {
                            if let Some(path) = preview_path(tile, &points, line_width) {
                                window.paint_path(path, rgb(tint));
                            }
                        }
                    });
                },
            )
            .absolute()
            .size_full()
            .into_any_element(),
        )
    }

    pub(super) fn annotate_pointer(
        &mut self,
        pos: Point<Pixels>,
        pressed: Option<bool>,
        cx: &mut Context<Self>,
    ) -> bool {
        let target = self.annotation_target();
        let Some(board) = &mut self.annotation.board else {
            return false;
        };
        if board.points.is_empty() && pressed != Some(true) {
            return true;
        }
        // Native playback and a static desktop can both go without GPUI
        // frames. Invalidate on move and also when removing the preview.
        cx.notify();
        if Some(board.target) != target {
            board.points.clear();
        } else if let Some(tile) = self.tiles[0]
            && let Some(stroke) = board.sample(tile, pos, pressed)
        {
            let command = board.target.command(stroke);
            self.send(command);
        }
        true
    }

    fn edit_annotation(&mut self, edit: Edit) {
        let current = self.annotation_target();
        let Some(board) = &mut self.annotation.board else {
            return;
        };
        let target = board.target;
        if current != Some(target) && !matches!(edit, Edit::End) {
            return;
        }
        board.points.clear();
        match edit {
            Edit::Tool(tool) => board.tool = tool,
            Edit::Color(color) => board.color = color,
            Edit::Thick => board.thick = !board.thick,
            Edit::Undo => self.send(target.command(Annotation::Undo)),
            Edit::Clear => self.send(target.command(Annotation::Clear)),
            Edit::End => self.stop_annotation(),
        }
    }

    pub(super) fn annotation_key(&mut self, key: &Keystroke, down: bool) {
        let Some(board) = &mut self.annotation.board else {
            return;
        };
        let mods = key.modifiers;
        let undo = key.key == "z" && (mods.control || mods.platform) && !mods.shift && !mods.alt;
        if !down || !(undo || key.key == "escape") {
            return;
        }
        if !board.points.is_empty() {
            board.points.clear();
        } else {
            self.edit_annotation(if undo { Edit::Undo } else { Edit::End });
        }
    }

    pub(super) fn annotation_button(&self, sid: u32, cx: &mut Context<Self>) -> Option<Button> {
        let target = self.annotation_target().filter(|t| t.sid == sid)?;
        let active = self.annotation.active();
        Some(
            tools::command(
                cx,
                "annotate",
                "pencil",
                tr("屏幕标注", "Annotate screen"),
                active,
            )
            .toggled(active)
            .on_click(cx.listener(move |this, _, w, cx| {
                if !w.is_window_active()
                    || this.annotation_target() != Some(target)
                    || this.annotation.active() != active
                {
                    return;
                }
                if this.annotation.active() {
                    this.stop_annotation();
                } else {
                    this.release();
                    this.stop_capture();
                    this.dock.panel = Some(Panel::More);
                    this.annotation.board = Some(Board::new(target));
                }
                w.focus(&this.focus, cx);
                cx.notify();
            })),
        )
    }

    pub(super) fn annotation_panel(&self, sid: u32, cx: &mut Context<Self>) -> Div {
        let mut shapes = tools::grid(6);
        let Some(board) = &self.annotation.board else {
            return shapes;
        };
        let target = board.target;
        let control = |button: Button, edit: Edit| {
            button.on_click(cx.listener(move |this, _, w, cx| {
                if w.is_window_active()
                    && this.sid() == Some(sid)
                    && this
                        .annotation
                        .board
                        .as_ref()
                        .is_some_and(|b| b.target == target)
                {
                    this.edit_annotation(edit);
                    w.focus(&this.focus, cx);
                    cx.notify();
                }
            }))
        };
        let select = |button: Button, active: bool| {
            button.toggled(active).when(active, |b| {
                b.bg(shade(BLUE).opacity(0.12)).text_color(shade(BLUE))
            })
        };
        let icon_button = |button: Button| {
            button
                .ghost()
                .compact()
                .cursor_pointer()
                .w_full()
                .min_w_0()
                .h(px(32.))
                .rounded(px(8.))
                .text_color(shade(TEXT))
        };
        let tool_button = |id: &'static str, glyph: &'static str, title: &'static str| {
            tools::help(
                icon_button(Button::new(id))
                    .icon(icon(glyph, 16.))
                    .accessibility_label(title),
                title,
                cx,
            )
        };
        for (tool, icon, title) in [
            (Tool::Pen, "pen", tr("画笔", "Pen")),
            (Tool::Line, "slash", tr("直线", "Line")),
            (Tool::Arrow, "move-up-right", tr("箭头", "Arrow")),
            (
                Tool::Rectangle,
                "rectangle-horizontal",
                tr("矩形", "Rectangle"),
            ),
            (Tool::Ellipse, "ellipse", tr("椭圆", "Ellipse")),
        ] {
            shapes = shapes.child(control(
                select(tool_button(icon, icon, title), board.tool == tool),
                Edit::Tool(tool),
            ));
        }
        shapes = shapes.child(control(
            select(
                tool_button("ink-thick", "bold", tr("加粗", "Thick stroke")),
                board.thick,
            ),
            Edit::Thick,
        ));
        let mut colors = tools::grid(6);
        for (color, title) in [
            (RED, tr("红色", "Red")),
            (0xffd33d, tr("黄色", "Yellow")),
            (0x32da83, tr("绿色", "Green")),
            (0x38baff, tr("蓝色", "Blue")),
        ] {
            let selected = board.color == color;
            let swatch = icon_button(Button::new(("ink", color as usize)))
                .accessibility_label(title)
                .toggled(selected)
                .child(
                    row()
                        .justify_center()
                        .size(px(21.))
                        .rounded_full()
                        .when(selected, |c| c.border_1().border_color(shade(TEXT)))
                        .child(
                            dot(color)
                                .size(px(14.))
                                .border_1()
                                .border_color(shade(LINE)),
                        ),
                );
            colors = colors.child(control(tools::help(swatch, title, cx), Edit::Color(color)));
        }
        colors = colors
            .child(control(
                tool_button(
                    "ink-undo",
                    "undo",
                    tr("撤销上一笔 (Ctrl/⌘+Z)", "Undo last stroke (Ctrl/⌘+Z)"),
                ),
                Edit::Undo,
            ))
            .child(control(
                tool_button("ink-clear", "trash", tr("清空标注", "Clear annotations")),
                Edit::Clear,
            ));
        column()
            .w_full()
            .gap_2()
            .flex_none()
            .child(shapes)
            .child(colors)
            .child(tools::divider())
            .child(
                tools::line()
                    .justify_between()
                    .child(tools::section_label(tr("松开鼠标后发送标注", "Release to send")).pl_2())
                    .child(control(
                        tools::help(
                            tools::toggle(cx, "ink-end", tr("结束标注", "End annotation"), false)
                                .text_color(shade(BLUE)),
                            tr(
                                "清空标注并恢复控制 (Esc)",
                                "Clear marks and resume control (Esc).",
                            ),
                            cx,
                        ),
                        Edit::End,
                    )),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;

    const SCREEN: Target = Target {
        sid: 3,
        generation: 7,
        display: 2,
        width: 1920,
        height: 1080,
    };
    const TILE: VideoRect = VideoRect {
        left: 100.,
        top: 40.,
        width: 960.,
        height: 540.,
    };

    fn pos(x: f32, y: f32) -> Point<Pixels> {
        point(px(x), px(y))
    }

    #[test]
    fn preview_tracks_the_drag_without_consuming_or_submitting_it() {
        for tool in [
            Tool::Pen,
            Tool::Line,
            Tool::Arrow,
            Tool::Rectangle,
            Tool::Ellipse,
        ] {
            let mut board = Board::new(SCREEN);
            board.tool = tool;
            board.thick = true;
            board.color = 0x38baff;
            assert!(board.sample(TILE, pos(110., 50.), Some(true)).is_none());
            assert!(board.sample(TILE, pos(250., 150.), None).is_none());
            let first = board.stroke().unwrap();
            let last = pos(550., 190.);
            assert!(board.sample(TILE, last, None).is_none());
            let preview = board.stroke().unwrap();
            assert_ne!(first, preview);
            let Annotation::Stroke {
                color,
                width,
                points,
                ..
            } = &preview
            else {
                panic!()
            };
            assert_eq!((*color, *width), (0x38baff, 8));
            assert!(preview_path(TILE, points, 4.).is_some());
            assert_eq!(board.sample(TILE, last, Some(false)), Some(preview));
            assert!(board.stroke().is_none());
        }
    }

    #[test]
    fn preview_uses_the_whole_tile_even_when_partially_offscreen() {
        let mut board = Board::new(SCREEN);
        let start = pos(520., 90.);
        board.sample(TILE, start, Some(true));
        board.sample(TILE, pos(-1., 650.), None);
        let Some(Annotation::Stroke { points, .. }) = board.stroke() else {
            panic!()
        };
        let p = preview_point(TILE, points[0]);
        assert!((p.x - start.x).abs() < px(0.01) && (p.y - start.y).abs() < px(0.01));
        let panned = VideoRect {
            left: -180.,
            top: -85.,
            ..TILE
        };
        assert_eq!(preview_point(panned, points[1]), pos(-180., 455.));
        board.points.clear();
        assert!(board.stroke().is_none());
        assert!(board.sample(TILE, start, Some(false)).is_none());
    }

    #[test]
    fn pending_and_active_privacy_block_marks() {
        use PrivacyState::*;
        assert!(!privacy_blocks_marks(None, false));
        assert!(privacy_blocks_marks(None, true));
        assert!(privacy_blocks_marks(Some(Off), true));
        for state in [Starting, On, ScreenOnly] {
            assert!(privacy_blocks_marks(Some(state), false));
        }
        assert!(!privacy_blocks_marks(Some(Failed), true));
    }

    #[test]
    fn revoked_or_changed_offer_discards_the_gesture() {
        for (sid, generation) in [(Some(3), 0), (Some(3), 8), (Some(4), 7), (None, 7)] {
            let mut drawing = Drawing::default();
            drawing.update(Some(3), 7);
            let mut board = Board::new(SCREEN);
            board.sample(TILE, pos(100., 40.), Some(true));
            drawing.board = Some(board);
            drawing.update(Some(3), 7);
            assert!(drawing.active());
            drawing.update(sid, generation);
            assert!(!drawing.active());
            assert_eq!(drawing.offer.is_some(), generation != 0 && sid.is_some());
        }
    }

    #[test]
    fn only_a_drag_starting_inside_the_tile_submits_a_line() {
        let mut board = Board::new(SCREEN);
        board.tool = Tool::Line;
        board.thick = true;
        let center = pos(580., 310.);
        for start in [pos(99., 50.), pos(1060., 50.), center] {
            assert!(board.sample(TILE, start, Some(true)).is_none());
            assert!(board.sample(TILE, center, Some(false)).is_none());
        }
        assert!(board.sample(TILE, center, Some(true)).is_none());
        assert!(board.sample(TILE, pos(750., 90.), None).is_none());
        let action = board.sample(TILE, pos(-50., 600.), Some(false)).unwrap();
        assert_eq!(
            SCREEN.command(action),
            Command::Annotate {
                sid: 3,
                generation: 7,
                action: Annotation::Stroke {
                    display: 2,
                    color: RED,
                    width: 8,
                    points: vec![(32768, 32768), (0, 65535)],
                },
            }
        );
        assert!(board.sample(TILE, center, Some(false)).is_none());
    }

    #[test]
    fn reverse_drags_close_shapes_and_arrow_wings_use_screen_pixels() {
        let path = |tool| {
            let mut board = Board::new(SCREEN);
            board.tool = tool;
            board.sample(TILE, pos(940., 500.), Some(true));
            let mark = board.sample(TILE, pos(200., 100.), Some(false)).unwrap();
            assert!(mark.valid());
            let Annotation::Stroke { points, .. } = mark else {
                panic!()
            };
            points
        };
        let arrow = path(Tool::Arrow);
        let (start, tip) = (arrow[0], arrow[1]);
        assert_eq!(arrow[3], tip);
        let len = |(x, y): (u16, u16)| {
            (f64::from(x.abs_diff(tip.0)) * 1919.).hypot(f64::from(y.abs_diff(tip.1)) * 1079.)
                / 65535.
        };
        assert!(len(arrow[2]) > 20.);
        assert!((len(arrow[2]) - len(arrow[4])).abs() < 0.1);
        assert_eq!(
            path(Tool::Rectangle),
            [start, (tip.0, start.1), tip, (start.0, tip.1), start]
        );
        let ellipse = path(Tool::Ellipse);
        assert_eq!(ellipse.len(), 97);
        assert_eq!(ellipse.first(), ellipse.last());
    }

    #[test]
    fn pen_click_and_long_drag_both_fit_one_stroke() {
        let mut board = Board::new(SCREEN);
        let origin = pos(100., 40.);
        board.sample(TILE, origin, Some(true));
        let Some(Annotation::Stroke { points, .. }) = board.sample(TILE, origin, Some(false))
        else {
            panic!()
        };
        assert_eq!(points.len(), 2);
        assert_ne!(points[0], points[1]);
        board.sample(TILE, origin, Some(true));
        for i in 0..10_000 {
            let p = pos(200. + (i % 600) as f32, 90. + (i % 100) as f32);
            assert!(board.sample(TILE, p, None).is_none());
        }
        let mark = board.sample(TILE, pos(1060., 580.), Some(false)).unwrap();
        assert!(mark.valid());
        let Annotation::Stroke { points, .. } = mark else {
            panic!()
        };
        assert_eq!(points.first(), Some(&(0, 0)));
        assert_eq!(points.last(), Some(&(65535, 65535)));
    }
}
