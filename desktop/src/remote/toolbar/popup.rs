//! Menus are painted above the picture, not laid out alongside it. Measure
//! once, then use the exact same rectangle for painting, native video and input.
use super::*;
use gpui_kit::component::scroll::{ScrollableElement, Scrollbar};

const GAP: f32 = 8.;
const HEADER: f32 = 40.;
const PAD: f32 = 12.;

#[derive(Clone, Copy)]
struct Placement {
    area: VideoRect,
    bar: VideoRect,
    edge: Edge,
    pivot: f32,
    width: f32,
    max_height: f32,
}

impl Placement {
    fn new(
        area: VideoRect,
        bar: VideoRect,
        edge: Edge,
        pivot: Option<f32>,
        preferred: f32,
        height_limit: f32,
    ) -> Self {
        // Re-evaluate the free space after dragging, zooming or toggling F11.
        // Use the opposite side rather than covering the invoking button.
        let above = bar.top - area.top;
        let below = area.top + area.height - bar.top - bar.height;
        let left = bar.left - area.left;
        let right = area.left + area.width - bar.left - bar.width;
        let (edge, width, height) = if edge.side() {
            (
                if right >= left {
                    Edge::Left
                } else {
                    Edge::Right
                },
                left.max(right),
                area.height,
            )
        } else {
            (
                if below >= above {
                    Edge::Top
                } else {
                    Edge::Bottom
                },
                area.width,
                above.max(below),
            )
        };
        Self {
            area,
            bar,
            edge,
            pivot: pivot.unwrap_or(0.5).clamp(0., 1.),
            width: preferred.min((width - GAP * 2.).max(1.)),
            max_height: (height - GAP * 2.)
                .min(area.height * 0.62)
                .clamp(1., height_limit),
        }
    }

