//! Window capture keeps delivering pointer motion and button-up to the
//! source. Use the same native, mixed-DPI hit testing as display pop-outs.
use super::*;
use gpui_kit::base::motion::{Transition, transition};
use gpui_kit::component::menu::{ContextMenu, ContextMenuExt, PopupMenuItem};
use std::time::Instant;

mod preview;
pub(super) use preview::{Arrival, Transfer};

const MIN_PITCH: f32 = 121.;
const MAX_PITCH: f32 = 177.;
const TAB_HEIGHT: f32 = 27.;
const TAB_RADIUS: f32 = 7.;
const TAB_TEXT: f32 = 12.;
const GAP: f32 = 3.;
const SLIDE: Duration = Duration::from_millis(160);

fn fitted_pitch(width: Pixels, count: usize) -> Pixels {
    (width / count.max(1) as f32).clamp(px(MIN_PITCH), px(MAX_PITCH))
}

#[derive(PartialEq)]
pub(super) struct DropTarget {
    pub(super) source: WindowId,
    pub(super) window: WindowId,
    pub(super) index: usize,
    title: SharedString,
}

struct Drag {
    id: EntityId,
    title: SharedString,
    start: Point<Pixels>,
    initial_scroll: Pixels,
    at: Option<Point<Pixels>>,
    last_scroll: Instant,
    preview: Option<Task<()>>,
    image: Option<Arc<RenderImage>>,
}

pub(super) struct Strip {
    pub(super) scroll: ScrollHandle,
    pub(super) departing: Option<EntityId>,
    client: Option<drag::Client>,
    drag: Option<Drag>,
    middle_click: Option<(EntityId, Point<Pixels>)>,
}

impl Strip {
    pub(super) fn new(w: &mut Window, cx: &mut Context<Tabs>) -> Self {
        cx.observe_window_bounds(w, |tabs, w, _| tabs.strip.client = drag::Client::new(w))
            .detach();
        cx.observe_window_visibility(w, |tabs, _, w, _| tabs.strip.client = drag::Client::new(w))
            .detach();
        let window = w.window_handle().window_id();
        cx.observe_global::<Groups>(move |tabs, cx| {
            if let Some(target) = &cx.global::<Groups>().drop_target
                && target.window == window
            {
                tabs.strip.scroll.scroll_to_item(target.index);
            }
            cx.notify();
        })
        .detach();
        Self {
            scroll: ScrollHandle::new(),
            departing: None,
            client: drag::Client::new(w),
            drag: None,
            middle_click: None,
        }
    }

    fn pitch(&self) -> Pixels {
        self.scroll
            .bounds_for_item(0)
            .map_or(px(MAX_PITCH), |b| b.size.width.max(px(1.)))
    }

    pub(super) fn dragging(&self) -> bool {
        self.drag.is_some()
    }

    // The slot bounds don't animate. Hit-testing a moving tab instead would
    // keep changing the insertion index under a stationary pointer.
    fn drag_slot(&self, from: usize, at: Pixels, count: usize) -> f32 {
        let Some(drag) = &self.drag else {
            return from as f32;
        };
        let delta = at - drag.start.x + drag.initial_scroll - self.scroll.offset().x;
        (from as f32 + delta / self.pitch()).clamp(0., count.saturating_sub(1) as f32)
    }

    fn insertion(&self, x: Pixels, count: usize) -> usize {
        let bounds = self.scroll.bounds();
        // Use the original pitch even while the incoming placeholder is
        // consuming space, so showing the gap doesn't move the drop point.
        let pitch = fitted_pitch(bounds.size.width, count);
        let slot = (x - bounds.left() - self.scroll.offset().x) / pitch;
        (slot.round() as usize).min(count)
    }

