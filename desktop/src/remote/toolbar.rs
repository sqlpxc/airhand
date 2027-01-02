//! One floating control surface in windowed and fullscreen sessions.
use super::*;
use gpui_kit::component::Disableable;
use serde::{Deserialize, Serialize};

pub(super) mod glass;
mod popup;
use glass::{Bar, THICKNESS, action, danger, selected};
const MARGIN: f32 = 8.;
const MARK_LENGTH: f32 = 64.;
const HANDLE_LENGTH: f32 = MARK_LENGTH + 20.;
const HANDLE_THICKNESS: f32 = 14.;
const MARK_THICKNESS: f32 = 4.;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Edge {
    #[default]
    Top,
    Bottom,
    Left,
    Right,
}

impl Edge {
    pub(super) fn side(self) -> bool {
        matches!(self, Self::Left | Self::Right)
    }

    fn icon(self) -> &'static str {
        match self {
            Self::Top => "panel-top",
            Self::Bottom => "panel-bottom",
            Self::Left => "panel-left",
            Self::Right => "panel-right",
        }
    }

    fn place(
        self,
        area: VideoRect,
        length: f32,
        thickness: f32,
        inset: f32,
        anchor: Option<[f32; 2]>,
    ) -> VideoRect {
        let (width, height) = if self.side() {
            (thickness, length)
        } else {
            (length, thickness)
        };
        let [u, v] = anchor.unwrap_or(match self {
            Self::Top => [0.5, 0.],
            Self::Bottom => [0.5, 1.],
            Self::Left => [0., 0.5],
            Self::Right => [1., 0.5],
        });
        let at = |span: f32, unit: f32| {
            let span = span.max(0.);
            let margin = inset.min(span * 0.5);
            (unit * span).clamp(margin, span - margin)
        };
        VideoRect {
            left: area.left + at(area.width - width, u),
            top: area.top + at(area.height - height, v),
            width: width.min(area.width),
            height: height.min(area.height),
        }
    }

    fn floating(self, area: VideoRect, length: f32, anchor: Option<[f32; 2]>) -> VideoRect {
        self.place(area, length, THICKNESS, MARGIN, anchor)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Toolbar {
    #[serde(default)]
    pub(super) edge: Edge,
    #[serde(default)]
    pub(super) pinned: bool,
}

impl Global for Toolbar {}

pub(super) struct BarLayout {
    pub hit: VideoRect,
    pub paint: VideoRect,
    content: Option<Div>,
}

impl Toolbar {
    /// Always dock against the viewport, not the picture. Letterboxing,
    /// a new frame size or pinning the revealed bar must not move it.
    pub(super) fn layout(
        self,
        area: VideoRect,
        actions: Option<Bar>,
        anchor: Option<[f32; 2]>,
    ) -> BarLayout {
        let handle = self
            .edge
            .place(area, HANDLE_LENGTH, HANDLE_THICKNESS, 0., None);
        let Some(actions) = actions else {
            return BarLayout {
                hit: handle,
                paint: self
                    .edge
                    .place(handle, MARK_LENGTH, MARK_THICKNESS, 0., None),
                content: None,
            };
        };
        let side = self.edge.side();
        let span = if side { area.height } else { area.width };
        let (content, length) = actions.build(side, span - 2. * MARGIN);
        let paint = self.edge.floating(area, length, anchor);
        // Keep the pointer over the auto-hide target while crossing the gap.
        // Never stretch the hitbox back to the edge after a manual drag.
        let hit = if !self.pinned && anchor.is_none() {
            paint.union(handle)
        } else {
            paint
        };
        BarLayout {
            hit,
            paint,
            content: Some(content),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Panel {
    Position,
    Safety,
    Quality,
    Keyboard,
    Mouse,
    #[cfg(any(windows, target_os = "macos"))]
    Files,
    More,
    Performance,
    FrameDetails,
    Screens,
}

impl Panel {
    fn root(self) -> Self {
        match self {
            Self::FrameDetails => Self::Performance,
            other => other,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct LinkStats {
    pub path: &'static str,
    pub fps: f32,
    pub rtt_ms: Option<f32>,
}

impl Default for Toolbar {
    fn default() -> Self {
        Self {
            edge: Edge::Top,
            pinned: true,
        }
    }
}

#[derive(Default)]
pub(super) struct Dock {
    pub toolbar: Toolbar,
    pub revealed: bool,
    pub panel: Option<Panel>,
    pub quality: quality::Editor,
    hit: Option<VideoRect>,
    bar: Option<VideoRect>,
    popup: Option<VideoRect>,
    pivot: Option<f32>,
    anchor: Option<[f32; 2]>,
    drag: Option<Drag>,
    hide: Option<Task<()>>,
    frost: glass::Frost,
    pub(super) stats: Option<LinkStats>,
    hint: Option<(&'static str, &'static str)>,
    pub(super) help: Option<&'static str>,
}

struct Drag {
    start: Point<Pixels>,
    origin: VideoRect,
    moved: bool,
}

impl Drag {
    fn anchor(&mut self, position: Point<Pixels>, area: VideoRect) -> Option<[f32; 2]> {
        let delta = position - self.start;
        if !self.moved && delta.x.abs() + delta.y.abs() < px(4.) {
            return None;
        }
        // Always measure from the initial press. Snapping at an edge or
        // skipping a display frame must not accumulate rounding errors.
        self.moved = true;
        let r = self.origin;
        Some([
            ((r.left + delta.x.as_f32() - area.left) / (area.width - r.width).max(1.))
                .clamp(0., 1.),
            ((r.top + delta.y.as_f32() - area.top) / (area.height - r.height).max(1.))
                .clamp(0., 1.),
        ])
    }
}

impl Dock {
    pub(super) fn new(window: &Window, cx: &mut Context<Remote>) -> Self {
        cx.observe_global_in::<Toolbar>(window, |this, _, cx| {
            if this.dock.toolbar.edge != cx.global::<Toolbar>().edge {
                this.dock.anchor = None;
            }
            this.dock.toolbar = *cx.global::<Toolbar>();
            cx.notify();
        })
        .detach();
        Self {
            toolbar: *cx.global::<Toolbar>(),
            ..Self::default()
        }
    }

    pub(super) fn cancel_interaction(&mut self) {
        self.drag = None;
        self.quality.cancel_drag();
        self.hide = None;
        self.revealed = false;
        self.hint = None;
        self.help = None;
        if !self.toolbar.pinned {
            self.anchor = None;
        }
    }

    pub(super) fn reset(&mut self, w: &mut Window) {
        self.cancel_interaction();
        self.panel = None;
        self.quality = Default::default();
        self.hit = None;
        self.bar = None;
        self.popup = None;
        self.pivot = None;
        self.stats = None;
        self.clear_frost(w);
    }

    pub(super) fn clear_frost(&mut self, w: &mut Window) {
        self.frost.clear(w);
    }

    pub(super) fn dragging(&self) -> bool {
        self.drag.is_some()
    }

    pub(super) fn blocks(&self, point: Point<Pixels>) -> bool {
        self.drag.is_some()
            || self.quality.adjusting()
            || self
                .bounds()
                .into_iter()
                .flatten()
                .any(|r| r.contains(point))
    }

    pub(super) fn bounds(&self) -> [Option<VideoRect>; 2] {
        [self.hit, self.popup]
    }

    pub(super) fn has_popup(&self) -> bool {
        self.popup.is_some()
    }

    /// Remember the trigger's relative position so a dragged bar, resize or
    /// fullscreen transition moves the menu with its button.
    pub(super) fn aim(&mut self, w: &Window) {
        self.help = None;
        let point = w.mouse_position();
        self.pivot = self.bar.filter(|bar| bar.contains(point)).map(|bar| {
            if self.toolbar.edge.side() {
                (point.y.as_f32() - bar.top) / bar.height
            } else {
                (point.x.as_f32() - bar.left) / bar.width
            }
        });
    }

    fn hint(
        &mut self,
        id: &'static str,
        title: &'static str,
        hovered: bool,
        cx: &mut Context<Remote>,
    ) {
        if hovered {
            self.hint = Some((id, title));
        } else if self.hint.is_some_and(|(active, _)| id == active) {
            self.hint = None;
        } else {
            return;
        }
        cx.notify();
    }
}

pub(super) fn button(id: &'static str, glyph: &'static str, title: &'static str) -> Button {
    Button::new(id)
        .compact()
        .icon(icon(glyph, 16.))
        .accessibility_label(title)
        .tooltip(title)
}

impl Remote {
    fn save_toolbar(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if crate::preferences::resetting(cx) {
            self.dock.toolbar = *cx.global::<Toolbar>();
            return;
        }
        let settings = self.dock.toolbar;
        if self.dock.panel == Some(Panel::Position) {
            self.dock.panel = None;
        }
        self.dock.revealed = false;
        self.dock.hide = None;
        self.dock.hint = None;
        cx.set_global(settings);
        let view = cx.weak_entity();
        crate::preferences::save_toolbar(settings, cx, move |cx| {
            let _ = view.update(cx, |this, cx| {
                this.notice = Some(
                    tr(
                        "工具栏设置仅本次生效，无法保存。",
                        "Toolbar changed for this run only. Could not save preferences.",
                    )
                    .into(),
                );
                cx.notify();
            });
        });
        w.focus(&self.focus, cx);
        cx.notify();
    }

    fn expanded(&self) -> bool {
        self.dock.toolbar.pinned
            || self.dock.revealed
            || self.dock.drag.is_some()
            || self.dock.panel.is_some()
            || self.access.confirming()
            || self.access.pending()
            || self.tools.capture_active()
            || self.mouse.capturing()
            || self.screen_state().is_some()
            || self.has_notice()
    }

    pub(super) fn viewport(&self, w: &Window) -> VideoRect {
        // The caption is the only window chrome in the video layout. Neither
        // the bar nor any of its transient panels changes a tile or encoder.
        VideoRect::below_header(w.viewport_size(), caption_height(w))
    }

    fn position_picker(&self, cx: &mut Context<Self>) -> Div {
        let mut panel = row().w_full().gap(px(3.));
        for (edge, title) in [
            (Edge::Top, tr("停靠顶部", "Dock at top")),
            (Edge::Bottom, tr("停靠底部", "Dock at bottom")),
            (Edge::Left, tr("停靠左侧", "Dock left")),
            (Edge::Right, tr("停靠右侧", "Dock right")),
        ] {
            let active = self.dock.toolbar.edge == edge;
            panel = panel.child(
                tools::help(tools::button(edge.icon(), active, cx), title, cx)
                    .flex_1()
                    .h(px(32.))
                    .rounded(px(10.))
                    .cursor_pointer()
                    .icon(icon(edge.icon(), 17.))
                    .accessibility_label(title)
                    .disabled(crate::preferences::resetting(cx))
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.dock.toolbar.edge = edge;
                        this.dock.anchor = None;
                        this.save_toolbar(w, cx);
                    })),
            );
        }
        panel
    }

    fn identity_row(&self) -> Div {
        // Read the authenticated code from this connection on every render.
        let code = self
            .connection
            .as_ref()
            .map(|c| c.info.safety.as_str())
            .unwrap_or_default();
        column()
            .gap_2()
            .w_full()
            .child(
                div()
                    .py_2()
                    .text_center()
                    .rounded(px(10.))
                    .bg(wash())
                    .text_color(shade(BLUE))
                    .text_size(px(21.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(code.to_owned()),
            )
            .child(
                note(tr(
                    "请与对方设备上的安全码核对。不一致请立即断开。",
                    "Compare with the code on the remote device. Disconnect if they differ.",
                ))
                .w_full(),
            )
    }

    // App-list rows must always be reachable, even when pinned. Terminal
    // windows have a tab strip of their own and never mount the video dock.
    pub(super) fn session_content(&self, content: AnyElement) -> AnyElement {
        if self.apps.choices.is_none() {
            return content;
        }
        let gap = px(2. * MARGIN + THICKNESS);
        column()
            .flex_1()
            .min_h_0()
            .bg(session_material())
            .map(|body| match self.dock.toolbar.edge {
                Edge::Top => body.pt(gap),
                Edge::Bottom => body.pb(gap),
                Edge::Left => body.pl(gap),
                Edge::Right => body.pr(gap),
            })
            .child(content)
            .into_any_element()
    }

    fn grip(&self, side: bool, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        div()
            .id("toolbar-grip")
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .cursor(if self.dock.drag.is_some() {
                CursorStyle::ClosedHand
            } else {
                CursorStyle::OpenHand
            })
            .text_color(rgba(0xffffff99))
            .hover(|s| s.text_color(white()).bg(rgba(0xffffff16)))
            .rounded(px(9.))
            .child(icon(
                if side {
                    "grip-horizontal"
                } else {
                    "grip-vertical"
                },
                17.,
            ))
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                this.dock.hint(
                    "grip",
                    tr("拖动 · 点击换边", "Drag · Click to dock"),
                    *hovered,
                    cx,
                );
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    if let Some(origin) = this.dock.bar {
                        this.dock.hide = None;
                        this.dock.drag = Some(Drag {
                            start: event.position,
                            origin,
                            moved: false,
                        });
                        cx.notify();
                    }
                }),
            )
    }

    // An occluding bar prevents the root div's on_mouse_move from firing
    // until the pointer leaves the bar. Listen during window capture instead,
    // including the first motion before the mouse-down has caused a redraw.
    fn drag_listener(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let motion = cx.listener(|this, event: &MouseMoveEvent, w, cx| {
            if !this.dock.dragging() {
                return;
            }
            if event.pressed_button != Some(MouseButton::Left) {
                this.dock.drag = None;
                cx.notify();
            } else {
                if this.move_toolbar(event.position, w) {
                    cx.notify();
                }
                cx.stop_propagation();
            }
        });
        let release = cx.listener(|this, event: &MouseUpEvent, w, cx| {
            if this.dock.dragging() {
                this.move_toolbar(event.position, w);
                this.drop_toolbar(w, cx);
            }
        });
        canvas(
            |_, _, _| (),
            move |_, _, window, _| {
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, w, cx| {
                    if phase == DispatchPhase::Capture {
                        motion(event, w, cx);
                    }
                });
                window.on_mouse_event(move |event: &MouseUpEvent, phase, w, cx| {
                    if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
                        release(event, w, cx);
                    }
                });
            },
        )
        .absolute()
        .size_0()
    }

    fn move_toolbar(&mut self, position: Point<Pixels>, w: &Window) -> bool {
        if self.terminal.is_some() || self.apps.choices.is_some() {
            return false;
        }
        let area = self.viewport(w);
        let Some(anchor) = self
            .dock
            .drag
            .as_mut()
            .and_then(|d| d.anchor(position, area))
        else {
            return false;
        };
        self.dock.anchor.replace(anchor) != Some(anchor)
    }

    fn drop_toolbar(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some(drag) = self.dock.drag.take() else {
            return;
        };
        if !drag.moved {
            self.toggle_panel(Panel::Position, w);
            self.dock.hint = None;
        } else if !self.dock.toolbar.pinned && !self.dock.blocks(w.mouse_position()) {
            self.hover_toolbar(false, cx);
        }
        w.focus(&self.focus, cx);
        cx.notify();
    }

    fn hover_toolbar(&mut self, hovered: bool, cx: &mut Context<Self>) {
        self.dock.hide = None;
        if !hovered && self.dock.hint.take().is_some() {
            cx.notify();
        }
        if hovered {
            if !self.dock.toolbar.pinned && self.mouse.buttons.is_empty() && !self.dock.revealed {
                self.dock.revealed = true;
                cx.notify();
            }
        } else if self.dock.revealed && self.dock.drag.is_none() {
            self.dock.hide = Some(cx.spawn(async move |view, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(450))
                    .await;
                let _ = view.update(cx, |this, cx| {
                    this.dock.revealed = false;
                    if !this.dock.toolbar.pinned && !this.expanded() {
                        this.dock.anchor = None;
                    }
                    cx.notify();
                });
            }));
        }
    }

    pub(super) fn toolbar(
        &mut self,
        sid: u32,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) -> (AnyElement, Option<AnyElement>) {
        // An application losing focus can remove the only action (Paste once).
        if self.dock.panel == Some(Panel::More) && !self.panel_allowed(Panel::More) {
            self.switch_panel(w);
        }
        #[cfg(any(windows, target_os = "macos"))]
        if self.dock.panel == Some(Panel::Files) && !self.panel_allowed(Panel::Files) {
            self.switch_panel(w);
        }
        let toolbar = self.dock.toolbar;
        let handle = !self.expanded();
        if handle {
            self.dock.anchor = None;
        }
        let actions = (!handle).then(|| self.actions(sid, toolbar.edge.side(), w, cx));
        let anchor = self
            .dock
            .anchor
            .filter(|_| !handle && self.terminal.is_none() && self.apps.choices.is_none());
        let layout = toolbar.layout(self.viewport(w), actions, anchor);
        self.dock.hit = Some(layout.hit);
        self.dock.bar = (!handle).then_some(layout.paint);
        let popup = self.floating_panel(sid, layout.paint, w, cx);
        if let Some(media) = self.media.upgrade() {
            self.dock.frost.update(
                (&layout, self.dock.popup),
                self.pan.moving() || self.dock.drag.as_ref().is_some_and(|d| d.moved),
                &self.tiles,
                &mut self.surfaces,
                &media,
                w,
            );
        }
        let popup = self
            .dock
            .popup
            .zip(popup)
            .map(|(rect, content)| self.dock.frost.flyout(rect, content).into_any_element());
        let bar = self
            .dock
            .frost
            .panel(layout)
            .id("session-toolbar")
            .child(self.drag_listener(cx))
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| this.hover_toolbar(*hovered, cx)))
            .when(handle, |bar| {
                bar.on_any_mouse_down(cx.listener(|this, _, _, cx| {
                    this.hover_toolbar(true, cx);
                }))
            })
            .into_any_element();
        (bar, popup)
    }

    fn launcher(
        &self,
        panel: Panel,
        sid: u32,
        id: &'static str,
        glyph: &'static str,
        title: &'static str,
        cx: &Context<Self>,
    ) -> Button {
        let active = self.dock.panel.map(Panel::root) == Some(panel)
            || (panel == Panel::More && self.dock.panel.is_none() && self.tools.capture_active());
        action(cx, id, glyph, title)
            .aria_expanded(active)
            .when(
                active
                    || (panel == Panel::Mouse && self.mouse.capturing())
                    || (panel == Panel::Keyboard
                        && self.keyboard.locked()
                        && !self.keyboard.shortcut_pending()),
                |b| selected(b, cx),
            )
            .on_click(cx.listener(move |this, _, w, cx| {
                if this.sid() == Some(sid) && w.is_window_active() && this.panel_allowed(panel) {
                    this.toggle_panel(panel, w);
                    w.focus(&this.focus, cx);
                    cx.notify();
                }
            }))
    }

    fn actions(&self, sid: u32, side: bool, window: &Window, cx: &mut Context<Self>) -> Bar {
        let pinned = self.dock.toolbar.pinned;
        let mut bar = Bar::default();
        bar.fixed(self.grip(side, cx), 22.);
        let open = |panel, id, glyph, title| self.launcher(panel, sid, id, glyph, title, cx);
        let compact = !side && window.viewport_size().width < px(720.);
        let performance = self.panel_allowed(Panel::Performance).then(|| {
            open(
                Panel::Performance,
                "performance",
                if compact { "activity" } else { "" },
                tr("网络与性能", "Network & performance"),
            )
        });
        if side {
            bar.side_metrics(self.terminal.is_none(), self.dock.stats, performance);
        } else if window.viewport_size().width >= px(720.) {
            // The first decoded stream drives the toolbar even in stitched
            // view. Its dimensions are independent of local zoom and DPI.
            let resolution = self.surfaces[0]
                .as_ref()
                .and_then(|surface| surface.picture.as_ref())
                .map(|p| (p.width, p.height));
            let mode = if self.view_only {
                ConnectionMode::Watch
            } else {
                self.launch.mode
            };
            let detail = if self.dock.panel == Some(Panel::Position)
                && let Some(hint) = self.dock.help
            {
                Some(hint.into())
            } else if let Some((_, hint)) = self.dock.hint {
                Some(hint.into())
            } else {
                self.dock
                    .stats
                    .is_none()
                    .then(|| self.launch.device.title().into())
            };
            bar.status(resolution, mode, self.dock.stats, detail, performance);
        } else if let Some(button) = performance {
            bar.push(button);
        }
        bar.push(open(
            Panel::Safety,
            "identity",
            "shield-check",
            tr("核对安全码", "Verify safety code"),
        ));
        bar.divider(side);
        if let Some((b, label)) = self.access_button(sid, cx) {
            bar.caption(
                b,
                label,
                if airhand_host::i18n::is_zh() {
                    if self.view_only { 108. } else { 92. }
                } else {
                    134.
                },
            );
        }
        if self.screen_state().is_some() {
            bar.push(
                action(
                    cx,
                    "screen-stop",
                    "square-stop",
                    tr("停止 Airhand Screen 输出", "Stop Airhand Screen"),
                )
                .danger()
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.sid() == Some(sid) {
                        this.stop_screen();
                        cx.notify();
                    }
                })),
            );
        }
        if self.apps.choices.is_none() {
            let (mouse_title, mouse_label) = self.mouse_labels();
            let keys = (
                tr("快捷键与按键映射", "Shortcuts & key mapping"),
                tr("键盘", "Keys"),
            );
            let keys = if !self.shortcut_target().allows(window.is_fullscreen()) {
                keys
            } else if self.keyboard.shortcuts_paused() {
                (
                    tr(
                        "快捷键已暂停，点击画面恢复",
                        "Paused · Click video to resume",
                    ),
                    tr("已暂停", "Paused"),
                )
            } else if self.keyboard.shortcuts_unavailable() {
                (
                    tr(
                        "快捷键未接管，点此重试",
                        "Capture unavailable · Click to retry",
                    ),
                    tr("未接管", "Local"),
                )
            } else if self.keyboard.shortcut_pending() {
                (
                    tr(
                        "等待系统允许接管 · Esc 取消",
                        "Waiting for permission · Esc cancels",
                    ),
                    tr("等待中", "Waiting"),
                )
            } else if self.keyboard.locked() {
                (
                    tr("快捷键发往远端 · Esc 暂停", "Forwarding · Esc to pause"),
                    tr("接管中", "Active"),
                )
            } else {
                keys
            };
            for (panel, id, glyph, title, label, en_width) in [
                (
                    Panel::Quality,
                    "quick-quality",
                    "sliders-horizontal",
                    tr("画质与显示", "Quality & display"),
                    tr("画质", "Quality"),
                    94.,
                ),
                (Panel::Keyboard, "keys", "keyboard", keys.0, keys.1, 90.),
                (
                    Panel::Mouse,
                    "mouse-mode",
                    "mouse",
                    mouse_title,
                    mouse_label,
                    92.,
                ),
                #[cfg(any(windows, target_os = "macos"))]
                (
                    Panel::Files,
                    "file-transfer",
                    "arrow-right-left",
                    tr("文件传输", "File transfer"),
                    tr("文件", "Files"),
                    80.,
                ),
                (
                    Panel::More,
                    "session-tools",
                    "wrench",
                    tr("更多工具", "More tools"),
                    tr("更多", "More"),
                    84.,
                ),
            ] {
                if self.panel_allowed(panel) {
                    bar.caption(
                        open(panel, id, glyph, title),
                        label,
                        if panel == Panel::Keyboard {
                            // Keep the island steady across Active / Waiting /
                            // Paused, including three full-width CJK glyphs.
                            102.
                        } else if airhand_host::i18n::is_zh() {
                            72.
                        } else {
                            en_width
                        },
                    );
                }
            }
            if !side && window.viewport_size().width >= px(860.) && self.mapping_allowed() {
                for (i, binding) in self
                    .bindings()
                    .iter()
                    .filter(|b| b.enabled && b.pinned)
                    .take(input::mapping::Binding::PINS)
                    .enumerate()
                {
                    let binding = binding.clone();
                    let keys = binding.target.label();
                    let name = if binding.name.is_empty() {
                        keys.clone()
                    } else {
                        binding.name.clone()
                    };
                    let label = if binding.name.is_empty() {
                        keys
                    } else {
                        format!("{name} · {keys}")
                    };
                    bar.fixed(
                        glass::style(Button::new(("favorite", i)).compact().size_full(), cx)
                            .disabled(self.key_editor.editing())
                            .accessibility_label(label)
                            .child(div().min_w_0().truncate().text_size(px(12.)).child(name))
                            .on_click(cx.listener(move |this, _, w, cx| {
                                this.send_binding(sid, &binding, w, cx)
                            })),
                        90.,
                    );
                }
            }
            #[cfg(target_os = "macos")]
            if let Some(receive) = self.files_button(cx) {
                bar.push(receive);
            }
        }
        if self.launch.mode == ConnectionMode::Application {
            self.application_buttons(&mut bar, cx);
        } else if self.panel_allowed(Panel::Screens) {
            bar.push(open(
                Panel::Screens,
                "display",
                "monitor",
                tr("显示器", "Displays"),
            ));
        }
        if self.launch.mode.has_audio() {
            let (icon, label) = if self.launch.audio_enabled() {
                ("volume-2", tr("静音本机", "Mute here"))
            } else {
                ("volume-x", tr("开启本机声音", "Unmute here"))
            };
            bar.push(action(cx, "sound", icon, label).on_click(cx.listener(
                move |this, _, w, cx| {
                    if this.sid() == Some(sid) {
                        this.sound(sid, !this.launch.audio_enabled());
                    }
                    w.focus(&this.focus, cx);
                    cx.notify();
                },
            )));
        }
        if let Some(mic) = self.mic_button(sid, cx) {
            bar.push(mic);
        }
        if self.in_control_mode()
            && let Some(state @ (PrivacyState::On | PrivacyState::Off | PrivacyState::ScreenOnly)) =
                self.privacy
        {
            let on = state == PrivacyState::Off;
            let title = if on {
                tr("开启防窥", "Enable privacy")
            } else {
                tr("关闭防窥", "Disable privacy")
            };
            bar.push(
                action(
                    cx,
                    "privacy",
                    if on { "shield" } else { "shield-check" },
                    title,
                )
                .when(!on, |b| selected(b, cx))
                .on_click(cx.listener(move |this, _, w, cx| {
                    if !this.view_only && this.sid() == Some(sid) && this.privacy == Some(state) {
                        this.stop_annotation();
                        this.launch.device.auto_privacy = on;
                        this.send(Command::Privacy { sid, on });
                    }
                    w.focus(&this.focus, cx);
                })),
            );
        }
        let pin = if pinned {
            tr("自动隐藏工具栏", "Auto-hide toolbar")
        } else {
            tr("固定工具栏", "Pin toolbar")
        };
        let disconnect = tr("断开", "Disconnect");
        bar.divider(side);
        bar.push(
            action(cx, "pin", "pin", pin)
                .toggled(pinned)
                .when(pinned, |b| selected(b, cx))
                .disabled(crate::preferences::resetting(cx))
                .on_click(cx.listener(|this, _, w, cx| {
                    this.dock.toolbar.pinned = !this.dock.toolbar.pinned;
                    this.save_toolbar(w, cx);
                    this.dock.revealed = !this.dock.toolbar.pinned;
                })),
        );
        let fullscreen = window.is_fullscreen();
        let (glyph, title, label) = if fullscreen {
            (
                "minimize-2",
                tr("退出全屏 (F11)", "Exit fullscreen (F11)"),
                tr("退出全屏", "Exit fullscreen"),
            )
        } else {
            (
                "maximize-2",
                tr("全屏 (F11)", "Fullscreen (F11)"),
                tr("全屏", "Full screen"),
            )
        };
        bar.caption(
            action(cx, "fullscreen", glyph, title).on_click(cx.listener(|this, _, w, cx| {
                this.launch.session.auto_fullscreen = false;
                w.toggle_fullscreen();
                w.focus(&this.focus, cx);
                cx.notify();
            })),
            label,
            if airhand_host::i18n::is_zh() {
                if fullscreen { 106. } else { 72. }
            } else if fullscreen {
                144.
            } else {
                120.
            },
        );
        bar.push(
            danger(action(cx, "disconnect", "x", disconnect), cx).on_click(cx.listener(
                |this, _, w, _| {
                    this.close_media(w);
                    w.remove_window();
                },
            )),
        );
        bar
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Bar, Dock, Drag, Edge, HANDLE_LENGTH, HANDLE_THICKNESS, MARGIN, MARK_LENGTH,
        MARK_THICKNESS, Toolbar, VideoRect,
    };
    use crate::ui::CAPTION;
    use gpui_kit::{div, point, px, size};

    #[test]
    fn toolbar_contains_only_layout_preferences() {
        let bar: Toolbar =
            serde_json::from_str(r#"{"pinned":false,"edge":"left","sync":true}"#).unwrap();
        assert_eq!(
            bar,
            Toolbar {
                edge: Edge::Left,
                pinned: false
            }
        );
        assert_eq!(
            serde_json::to_string(&bar).unwrap(),
            r#"{"edge":"left","pinned":false}"#
        );
        assert!(serde_json::from_str::<Toolbar>(r#"{"edge":"bad"}"#).is_err());
        assert!(Toolbar::default().pinned);
        assert_eq!(Toolbar::default().edge, Edge::Top);
    }

    #[test]
    fn floating_bar_preserves_the_video_and_drag_margins() {
        let area = VideoRect::below_header(size(px(1280.), px(720. + CAPTION)), CAPTION);
        assert_eq!(area.pixels(1.), [0, CAPTION as i32, 1280, 720]);
        for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
            let bar = edge.floating(area, 540., None);
            let moved = edge.floating(area, 540., Some([1., 0.]));
            assert_eq!(moved.left + moved.width, 1280. - MARGIN);
            assert_eq!(moved.top, CAPTION + MARGIN);
            let dock = Dock {
                hit: Some(bar),
                ..Default::default()
            };
            assert!(dock.blocks(point(px(bar.left + 10.), px(bar.top + 10.))));
            assert!(!dock.blocks(point(px(bar.left - 1.), px(bar.top + 10.))));
        }
    }

    #[test]
    fn only_the_handle_is_flush_and_pinning_never_moves_the_revealed_bar() {
        let actions = || {
            let mut bar = Bar::default();
            bar.fixed(div(), 300.);
            Some(bar)
        };
        for caption in [0., CAPTION] {
            let viewport = VideoRect::below_header(size(px(1120.), px(720.)), caption);
            for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
                let auto = Toolbar {
                    edge,
                    pinned: false,
                };
                let pinned = Toolbar { edge, pinned: true };
                let collapsed = auto.layout(viewport, None, None);
                let open = auto.layout(viewport, actions(), None);
                let fixed = pinned.layout(viewport, actions(), None);
                assert_eq!(open.paint, fixed.paint);
                assert_eq!(fixed.hit, fixed.paint);
                let hit = collapsed.hit;
                let mark = collapsed.paint;
                assert_eq!(hit.width * hit.height, HANDLE_THICKNESS * HANDLE_LENGTH);
                assert_eq!(mark.width * mark.height, MARK_THICKNESS * MARK_LENGTH);
                assert_eq!(hit.union(mark), hit);
                assert_eq!(open.hit, open.paint.union(hit));
                let inset = |r: VideoRect| match edge {
                    Edge::Top => r.top - caption,
                    Edge::Bottom => 720. - (r.top + r.height),
                    Edge::Left => r.left,
                    Edge::Right => 1120. - (r.left + r.width),
                };
                for r in [hit, mark, open.hit] {
                    assert_eq!(inset(r), 0.);
                }
                assert_eq!(inset(open.paint), MARGIN);
                for anchor in [[0., 0.], [0.5, 0.5], [1., 1.]] {
                    let moved = auto.layout(viewport, actions(), Some(anchor));
                    assert_eq!(
                        moved.paint,
                        pinned.layout(viewport, actions(), Some(anchor)).paint
                    );
                    assert_eq!(moved.hit, moved.paint);
                    assert!(inset(moved.paint) >= MARGIN);
                }
            }
        }
    }

    #[test]
    fn dragging_tracks_even_small_movements_inside_the_grip() {
        let area = VideoRect::below_header(size(px(1120.), px(720.)), CAPTION);
        let origin = Edge::Top.floating(area, 780., None);
        let start = point(px(origin.left + 18.), px(origin.top + 26.));
        let mut drag = Drag {
            start,
            origin,
            moved: false,
        };
        assert!(drag.anchor(start + point(px(0.), px(2.)), area).is_none());
        assert!(!drag.moved);
        for dy in [4., 5., 6., 120., 680., 3., 0.] {
            let position = start + point(px(0.), px(dy));
            let anchor = drag.anchor(position, area).unwrap();
            let bar = Edge::Top.floating(area, origin.width, Some(anchor));
            let bottom = area.top + area.height - MARGIN - bar.height;
            assert!((bar.top - (origin.top + dy).min(bottom)).abs() < 0.001);
            assert_eq!(bar.left, origin.left);
        }
        assert!(drag.moved);
    }

    #[test]
    fn only_the_bar_and_menu_block_input_not_the_gap_or_adjacent_picture() {
        let area = VideoRect::below_header(size(px(1120.), px(720.)), CAPTION);
        let bar = Edge::Top.floating(area, 780., None);
        let bottom = bar.top + bar.height;
        let popup = VideoRect {
            left: 510.,
            top: bottom + 12.,
            width: 344.,
            height: 232.,
        };
        let mut dock = Dock {
            hit: Some(bar),
            popup: Some(popup),
            ..Dock::default()
        };
        let at = |x, y| point(px(x), px(y));
        assert!(dock.blocks(at(600., bottom - 1.)));
        assert!(dock.blocks(at(600., popup.top)));
        assert!(!dock.blocks(at(600., bottom + 6.)));
        assert!(!dock.blocks(at(490., popup.top)));
        assert!(!dock.blocks(at(600., popup.top + popup.height)));
        dock.popup = None;
        assert!(!dock.blocks(at(600., popup.top)));
    }
}