    fn bounds(self, height: f32) -> VideoRect {
        let Self {
            area,
            bar,
            edge,
            width,
            max_height,
            pivot,
        } = self;
        let height = height.min(max_height);
        let align = |pos: f32, len: f32, start: f32, span: f32| {
            (pos - len * 0.5).clamp(start + GAP, (start + span - GAP - len).max(start + GAP))
        };
        let left = match edge {
            Edge::Left => bar.left + bar.width + GAP,
            Edge::Right => bar.left - GAP - width,
            _ => align(bar.left + bar.width * pivot, width, area.left, area.width),
        };
        let top = match edge {
            Edge::Top => bar.top + bar.height + GAP,
            Edge::Bottom => bar.top - GAP - height,
            _ => align(bar.top + bar.height * pivot, height, area.top, area.height),
        };
        VideoRect {
            left,
            top,
            width,
            height,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Panel(Panel),
    Control,
    Annotation,
    Virtual,
    Notice,
}

impl Page {
    // A persistent stop control only occludes its own rectangle. A menu
    // opened above it still owns the click that dismisses that menu.
    fn blocks_picture(self, forwarding: bool) -> bool {
        match self {
            Self::Notice | Self::Annotation => false,
            Self::Panel(Panel::More) => !forwarding,
            _ => true,
        }
    }

    fn title(self, keys: &keymap::Editor) -> (&'static str, f32) {
        let width = |zh, en| if airhand_host::i18n::is_zh() { zh } else { en };
        match self {
            Self::Panel(Panel::Position) => (tr("工具栏位置", "Toolbar position"), 284.),
            Self::Panel(Panel::Safety) => (tr("核对安全码", "Verify safety code"), 332.),
            Self::Control => (tr("切换控制", "Take control"), 338.),
            Self::Panel(Panel::More) => (tr("更多工具", "More tools"), width(320., 380.)),
            Self::Annotation => (tr("屏幕标注", "Annotate screen"), 320.),
            Self::Virtual => (tr("虚拟屏", "Virtual display"), 408.),
            Self::Panel(Panel::Quality) => {
                (tr("画质与显示", "Quality & display"), width(400., 466.))
            }
            Self::Panel(Panel::Keyboard) => (keys.title(), width(404., 440.)),
            Self::Panel(Panel::Mouse) => (tr("鼠标模式", "Mouse mode"), width(256., 308.)),
            #[cfg(any(windows, target_os = "macos"))]
            Self::Panel(Panel::Files) => (tr("文件传输", "File transfer"), width(350., 398.)),
            Self::Panel(Panel::Performance) => {
                (tr("网络与性能", "Network & performance"), width(384., 440.))
            }
            Self::Panel(Panel::FrameDetails) => (
                tr("帧统计与对时", "Frame details & clock sync"),
                width(384., 440.),
            ),
            Self::Panel(Panel::Screens) => (tr("显示器", "Displays"), width(284., 318.)),
            Self::Notice => (tr("提示", "Notice"), 348.),
        }
    }

    fn nested(self) -> bool {
        matches!(self, Self::Virtual | Self::Annotation)
            || matches!(self,Self::Panel(p) if p.root()!=p)
    }
}

impl Remote {
    pub(super) fn panel_allowed(&self, panel: Panel) -> bool {
        let desktop = matches!(
            self.launch.mode,
            ConnectionMode::Control | ConnectionMode::Watch
        );
        let video = self.terminal.is_none() && self.apps.choices.is_none();
        match panel {
            Panel::Position | Panel::Safety => true,
            Panel::Quality | Panel::Performance | Panel::FrameDetails => video,
            Panel::Screens => desktop && self.screens.available.len() > 1,
            Panel::Keyboard => self.launch.mode == ConnectionMode::Control && self.keyboard_ready(),
            Panel::Mouse => {
                self.access.desktop_control(self.launch.mode, self.platform) && self.interactive()
            }
            #[cfg(any(windows, target_os = "macos"))]
            Panel::Files => self.files_available(),
            Panel::More => {
                video
                    && (self.in_control_mode()
                        || self.keyboard_ready()
                        || self.can_output_screen()
                        || self.sid().is_some_and(|sid| self.display_available(sid)))
            }
        }
    }

    pub(super) fn toggle_panel(&mut self, panel: Panel, w: &Window) {
        let closing = matches!(self.panel_page(),Some(Page::Panel(p)) if p.root()==panel);
        self.switch_panel(w);
        self.access.cancel_confirmation();
        if closing && panel == Panel::More {
            self.release();
            self.stop_capture();
        } else if !closing {
            self.dock.panel = Some(panel);
        }
    }

    // Only one menu is visible. Don't resurrect an old submenu after choosing
    // a different toolbar action. Keep deliberate captures and their stop UI.
    pub(in crate::remote) fn switch_panel(&mut self, w: &Window) {
        self.dock.aim(w);
        self.dock.panel = None;
        self.display.close();
        self.key_editor = Default::default();
        self.stop_annotation();
    }

    pub(in crate::remote) fn panel_help(
        &mut self,
        hint: &'static str,
        hover: bool,
        cx: &mut Context<Self>,
    ) {
        if hover {
            self.dock.help = Some(hint);
        } else if self.dock.help == Some(hint) {
            self.dock.help = None;
        } else {
            return;
        }
        cx.notify();
    }

    fn panel_page(&self) -> Option<Page> {
        if self.access.confirming() {
            return Some(Page::Control);
        }
        if let Some(panel) = self.dock.panel {
            return Some(if self.annotation.active() {
                Page::Annotation
            } else if self.display.editing() {
                Page::Virtual
            } else {
                Page::Panel(panel)
            });
        }
        if self.tools.capture_active() {
            return Some(Page::Panel(Panel::More));
        }
        self.has_notice().then_some(Page::Notice)
    }

    fn panel_back(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.dock.help = None;
        if self.key_editor.editing() {
            self.key_editor.back();
        } else {
            self.stop_annotation();
            self.display.close();
            self.dock.panel = self.dock.panel.map(Panel::root);
        }
        w.focus(&self.focus, cx);
        cx.notify();
    }

    pub(in crate::remote) fn dismiss_panel(
        &mut self,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.dock.help = None;
        match self.panel_page() {
            Some(Page::Control) => self.access.cancel_confirmation(),
            Some(Page::Panel(Panel::More) | Page::Annotation) => {
                self.switch_panel(w);
                self.release();
                self.stop_capture();
            }
            Some(Page::Panel(_) | Page::Virtual) => self.switch_panel(w),
            Some(Page::Notice) | None => return false,
        }
        w.focus(&self.focus, cx);
        cx.notify();
        true
    }

    pub(in crate::remote) fn blocking_panel(&self) -> bool {
        self.panel_page()
            .is_some_and(|page| page.blocks_picture(self.tools.capture_active()))
    }

    pub(in crate::remote) fn click_away(&mut self, w: &mut Window, cx: &mut Context<Self>) -> bool {
        self.blocking_panel()
            && !self.locked()
            && self.mouse.buttons.is_empty()
            && self.dismiss_panel(w, cx)
    }

    pub(super) fn floating_panel(
        &mut self,
        sid: u32,
        bar: VideoRect,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        self.dock.popup = None;
        let page = self.panel_page();
        self.prepare_quality(page == Some(Page::Panel(Panel::Quality)), sid, w, cx);
        let page = page?;
        let (title, width) = page.title(&self.key_editor);
        let nested = page.nested() || self.key_editor.editing();
        // Leave the full header and space for notices and capture stop
        // controls when the dock selector is sharing the panel with them.
        let compact = page == Page::Panel(Panel::Position)
            && !self.has_notice()
            && !self.tools.capture_active();
        let pad = if compact {
            6.
        } else if page == Page::Panel(Panel::More) {
            8.
        } else {
            PAD
        };
        // The scrollbar shares the right inset, not the last column of tools.
        let gutter = Scrollbar::width();
        let preferred = if compact { 196. } else { width };
        let placement = Placement::new(
            self.viewport(w),
            bar,
            self.dock.toolbar.edge,
            self.dock.pivot,
            preferred + gutter.as_f32() - pad,
            // The capture hint can wrap, and macOS can add a permission
            // button. Keep the mapping entry visible on a normal desktop.
            if page == Page::Panel(Panel::Keyboard) && !nested {
                460.
            } else {
                360.
            },
        );
        let close = |cx: &Context<Self>| {
            tools::button("close-panel", false, cx)
                .size(px(26.))
                .rounded(px(13.))
                .cursor_pointer()
                .text_color(shade(MUTED))
                .icon(icon("x", 14.))
                .accessibility_label(tr("关闭面板", "Close panel"))
                .on_click(cx.listener(move |this, _, w, cx| {
                    if this.sid() == Some(sid) && this.panel_page() == Some(page) {
                        this.dismiss_panel(w, cx);
                    }
                }))
        };
        let mut body = column().w_full().flex_none().gap_3();
        if self.has_notice() {
            body = body.child(self.notice_row(cx));
        }
        body = match page {
            Page::Notice => body,
            Page::Control => body.child(self.confirm_control(sid, cx)),
            Page::Panel(Panel::Safety) => body.child(self.identity_row()),
            Page::Panel(Panel::Position) if compact => body.child(
                row()
                    .id("dock-positions")
                    .role(Role::Group)
                    .aria_label(title)
                    .w_full()
                    .gap(px(5.))
                    .child(self.position_picker(cx).flex_1())
                    .child(div().w(px(1.)).h(px(16.)).bg(shade(LINE)))
                    .child(close(cx).size(px(28.))),
            ),
            Page::Panel(Panel::Position) => body.child(self.position_picker(cx)),
            Page::Panel(Panel::Quality) => body.child(self.quality_panel(sid, cx)),
            Page::Panel(Panel::Keyboard) => body.child(self.keyboard_panel(sid, w, cx)),
            Page::Panel(Panel::Mouse) => body.child(self.mouse_panel(sid, cx)),
            #[cfg(any(windows, target_os = "macos"))]
            Page::Panel(Panel::Files) => body.child(self.files_panel(sid, cx)),
            Page::Panel(Panel::Performance) => body.child(self.performance.panel(cx)),
            Page::Panel(Panel::FrameDetails) => {
                body.child(self.performance.details(self.encoder.as_deref()))
            }
            Page::Panel(Panel::Screens) => body.child(self.screens_panel(sid, cx)),
            Page::Panel(Panel::More) => self.input_actions(sid, body.gap_1(), false, cx),
            Page::Virtual => body.child(self.display_panel(sid, cx)),
            Page::Annotation => body.child(self.annotation_panel(sid, cx)),
        };
        if page != Page::Panel(Panel::More) && self.tools.capture_active() {
            body = self.input_actions(sid, body, true, cx);
        }
        let has_header = page != Page::Notice && !compact;
        // The mouse selector uses its fixed description area for hover help.
        let help = self.dock.help.filter(|_| page != Page::Panel(Panel::Mouse));
        let header = has_header.then(|| {
            row()
                .w_full()
                .flex_none()
                .h(px(HEADER))
                .gap(px(7.))
                .pr(gutter)
                .when(!nested, |h| h.pl(px(7.)))
                .when(nested, |h| {
                    h.child(
                        tools::button("tool-back", false, cx)
                            .size(px(26.))
                            .rounded(px(13.))
                            .cursor_pointer()
                            .text_color(shade(MUTED))
                            .icon(icon("chevron-left", 17.))
                            .accessibility_label(tr("返回", "Back"))
                            .on_click(cx.listener(move |this, _, w, cx| {
                                if this.sid() == Some(sid) && this.panel_page() == Some(page) {
                                    this.panel_back(w, cx);
                                }
                            })),
                    )
                })
                .child(
                    div()
                        .flex_none()
                        .text_size(px(13.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(title),
                )
                // Keep the page name and controls still when help changes.
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .when(help.is_some(), |hint| {
                            hint.border_l_1().border_color(shade(LINE)).pl(px(7.))
                        })
                        .max_h(px(34.))
                        .overflow_hidden()
                        .text_size(px(11.5))
                        .line_height(px(16.))
                        .text_color(shade(MUTED))
                        .children(help),
                )
                .child(close(cx))
        });
        let padding = pad + 2. + if has_header { HEADER } else { pad };
        let scroll = column()
            .w_full()
            .min_h_0()
            .pr(gutter)
            .max_h(px((placement.max_height - padding).max(1.)))
            .child(appear(body, format!("panel-content-{title}")))
            .overflow_y_scrollbar()
            .id(format!("tool-scroll-{title}"));
        let mut panel = column()
            .w(px(placement.width))
            // The material and its 1px rim are painted behind this measured
            // content, after the video sampling rectangles are known.
            .pl(px(pad + 1.))
            .pr(px(1.))
            .pb(px(pad + 1.))
            .pt(px(if has_header { 1. } else { pad + 1. }))
            .text_size(px(14.))
            .text_color(shade(TEXT))
            .capture_any_mouse_down(cx.listener(|this, _, _, cx| {
                if this.dock.help.take().is_some() {
                    cx.notify();
                }
            }))
            .occlude()
            .children(header)
            .child(scroll)
            .into_any_element();
        // The natural height varies by language, host capabilities and pane.
        // Lay out the very element we will paint; no speculative first frame
        // with a too-large cutout, and no second copy of live input controls.
        let size = panel.layout_as_root(
            size(
                AvailableSpace::Definite(px(placement.width)),
                AvailableSpace::MaxContent,
            ),
            w,
            cx,
        );
        let rect = placement.bounds(size.height.as_f32());
        self.dock.popup = Some(rect);
        Some(
            canvas(
                move |_, w, cx| {
                    panel.prepaint_at(point(px(rect.left), px(rect.top)), w, cx);
                    panel
                },
                |_, mut panel, w, cx| panel.paint(w, cx),
            )
            .absolute()
            .inset_0()
            .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{Edge, GAP, Page, Panel, Placement, VideoRect};
    use crate::ui::CAPTION;

    #[test]
    fn forwarding_does_not_swallow_pan_or_let_menu_dismissal_clicks_through() {
        assert!(!Page::Panel(Panel::More).blocks_picture(true));
        assert!(Page::Panel(Panel::More).blocks_picture(false));
        for forwarding in [false, true] {
            assert!(Page::Panel(Panel::Quality).blocks_picture(forwarding));
            assert!(Page::Control.blocks_picture(forwarding));
            assert!(!Page::Annotation.blocks_picture(forwarding));
            assert!(!Page::Notice.blocks_picture(forwarding));
        }
    }

    #[test]
    fn panel_flips_and_clamps_without_obscuring_bar_or_changing_video() {
        for (width, height, caption) in [
            (850., 540., CAPTION),
            (1120., 720., CAPTION),
            (1920., 1080., 0.),
        ] {
            let area = VideoRect {
                left: 0.,
                top: caption,
                width,
                height: height - caption,
            };
            let video = area.fit(1280., 720.).unwrap();
            for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
                for anchor in [[0., 0.], [0.5, 0.5], [1., 1.]] {
                    let bar =
                        edge.floating(area, if edge.side() { 420. } else { 780. }, Some(anchor));
                    for pivot in [0., 0.5, 1.] {
                        let placement = Placement::new(area, bar, edge, Some(pivot), 408., 460.);
                        for natural in [90., 240., 810.] {
                            let r = placement.bounds(natural);
                            assert!(r.left >= 0. && r.top >= caption);
                            assert!(r.left + r.width <= width && r.top + r.height <= height);
                            assert!(
                                r.left + r.width + GAP <= bar.left
                                    || bar.left + bar.width + GAP <= r.left
                                    || r.top + r.height + GAP <= bar.top
                                    || bar.top + bar.height + GAP <= r.top
                            );
                            assert_eq!(area.fit(1280., 720.), Some(video));
                        }
                    }
                }
            }
        }
    }
}