    fn scroll_drag(&mut self, w: &mut Window) {
        let Some(drag) = self.drag.as_mut() else {
            return;
        };
        let Some(at) = drag.at else { return };
        let now = Instant::now();
        let dt = now.duration_since(drag.last_scroll).as_secs_f32().min(0.04);
        drag.last_scroll = now;
        if tear_off(at, w.viewport_size().width) {
            return;
        }
        let bounds = self.scroll.bounds();
        let edge = |distance: Pixels| (1. - distance / px(42.)).clamp(0., 1.);
        let speed = edge(at.x - bounds.left()) - edge(bounds.right() - at.x);
        if self.scroll_by(px(700. * dt * speed)) {
            w.request_animation_frame();
        }
    }

    fn scroll_by(&self, distance: Pixels) -> bool {
        let old = self.scroll.offset().x;
        let next = (old + distance).clamp(-self.scroll.max_offset().x, px(0.));
        if next != old {
            self.scroll.set_offset(point(next, px(0.)));
        }
        next != old
    }
}

// Remove the lifted item, then make room for one slot at `gap`. This covers
// local reordering, leaving the window and arriving from a different window.
#[derive(Default, Clone, Copy)]
struct Slots {
    lifted: Option<usize>,
    gap: Option<usize>,
}

impl Slots {
    fn position(self, i: usize) -> usize {
        let compact = i - usize::from(self.lifted.is_some_and(|from| from < i));
        compact + usize::from(self.gap.is_some_and(|to| to <= compact))
    }
}

fn moved(start: Point<Pixels>, end: Point<Pixels>) -> bool {
    let delta = end - start;
    delta.x.abs() + delta.y.abs() >= px(6.)
}

fn tear_off(at: Point<Pixels>, width: Pixels) -> bool {
    at.x < px(-8.) || at.x > width + px(8.) || at.y < px(-8.) || at.y > px(CAPTION + 22.)
}

impl Tabs {
    fn destination(&self, at: Point<Pixels>, w: &Window, cx: &App) -> Option<(Group, usize)> {
        if !drag::outside(at, w) {
            return None;
        }
        let screen = self.strip.client?.screen(at);
        cx.global::<Groups>().windows.iter().find_map(|g| {
            if g.window == w.window_handle() {
                return None;
            }
            let tabs = g.tabs.upgrade()?;
            let target = tabs.read(cx);
            let local = target.strip.client?.tab_target(screen)?;
            Some((
                g.clone(),
                target.strip.insertion(local.x, target.views.len()),
            ))
        })
    }

    pub(super) fn cancel_drag(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.strip.middle_click = None;
        if let Some(drag) = self.strip.drag.take() {
            if let Some(image) = drag.image {
                let _ = w.drop_image(image);
            }
            if cx.global::<Groups>().drop_target.is_some() {
                cx.global_mut::<Groups>().drop_target = None;
            }
            cx.notify();
        }
    }

    fn finish_drag(&mut self, at: Point<Pixels>, w: &mut Window, cx: &mut Context<Self>) {
        let Some(drag) = &self.strip.drag else { return };
        let id = drag.id;
        let moving = drag.at.is_some() || moved(drag.start, at);
        let Some(from) = self.views.iter().position(|v| v.entity_id() == id) else {
            return self.cancel_drag(w, cx);
        };
        let to = self.strip.drag_slot(from, at.x, self.views.len()).round() as usize;
        if moving {
            let mut target = self.destination(at, w, cx);
            // A newly revealed gap may have scrolled the receiving strip.
            // Commit the displayed insertion point, not its new neighbour.
            if let Some((group, index)) = &mut target
                && let Some(shown) = &cx.global::<Groups>().drop_target
                && shown.window == group.window.window_id()
                && drag.at == Some(at)
            {
                *index = shown.index;
            }
            if target.is_some() || tear_off(at, w.viewport_size().width) {
                self.move_tab(id, target, at, w, cx);
                self.cancel_drag(w, cx);
                return;
            }
            if from != to {
                let view = self.views.remove(from);
                self.views.insert(to, view);
            }
        }
        self.cancel_drag(w, cx);
        self.select(id, w, cx);
    }

    fn tab_events(cx: &Context<Self>) -> impl IntoElement + use<> {
        // Tabs occlude the native caption's drag region, including the close
        // buttons. Catch the wheel before those hitboxes swallow it.
        let wheel = cx.listener(|tabs, event: &ScrollEvent, _, cx| {
            let strip = &mut tabs.strip;
            if !strip.scroll.bounds().contains(&event.position) {
                return;
            }
            strip.middle_click = None;
            cx.stop_propagation();
            // Three lines per notch by default on Windows. Touchpads already
            // supply pixels, including native horizontal scrolling.
            let delta = event.delta.pixel_delta(strip.pitch() / 3.);
            let step = if delta.y.abs() > delta.x.abs() {
                delta.y
            } else {
                delta.x
            };
            if strip.scroll_by(step) {
                cx.notify();
            }
        });
        let motion = cx.listener(|tabs, event: &MouseMoveEvent, w, cx| {
            let Some(drag) = &mut tabs.strip.drag else {
                return;
            };
            if event.pressed_button != Some(MouseButton::Left) {
                tabs.cancel_drag(w, cx);
                return;
            }
            cx.stop_propagation();
            if drag.at.is_none() && !moved(drag.start, event.position) {
                return;
            }
            drag.at = Some(event.position);
            let title = drag.title.clone();
            if tear_off(event.position, w.viewport_size().width) && drag.preview.is_none() {
                tabs.start_preview(w, cx);
            }
            cx.notify();
            let target = tabs
                .destination(event.position, w, cx)
                .map(|(g, index)| DropTarget {
                    source: w.window_handle().window_id(),
                    window: g.window.window_id(),
                    index,
                    title,
                });
            if cx.global::<Groups>().drop_target != target {
                cx.global_mut::<Groups>().drop_target = target;
            }
        });
        let release = cx.listener(|tabs, e: &MouseUpEvent, w, cx| {
            if e.button == MouseButton::Middle {
                if let Some((id, start)) = tabs.strip.middle_click.take()
                    && !moved(start, e.position)
                {
                    cx.stop_propagation();
                    tabs.close(id, w, cx);
                }
            } else if e.button == MouseButton::Left && tabs.strip.drag.is_some() {
                cx.stop_propagation();
                tabs.finish_drag(e.position, w, cx);
            }
        });
        canvas(
            |_, _, _| (),
            move |_, _, w, _| {
                w.on_mouse_event(move |e: &ScrollEvent, phase, w, cx| {
                    if phase == DispatchPhase::Capture {
                        wheel(e, w, cx);
                    }
                });
                w.on_mouse_event(move |e: &MouseMoveEvent, phase, w, cx| {
                    if phase == DispatchPhase::Capture {
                        motion(e, w, cx);
                    }
                });
                w.on_mouse_event(move |e: &MouseUpEvent, phase, w, cx| {
                    if phase == DispatchPhase::Capture {
                        release(e, w, cx);
                    }
                });
            },
        )
        .absolute()
        .size_0()
    }

    fn tab(
        &self,
        view: &Entity<Remote>,
        selected: f32,
        cx: &Context<Self>,
    ) -> ContextMenu<Stateful<Div>> {
        let id = view.entity_id();
        let owner = cx.weak_entity();
        let detachable = self.views.len() > 1;
        let active = self.active == Some(id) && self.overview.is_none();
        let remote = view.read(cx);
        let title = SharedString::from(remote.launch.title());
        // The tab remains visible when its toolbar is not. Include armed
        // cameras too: a remote reader can start using one at any time.
        let mic = remote.tools.mic_enabled();
        let camera = remote.tools.camera_enabled();
        let mut label = title.clone();
        if mic {
            label = format!("{label} · {}", tr("麦克风转发已开启", "Mic forwarding on")).into();
        }
        if camera {
            label = format!(
                "{label} · {}",
                tr("摄像头转发已开启", "Camera forwarding on")
            )
            .into();
        }
        let tint = match remote.phase {
            Phase::Live => rgb(GREEN),
            Phase::Failed(_) => rgb(ORANGE),
            Phase::Pairing(_) => shade(BLUE),
            Phase::Connecting => shade(MUTED),
        };
        let close = format!("{} · {title}", tr("关闭标签", "Close tab"));
        row()
            .id(("session-tab", id))
            .occlude()
            .size_full()
            .gap(px(4.))
            .pl(px(10.))
            .pr(px(3.))
            .rounded(px(TAB_RADIUS))
            .text_size(px(TAB_TEXT))
            .text_color(shade(MUTED))
            .bg(elevated().opacity(selected))
            .hover(|s| s.bg(wash()))
            .when(active, |s| s.shadow_xs().text_color(shade(BLUE)))
            .child(
                row()
                    .id(("select-tab", id.as_u64()))
                    .role(Role::Tab)
                    .aria_label(label)
                    .aria_selected(active)
                    .focusable()
                    .tab_stop(true)
                    .focus_visible(|s| s.bg(shade(BLUE).opacity(0.14)))
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .gap(px(7.))
                    .cursor_pointer()
                    .child(div().size(px(6.)).rounded_full().flex_none().bg(tint))
                    .child(div().truncate().min_w_0().child(title.clone()))
                    .when(mic, |tab| {
                        tab.child(icon("mic", 13.).text_color(shade(BLUE)))
                    })
                    .when(camera, |tab| {
                        tab.child(icon("video", 13.).text_color(shade(BLUE)))
                    })
                    .on_click(cx.listener(move |tabs, e: &ClickEvent, w, cx| {
                        if !matches!(e, ClickEvent::Mouse(_)) {
                            tabs.select(id, w, cx);
                        }
                    }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |tabs, e: &MouseDownEvent, w, cx| {
                            // The enclosing title bar must not start an OS move.
                            w.prevent_default();
                            cx.stop_propagation();
                            if tabs.strip.departing.is_some() {
                                return;
                            }
                            tabs.strip.drag = Some(Drag {
                                id,
                                title: title.clone(),
                                start: e.position,
                                initial_scroll: tabs.strip.scroll.offset().x,
                                last_scroll: Instant::now(),
                                at: None,
                                preview: None,
                                image: None,
                            });
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Middle,
                        cx.listener(move |tabs, e: &MouseDownEvent, w, cx| {
                            w.prevent_default();
                            cx.stop_propagation();
                            tabs.strip.middle_click = Some((id, e.position));
                        }),
                    ),
            )
            .child(
                Button::new(("close-tab", id.as_u64()))
                    .ghost()
                    .compact()
                    .size(px(20.))
                    .icon(icon("x", 13.))
                    .accessibility_label(close)
                    .on_click(cx.listener(move |tabs, _, w, cx| tabs.close(id, w, cx))),
            )
            // Keep a non-drag alternative (Wayland has no shared desktop
            // coordinates) without reserving permanent space on the strip.
            .context_menu(move |mut menu, w, cx| {
                if detachable {
                    let owner = owner.clone();
                    menu = menu.item(
                        PopupMenuItem::new(tr("移到独立窗口", "Move to new window"))
                            .icon(icon("external-link", 14.))
                            .on_click(move |_, w, cx| {
                                let _ = owner.update(cx, |tabs, cx| {
                                    tabs.move_tab(id, None, point(px(220.), px(72.)), w, cx);
                                });
                            }),
                    );
                }
                if let Some(primary) = cx
                    .global::<Groups>()
                    .windows
                    .first()
                    .filter(|g| g.window != w.window_handle())
                    .cloned()
                {
                    let owner = owner.clone();
                    menu = menu.item(
                        PopupMenuItem::new(tr("移回主会话窗口", "Move to main session window"))
                            .icon(icon("panel-left-open", 14.))
                            .on_click(move |_, w, cx| {
                                if let Some(group) = primary.tabs.upgrade() {
                                    let last = group.read(cx).views.len();
                                    let _ = owner.update(cx, |tabs, cx| {
                                        tabs.move_tab(
                                            id,
                                            Some((primary.clone(), last)),
                                            w.mouse_position(),
                                            w,
                                            cx,
                                        );
                                    });
                                }
                            }),
                    );
                }
                menu
            })
            .occlude(true)
    }

    fn slots(&self, incoming: Option<usize>, w: &Window) -> Slots {
        let drag = self.strip.drag.as_ref().filter(|d| d.at.is_some());
        let lifted = drag
            .map(|d| d.id)
            .or(self.strip.departing)
            .and_then(|id| self.views.iter().position(|v| v.entity_id() == id));
        let gap = incoming.or_else(|| {
            let at = drag?.at?;
            if tear_off(at, w.viewport_size().width) {
                return None;
            }
            Some(
                self.strip
                    .drag_slot(lifted?, at.x, self.views.len())
                    .round() as usize,
            )
        });
        Slots { lifted, gap }
    }

    fn tab_items(
        &mut self,
        incoming: Option<(usize, SharedString)>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Div> {
        self.strip.scroll_drag(w);
        let slots = self.slots(incoming.as_ref().map(|(i, _)| *i), w);
        let active = self
            .views
            .iter()
            .position(|v| Some(v.entity_id()) == self.active);
        let indicator = active.map(|i| {
            let target = if slots.lifted == Some(i) {
                slots.gap.unwrap_or(i)
            } else {
                slots.position(i)
            };
            transition(
                "tab-indicator",
                target as f32,
                Transition::new(SLIDE),
                w,
                cx,
            )
        });
        // ScrollHandle sees fixed-pitch, untransformed slots. Only the inner
        // visual moves. Keying by session preserves its position on commit
        // and lets an interrupted slide retarget from the current frame.
        let count = self.views.len() + usize::from(incoming.is_some());
        // Flex immediately redistributes space when a tab enters or leaves.
        // Ease the painted widths too, or the far end of a packed strip
        // jumps backwards before it starts sliding towards its new slots.
        let width = self.strip.scroll.bounds().size.width;
        let pitch = fitted_pitch(width, count);
        let scale = if width > px(0.) {
            transition("tab-pitch", pitch, Transition::new(SLIDE), w, cx) / pitch
        } else {
            1.
        };
        let mut items = Vec::with_capacity(count);
        for i in 0..count {
            let mut shell = div()
                .relative()
                .w(px(MAX_PITCH))
                .min_w(px(MIN_PITCH))
                .h(px(TAB_HEIGHT));
            if slots.gap == Some(i) {
                let label = incoming.as_ref().map(|(_, title)| title.clone());
                shell = shell.child(Self::placeholder(i, label));
            }
            if let Some(view) = self.views.get(i) {
                let id = view.entity_id();
                let lifted = slots.lifted == Some(i);
                let selected = Some(i) == active && self.overview.is_none();
                let fill = transition(
                    ElementId::from(("tab-fill", id)),
                    if selected { 1. } else { 0. },
                    Transition::new(Duration::from_millis(125)),
                    w,
                    cx,
                );
                let (target, timing) = if lifted {
                    let pos = self
                        .strip
                        .drag
                        .as_ref()
                        .and_then(|d| d.at)
                        .map_or(i as f32, |p| self.strip.drag_slot(i, p.x, self.views.len()));
                    (pos, Duration::ZERO)
                } else {
                    (slots.position(i) as f32, SLIDE)
                };
                let x = transition(
                    ElementId::from(("tab-position", id)),
                    target,
                    Transition::new(timing),
                    w,
                    cx,
                );
                let tab = self.tab(view, fill, cx).with_animation(
                    ("tab-arrival", id),
                    Animation::new(Duration::from_millis(190))
                        .with_easing(|t| 1. - (1. - t).powi(3)),
                    |tab, t| tab.relative().top(px(-10. * (1. - t))).opacity(t),
                );
                shell = shell.child(
                    div()
                        .absolute()
                        .left(relative(x * scale - i as f32))
                        .w(relative(scale))
                        .h_full()
                        .pr(px(GAP))
                        .when(lifted, |v| v.invisible())
                        .child(tab),
                );
                if selected
                    && !lifted
                    && let Some(mark) = indicator
                {
                    shell = shell.child(Self::active_mark(mark * scale - i as f32, scale));
                }
            }
            items.push(shell);
        }
        items
    }

    fn active_mark(offset: f32, width: f32) -> Div {
        div()
            .absolute()
            .bottom(px(-2.))
            .left(relative(offset))
            .w(relative(width))
            .px(px(11.))
            .child(div().w_full().h(px(2.)).rounded_full().bg(shade(BLUE)))
    }

    pub(super) fn tab_bar(
        &mut self,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let overview = self.overview.is_some();
        let label = tr("所有会话", "All sessions");
        let groups = cx.global::<Groups>();
        let incoming = groups
            .drop_target
            .as_ref()
            .filter(|target| target.window == w.window_handle().window_id())
            .map(|target| (target.index.min(self.views.len()), target.title.clone()));
        let drop_here = incoming.is_some();
        let items = self.tab_items(incoming, w, cx);
        let strip = row()
            .id("session-tabs")
            .role(Role::TabList)
            .absolute()
            .size_full()
            .gap_0()
            .overflow_x_scroll()
            .track_scroll(&self.strip.scroll)
            .children(items);
        let content = row()
            .gap(px(6.))
            .h_full()
            .pr(px(22.))
            .child(Self::tab_events(cx))
            .child(
                div()
                    .relative()
                    .flex_none()
                    .h(px(TAB_HEIGHT))
                    .occlude()
                    .child(
                        Button::new("session-overview")
                            .ghost()
                            .compact()
                            .h_full()
                            .px(px(9.))
                            .rounded(px(TAB_RADIUS))
                            .cursor_pointer()
                            .text_color(shade(MUTED))
                            .child(
                                row()
                                    .gap(px(5.))
                                    .text_size(px(TAB_TEXT))
                                    .child(icon("layout-grid", 14.))
                                    .child(tr("总览", "All")),
                            )
                            .accessibility_label(label)
                            .tooltip(label)
                            .toggled(overview)
                            .when(overview, |b| {
                                b.bg(elevated()).shadow_xs().text_color(shade(BLUE))
                            })
                            .on_click(cx.listener(|tabs, _, w, cx| tabs.toggle_overview(w, cx))),
                    )
                    .when(overview, |v| v.child(Self::active_mark(0., 1.))),
            )
            // The native title bar takes its minimum width from its children.
            // Keep the scroll content out of that intrinsic measurement so
            // long tab lists cannot push the window controls off-screen.
            .child(div().relative().flex_1().min_w_0().h_full().child(strip));
        caption(w, content)
            .bg(session_material())
            .when(drop_here, |bar| bar.border_color(shade(BLUE)))
    }
}

#[cfg(test)]
mod tests {
    use super::{CAPTION, Slots, moved, point, px, tear_off};

    #[test]
    fn a_lifted_tab_leaves_a_gap_at_the_actual_drop_index() {
        let order = |lifted, gap| {
            let slots = Slots { lifted, gap };
            (0..4)
                .filter(|i| Some(*i) != lifted)
                .map(|i| slots.position(i))
                .collect::<Vec<_>>()
        };
        assert_eq!(order(Some(0), Some(2)), [0, 1, 3]);
        assert_eq!(order(Some(3), Some(1)), [0, 2, 3]);
        assert_eq!(order(Some(2), None), [0, 1, 2]);
        assert_eq!(order(None, Some(2)), [0, 1, 3, 4]);
        assert_eq!(order(None, Some(4)), [0, 1, 2, 3]);
    }

    #[test]
    fn a_click_or_horizontal_reorder_does_not_tear_off() {
        let p = |x, y| point(px(x), px(y));
        assert!(!moved(p(160., 12.), p(162., 14.)));
        assert!(moved(p(160., 12.), p(510., 12.)));
        assert!(!tear_off(p(510., 12.), px(850.)));
        assert!(!tear_off(p(510., CAPTION + 2.), px(850.)));
        assert!(tear_off(p(510., 130.), px(850.)));
        assert!(tear_off(p(-20., 12.), px(850.)));
    }
}
