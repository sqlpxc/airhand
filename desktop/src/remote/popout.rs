//! A second view of one decoder, not a second connection or an input focus
//! shared with the session window.
use super::*;
use crate::playback::Mirror;
use airhand_proto::session::DisplayInfo;
use std::cell::{Cell, OnceCell, RefCell};
use std::rc::{Rc, Weak};
use toolbar::glass;

mod interaction;
use interaction::{Event, LocalInput};
#[cfg(test)]
mod tests;

#[derive(Clone, PartialEq)]
struct Target {
    sid: u32,
    stream: u8,
    display: DisplayInfo,
}

impl Target {
    fn matches(&self, sid: Option<u32>, shown: &[DisplayInfo]) -> bool {
        sid == Some(self.sid)
            && shown
                .get(self.stream as usize)
                .is_some_and(|d| d.same_source(&self.display))
    }

    fn label(&self) -> String {
        format!(
            "{} {}",
            tr("屏幕", "Display"),
            u16::from(self.display.index) + 1
        )
    }
}

struct Source {
    remote: WeakEntity<Remote>,
    media: std::sync::Weak<Media>,
    target: Target,
    mirror: Mirror,
    window: OnceCell<(AnyWindowHandle, WeakEntity<Popout>)>,
    client: Cell<Option<drag::Client>>,
    siblings: Popouts,
}

// Reserve one slot per decoder before the async open. Lookups are local to
// this session, even while another connection has the very same stream IDs.
#[derive(Clone, Default)]
pub(super) struct Popouts(Rc<[RefCell<Weak<Source>>; MAX_STREAMS as usize]>);

impl Popouts {
    fn live(&self) -> impl Iterator<Item = Rc<Source>> {
        self.0.iter().filter_map(|slot| slot.borrow().upgrade())
    }
}

fn activate(handle: AnyWindowHandle, cx: &mut App) {
    cx.defer(move |cx| {
        let _ = handle.update(cx, |_, w, _| w.activate_window());
    });
}

impl Remote {
    /// Only the capture owner sends input. A sibling supplies its current
    /// geometry, never focus, another button edge or a second input queue.
    pub(super) fn drag_position(
        &self,
        from: Option<drag::Client>,
        position: Point<Pixels>,
        w: &Window,
        cx: &App,
    ) -> Option<InputEvent> {
        if !drag::outside(position, w)
            || self.screens.shown.len() < 2
            || !self.in_control_mode()
            || self.mouse.capturing()
            || !self.interactive()
        {
            return None;
        }
        let screen = from?.screen(position);
        if let Some(p) = self.drag_client.and_then(|c| c.local(screen)) {
            return if self.dock.blocks(p) {
                None
            } else {
                hit_test(&self.tiles, p)
            };
        }
        for source in self.popouts.live() {
            let Some((handle, view)) = source.window.get() else {
                continue;
            };
            // The source entity is already leased by the event handler.
            if *handle == w.window_handle() {
                continue;
            }
            let Some(p) = source.client.get().and_then(|c| c.local(screen)) else {
                continue;
            };
            // Only read the one hit view, never during another window's render.
            let view = view.upgrade()?;
            let target = view.read(cx);
            if target.mode != Mode::Control || source.mode(self) != Some(Mode::Control) {
                return None;
            }
            return target.input.position(target.rect?, source.target.stream, p);
        }
        None
    }

    pub(super) fn screens_panel(&self, sid: u32, cx: &mut Context<Self>) -> Div {
        let mut line = column().w_full().flex_none().gap_1();
        let stitched = self.screens.shown.len() > 1;
        let current = self.screens.shown.first().map(|d| d.index);
        for display in &self.screens.available {
            let index = display.index;
            let label = format!(
                "{} {} · {}×{}",
                tr("屏幕", "Display"),
                u16::from(index) + 1,
                display.width,
                display.height
            );
            line = line.child(
                tools::toggle(
                    cx,
                    ("display", index as usize),
                    label,
                    !stitched && current == Some(index),
                )
                .w_full()
                .on_click(cx.listener(move |this, _, w, cx| {
                    if this.sid() == Some(sid) && w.is_window_active() {
                        this.select_display(sid, index, false);
                        this.dismiss_panel(w, cx);
                    }
                })),
            );
        }
        if let Some(index) = current
            && self.screens.limit > 1
        {
            line = line.child(
                tools::setting(cx, "stitch", tr("拼接显示", "Stitch displays"), stitched).on_click(
                    cx.listener(move |this, _, w, cx| {
                        if this.sid() == Some(sid) && w.is_window_active() {
                            this.select_display(sid, index, !stitched);
                            w.focus(&this.focus, cx);
                        }
                    }),
                ),
            );
        }
        if !stitched {
            return line;
        }
        line = line
            .child(tools::divider())
            .child(tools::section_label(tr("在单独窗口查看", "View in separate window")).px_2());
        for (index, display) in self.screens.shown.iter().enumerate() {
            let target = Target {
                sid,
                stream: index as u8,
                display: display.clone(),
            };
            line = line.child(
                tools::toggle(
                    cx,
                    ("popout", index),
                    format!("{} · {}×{}", target.label(), display.width, display.height),
                    false,
                )
                .icon(icon("external-link", 14.))
                .accessibility_label(format!(
                    "{} · {} · {}×{}",
                    target.label(),
                    display.name,
                    display.width,
                    display.height
                ))
                .on_click(cx.listener(move |this, _, w, cx| {
                    if w.is_window_active() && target.matches(this.sid(), &this.screens.shown) {
                        this.open_popout(target.clone(), cx);
                    }
                })),
            );
        }
        line
    }

    fn open_popout(&mut self, target: Target, cx: &mut Context<Self>) {
        if !matches!(self.phase, Phase::Live) || self.terminal.is_some() {
            return;
        }
        let slot = target.stream as usize;
        if let Some(existing) = self.popouts.0[slot].borrow().upgrade()
            && existing.mode(self).is_some()
        {
            if let Some((handle, _)) = existing.window.get() {
                activate(*handle, cx);
            }
            return;
        }
        let Some(mirror) = self
            .media
            .upgrade()
            .and_then(|media| media.mirror(target.stream))
        else {
            self.notice = Some(tr("画面暂时不可用", "Display unavailable.").into());
            cx.notify();
            return;
        };
        let title = format!(
            "{} · {} — Airhand",
            self.launch.device.title(),
            target.label()
        );
        let source = Rc::new(Source {
            remote: cx.weak_entity(),
            media: self.media.clone(),
            target,
            mirror,
            window: OnceCell::new(),
            client: Cell::new(None),
            siblings: self.popouts.clone(),
        });
        self.popouts.0[slot].replace(Rc::downgrade(&source));
        let mut options = window(&title, 960., 600., cx);
        options.window_min_size = Some(size(px(440.), px(260.)));
        let task = gpui_kit::open_window(options, cx, move |w, cx| {
            cx.new(|cx| Popout::new(source, w, cx))
        });
        cx.spawn(async move |remote, cx| {
            if let Err(error) = task.await {
                tracing::warn!("opening display window: {error:#}");
                let _ = remote.update(cx, |remote, cx| {
                    remote.notice =
                        Some(tr("无法打开独立窗口", "Could not open the display window.").into());
                    cx.notify();
                });
            }
        })
        .detach();
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Control,
    Watch,
    // The owner cannot accept input right now, e.g. while drawing or locked.
    Unavailable,
}

impl Source {
    fn mode(&self, remote: &Remote) -> Option<Mode> {
        // The watch sender belongs to this particular decoder. Even if a
        // replacement gets the same sid, display and stream, the old rx closes.
        if self.mirror.rx.is_closed()
            || !self.media.ptr_eq(&remote.media)
            || !self.target.matches(remote.sid(), &remote.screens.shown)
        {
            return None;
        }
        let surface = remote.surfaces.get(self.target.stream as usize)?.as_ref()?;
        Some(if remote.view_only {
            Mode::Watch
        } else if remote.keyboard_ready() && !remote.locked() && surface.picture.is_some() {
            Mode::Control
        } else {
            Mode::Unavailable
        })
    }
}

struct Popout {
    source: Rc<Source>,
    mode: Mode,
    image: Option<Arc<RenderImage>>,
    rect: Option<VideoRect>,
    frost: glass::Frost,
    toolbar: Toolbar,
    stats: Option<toolbar::LinkStats>,
    revealed: bool,
    focus: FocusHandle,
    input: LocalInput,
    sync_caps: bool,
    shortcut_target: airhand_profile::ShortcutMode,
    cursor: cursor::Cursor,
    cursor_output: cursor::Output,
    _frames: Task<()>,
    _session: Option<[Subscription; 2]>,
}

impl Popout {
    fn new(source: Rc<Source>, w: &mut Window, cx: &mut Context<Self>) -> Self {
        let _ = source.window.set((w.window_handle(), cx.weak_entity()));
        source.client.set(drag::Client::new(w));
        let focus = cx.focus_handle();
        w.focus(&focus, cx);
        cx.observe_global_in::<Toolbar>(w, |this, _, cx| {
            this.toolbar = *cx.global::<Toolbar>();
            this.revealed = false;
            cx.notify();
        })
        .detach();
        // GPUI dispatches focus listeners inside draw, before recording the
        // window for every accessed entity. Defer any read of Remote.
        cx.on_focus(&focus, w, |_, _, cx| cx.notify()).detach();
        cx.on_blur(&focus, w, |this, w, cx| {
            if this.input.keyboard.locked() {
                this.input.keyboard.stop_lock();
            }
            cx.defer_in(w, |this, _, cx| this.release(cx));
        })
        .detach();
        cx.observe_window_activation(w, |this, w, cx| {
            if w.is_window_active() {
                cx.set_global(Foreground(w.window_handle().window_id()));
                cx.notify();
            } else {
                this.release(cx);
                cx.notify();
            }
        })
        .detach();
        cx.observe_window_bounds(w, |this, w, _| {
            this.source.client.set(drag::Client::new(w));
        })
        .detach();
        cx.observe_window_visibility(w, |this, visibility, w, cx| {
            this.source.client.set(drag::Client::new(w));
            if !visibility.is_visible() {
                this.release(cx);
                cx.notify();
            }
        })
        .detach();
        let view = cx.weak_entity();
        w.on_window_should_close(cx, move |w, cx| {
            let _ = view.update(cx, |this, cx| this.clear(w, cx));
            true
        });
        cx.on_release(|this, cx| this.release(cx)).detach();

        // Do not read Remote in render: GPUI associates an accessed entity
        // with the most recently drawn window for subsequent update_in calls.
        let owner = source.remote.upgrade();
        let mode = owner.as_ref().and_then(|r| source.mode(r.read(cx)));
        let mut cursor = cursor::Cursor::default();
        let mut cursor_output = cursor::Output::System;
        let mut sync_caps = false;
        let mut stats = None;
        let mut shortcut_target = airhand_profile::ShortcutMode::Off;
        if let Some(owner) = &owner {
            let remote = owner.read(cx);
            stats = remote.dock.stats;
            cursor.follow(&remote.cursor);
            cursor_output = remote.cursor_output();
            sync_caps = controls::sync_caps(remote.launch.mode, remote.platform);
            shortcut_target = remote.shortcut_target();
        }
        if mode.is_none() {
            w.defer(cx, |w, _| w.remove_window());
        }
        let session = owner.map(|owner| {
            [
                cx.observe_in(&owner, w, |this, owner, w, cx| {
                    let remote = owner.read(cx);
                    let Some(mode) = this.source.mode(remote) else {
                        this.close(w, cx);
                        return;
                    };
                    this.cursor.follow(&remote.cursor);
                    this.cursor_output = remote.cursor_output();
                    this.sync_caps = controls::sync_caps(remote.launch.mode, remote.platform);
                    let stats = remote.dock.stats;
                    if this.shortcut_target != remote.shortcut_target() {
                        this.shortcut_target = remote.shortcut_target();
                        if this.input.keyboard.shortcuts_unavailable() {
                            this.input.keyboard.stop_lock();
                        }
                        if !this.shortcut_target.allows(w.is_fullscreen())
                            && this.input.keyboard.locked()
                        {
                            this.release(cx);
                        }
                        cx.notify();
                    }
                    if this.stats != stats {
                        this.stats = stats;
                        cx.notify();
                    }
                    if this.mode != mode {
                        this.input = LocalInput::default();
                        this.mode = mode;
                        cx.notify();
                    }
                    this.refresh_cursor(w, cx);
                }),
                cx.observe_release_in(&owner, w, |this, _, w, cx| this.close(w, cx)),
            ]
        });

        // The window owns the lease; its task only watches the latest value.
        let mut rx = source.mirror.rx.clone();
        let image = mode.and_then(|_| rx.borrow_and_update().clone());
        let frames = cx.spawn_in(w, async move |this, cx| {
            while rx.changed().await.is_ok() && !rx.is_closed() {
                let image = rx.borrow_and_update().clone();
                if this
                    .update_in(cx, |this, w, cx| {
                        if image.is_none() {
                            this.release(cx);
                            this.rect = None;
                        }
                        this.replace(image, w);
                        cx.notify();
                    })
                    .is_err()
                {
                    return;
                }
            }
            let _ = this.update_in(cx, |this, w, cx| this.close(w, cx));
        });
        Self {
            source,
            mode: mode.unwrap_or(Mode::Watch),
            image,
            rect: None,
            frost: glass::Frost::default(),
            toolbar: *cx.global::<Toolbar>(),
            stats,
            revealed: false,
            focus,
            input: LocalInput::default(),
            sync_caps,
            shortcut_target,
            cursor,
            cursor_output,
            _frames: frames,
            _session: session,
        }
    }

    fn replace(&mut self, image: Option<Arc<RenderImage>>, w: &mut Window) {
        if let Some(old) = std::mem::replace(&mut self.image, image) {
            let _ = w.drop_image(old);
        }
    }

    fn clear(&mut self, w: &mut Window, cx: &App) {
        self.release(cx);
        self.rect = None;
        self.frost.clear(w);
        self.replace(None, w);
    }

    fn close(&mut self, w: &mut Window, cx: &App) {
        self.clear(w, cx);
        w.remove_window();
    }

    fn release(&mut self, cx: &App) {
        self.cursor.cancel();
        let events = self.input.release();
        if !events.is_empty()
            && let Some(owner) = self.source.remote.upgrade()
            && self.source.mode(owner.read(cx)) == Some(Mode::Control)
        {
            owner.read(cx).input(events);
        }
    }

    fn refresh_cursor(&mut self, w: &Window, cx: &mut Context<Self>) {
        cx.defer_in(w, |this, w, _| {
            if let Some(rect) = this.rect
                && this.mode == Mode::Control
                && this.cursor_output != cursor::Output::System
                && w.is_window_active()
                && w.is_visible()
                && this.focus.is_focused(w)
            {
                let scale =
                    rect.width * w.scale_factor() / this.source.target.display.width.max(1) as f32;
                this.cursor
                    .display(w, &[Some(rect)], scale, this.cursor_output);
            } else {
                this.cursor.cancel();
            }
        });
    }

    fn shortcut_wake(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.send(Event::Shortcuts, w, cx);
    }

    fn send(&mut self, event: Event<'_>, w: &Window, cx: &mut Context<Self>) {
        if !controls::focused(&self.focus, w) {
            self.release(cx);
            return;
        }
        let Some(owner) = self.source.remote.upgrade() else {
            self.input = LocalInput::default();
            return;
        };
        let remote = owner.read(cx);
        // The toolbar label is cached, never the authorization to send.
        let allowed = self.mode == Mode::Control && self.source.mode(remote) == Some(Mode::Control);
        if self.input.keyboard.locked() && !self.input.keyboard.lock_active() {
            self.input.keyboard.lost_shortcuts();
            self.release(cx);
            cx.notify();
            return;
        }
        if self.input.keyboard.locked()
            && (!allowed
                || self.rect.is_none()
                || !remote.shortcut_target().allows(w.is_fullscreen()))
        {
            self.release(cx);
            cx.notify();
            return;
        }
        let keyboard_event = matches!(
            event,
            Event::KeyDown(..) | Event::KeyUp(_) | Event::Modifiers(_) | Event::Shortcuts
        );
        remote.input(self.input.events(
            event,
            allowed,
            self.rect,
            self.source.target.stream,
            remote.key_options(w, &remote.keymaps),
            |point| remote.drag_position(self.source.client.get(), point, w, cx),
        ));
        if keyboard_event
            && let Some(keys) = self
                .input
                .keyboard
                .check_release(false, w, cx, Self::shortcut_wake)
        {
            remote.input(keys);
            cx.notify();
        }
    }

    fn toolbar(&mut self, w: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let viewport = VideoRect::below_header(w.viewport_size(), caption_height(w));
        let handle = !self.toolbar.pinned && !self.revealed;
        let actions = (!handle).then(|| self.actions(w, cx));
        let layout = self.toolbar.layout(viewport, actions, None);
        self.input.exclusion = Some(layout.hit);
        #[cfg(windows)]
        {
            self.cursor.exclusion = [Some(layout.hit), None];
        }
        if !handle && let (Some(tile), Some(image)) = (self.rect, &self.image) {
            self.frost.mirror(layout.paint, tile, image, w);
        } else {
            self.frost.clear(w);
        }
        self.frost
            .panel(layout)
            .id("display-toolbar")
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                this.revealed = *hovered;
                cx.notify();
            }))
            .when(handle, |bar| {
                bar.on_any_mouse_down(cx.listener(|this, _, _, cx| {
                    this.revealed = true;
                    cx.notify();
                }))
            })
            .into_any_element()
    }

    fn actions(&self, w: &Window, cx: &mut Context<Self>) -> glass::Bar {
        let back = tr("返回会话", "Back to session");
        let side = self.toolbar.edge.side();
        let mut bar = glass::Bar::default();
        bar.caption(
            glass::style(toolbar::button("session", "layout-grid", back), cx).on_click(
                cx.listener(|this, _, _, cx| {
                    this.release(cx);
                    let remote = this.source.remote.clone();
                    cx.defer(move |cx| {
                        if let Some(view) = remote.upgrade() {
                            Remote::activate(&view, cx);
                        }
                    });
                }),
            ),
            back,
            144.,
        );
        if side {
            bar.side_metrics(true, self.stats, None);
        } else {
            // Use this stream's decoded size, not the monitor's native mode.
            let resolution = self.image.as_ref().map(|image| {
                let size = image.size(0);
                (size.width.0 as u32, size.height.0 as u32)
            });
            let mode = if self.mode == Mode::Watch {
                ConnectionMode::Watch
            } else {
                ConnectionMode::Control
            };
            let mut detail = self.source.target.label();
            if self.mode == Mode::Unavailable && resolution.is_some() {
                detail.push_str(tr(" · 暂不可操作", " · Input unavailable"));
            }
            bar.status(resolution, mode, self.stats, Some(detail.into()), None);
        }
        for other in self.source.siblings.live() {
            if other.target.sid == self.source.target.sid
                && other.media.ptr_eq(&self.source.media)
                && other.target.stream != self.source.target.stream
                && !other.mirror.rx.is_closed()
                && let Some(&(handle, _)) = other.window.get()
            {
                bar.push(
                    glass::style(
                        Button::new(("switch-window", other.target.stream as usize))
                            .compact()
                            .label((u16::from(other.target.display.index) + 1).to_string())
                            .tooltip(format!(
                                "{} · {}",
                                tr("切换窗口", "Switch window"),
                                other.target.label()
                            )),
                        cx,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.release(cx);
                        activate(handle, cx);
                    })),
                );
            }
        }
        bar.divider(side);
        if self.mode == Mode::Control && self.shortcut_target.allows(w.is_fullscreen()) {
            let keyboard = &self.input.keyboard;
            let label = if keyboard.shortcut_pending() {
                tr(
                    "等待接管 · 点击取消",
                    "Waiting for shortcuts · Click to cancel",
                )
            } else if keyboard.locked() {
                tr(
                    "键盘接管中 · 长按 Ctrl+Alt+Shift 暂停",
                    "Keyboard captured · Hold Ctrl+Alt+Shift to pause",
                )
            } else if keyboard.shortcuts_unavailable() {
                tr(
                    "快捷键未接管 · 点击重试",
                    "Shortcuts unavailable · Click to retry",
                )
            } else {
                tr("点击恢复快捷键接管", "Click to resume shortcuts")
            };
            bar.push(
                glass::style(toolbar::button("shortcuts", "keyboard", label), cx)
                    .when(keyboard.locked() && !keyboard.shortcut_pending(), |b| {
                        glass::selected(b, cx)
                    })
                    .on_click(cx.listener(|this, _, w, cx| {
                        if !w.is_window_active() || this.mode != Mode::Control {
                            return;
                        }
                        if this.input.keyboard.locked() {
                            let keys = this.input.keyboard.pause_shortcuts();
                            if let Some(owner) = this.source.remote.upgrade()
                                && this.source.mode(owner.read(cx)) == Some(Mode::Control)
                            {
                                owner.read(cx).input(keys);
                            }
                        } else {
                            this.input.keyboard.stop_lock();
                        }
                        w.focus(&this.focus, cx);
                        cx.notify();
                    })),
            );
        }
        let pinned = self.toolbar.pinned;
        bar.push(
            glass::style(
                toolbar::button(
                    "pin",
                    "pin",
                    if pinned {
                        tr("自动隐藏工具栏", "Auto-hide toolbar")
                    } else {
                        tr("固定工具栏", "Pin toolbar")
                    },
                ),
                cx,
            )
            .when(pinned, |b| glass::selected(b, cx))
            .on_click(cx.listener(|this, _, w, cx| {
                this.toolbar.pinned = !this.toolbar.pinned;
                this.revealed = !this.toolbar.pinned;
                w.focus(&this.focus, cx);
                cx.notify();
            })),
        );
        let toggle = if w.is_fullscreen() {
            tr("退出全屏", "Exit fullscreen")
        } else {
            tr("全屏", "Fullscreen")
        };
        bar.caption(
            glass::style(
                toolbar::button(
                    "fullscreen",
                    if w.is_fullscreen() {
                        "minimize-2"
                    } else {
                        "maximize-2"
                    },
                    toggle,
                ),
                cx,
            )
            .on_click(cx.listener(|this, _, w, cx| {
                w.focus(&this.focus, cx);
                w.toggle_fullscreen();
            })),
            toggle,
            184.,
        );
        bar.push(
            glass::danger(
                toolbar::button("close", "x", tr("关闭独立窗口", "Close window")),
                cx,
            )
            .on_click(cx.listener(|this, _, w, cx| this.close(w, cx))),
        );
        bar
    }
}

fn fit(
    view: Size<Pixels>,
    header: f32,
    scale: f32,
    image: Size<DevicePixels>,
) -> Option<VideoRect> {
    let area = VideoRect::below_header(view, header);
    area.fit(image.width.0 as f32, image.height.0 as f32)?
        .aligned(scale)
}

impl Render for Popout {
    fn render(&mut self, w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.rect = self.image.as_ref().and_then(|image| {
            fit(
                w.viewport_size(),
                caption_height(w),
                w.scale_factor(),
                image.size(0),
            )
        });
        let active =
            self.mode == Mode::Control && self.rect.is_some() && controls::focused(&self.focus, w);
        if active {
            self.input
                .keyboard
                .prime_caps(self.sync_caps.then(|| w.capslock().on));
        }
        if self.input.keyboard.locked() && !self.input.keyboard.lock_active() {
            self.input.keyboard.lost_shortcuts();
            cx.defer_in(w, |this, _, cx| {
                this.release(cx);
                cx.notify();
            });
        } else if active && self.shortcut_target.allows(w.is_fullscreen()) {
            self.input
                .keyboard
                .ensure_shortcuts(w, cx, Self::shortcut_wake);
        } else if self.input.keyboard.locked() {
            self.input.keyboard.stop_lock();
            cx.defer_in(w, |this, _, cx| this.release(cx));
        }
        let bar = self.toolbar(w, cx);
        self.refresh_cursor(w, cx);
        let mut video = div()
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .items_center()
            .justify_center()
            .child(drag::outside_moves(cx.listener(
                |this, e: &MouseMoveEvent, w, cx| {
                    if this.input.dragging() {
                        this.send(Event::Move(e.position), w, cx);
                    }
                },
            )))
            .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, w, cx| {
                #[cfg(not(windows))]
                this.refresh_cursor(w, cx);
                this.send(Event::Move(e.position), w, cx);
            }))
            .on_any_mouse_down(cx.listener(|this, e: &MouseDownEvent, w, cx| {
                w.focus(&this.focus, cx);
                if e.button == MouseButton::Left
                    && this.rect.is_some_and(|r| r.contains(e.position))
                {
                    cx.notify();
                }
                this.send(Event::Down(e.position, e.button), w, cx);
            }))
            .on_scroll(cx.listener(|this, e: &ScrollEvent, w, cx| {
                this.send(Event::Scroll(e.position, e.delta), w, cx);
            }));
        for button in MouseButton::all() {
            let up = |this: &mut Self, e: &MouseUpEvent, w: &mut Window, cx: &mut Context<Self>| {
                this.send(Event::Up(e.position, e.button), w, cx);
            };
            video = video
                .on_mouse_up(button, cx.listener(up))
                .on_mouse_up_out(button, cx.listener(up));
        }
        video = match (&self.image, self.rect) {
            (Some(image), Some(r)) => video.child(
                div()
                    .absolute()
                    .left(px(r.left))
                    .top(px(r.top - caption_height(w)))
                    .w(px(r.width))
                    .h(px(r.height))
                    .child(img(image.clone()).size_full().object_fit(ObjectFit::Fill)),
            ),
            _ => video.child(tr("正在等待画面…", "Waiting for video…")),
        };
        #[cfg(not(windows))]
        let video =
            video
                .id("popout-video")
                .on_hover(cx.listener(|this, hovered: &bool, w, cx| {
                    this.cursor.hovered = *hovered;
                    this.refresh_cursor(w, cx);
                }));
        column()
            .relative()
            .size_full()
            .bg(rgb(0x101420))
            .text_color(white())
            .text_size(px(14.))
            .track_focus(&self.focus)
            .when(active, |root| root.key_context(input::KEY_CONTEXT))
            .on_key_down(cx.listener(|this, e: &KeyDownEvent, w, cx| {
                let key = &e.keystroke;
                if this.input.keyboard.consumed(key, true) {
                    cx.stop_propagation();
                    return;
                }
                if this.input.keyboard.fullscreen_shortcut(key, e.is_held) {
                    if controls::focused(&this.focus, w) {
                        this.input.keyboard.consume(key);
                        w.toggle_fullscreen();
                    }
                } else {
                    this.send(Event::KeyDown(key, e.is_held), w, cx);
                }
                cx.stop_propagation();
            }))
            .on_key_up(cx.listener(|this, e: &KeyUpEvent, w, cx| {
                if !this.input.keyboard.consumed(&e.keystroke, false) {
                    this.send(Event::KeyUp(&e.keystroke), w, cx);
                }
                if this.shortcut_target.allows(w.is_fullscreen())
                    && this.input.keyboard.ready_for_shortcuts()
                {
                    cx.notify();
                }
                cx.stop_propagation();
            }))
            .on_modifiers_changed(cx.listener(|this, e: &ModifiersChangedEvent, w, cx| {
                this.send(Event::Modifiers(e.modifiers), w, cx);
                if !e.modifiers.modified()
                    && this.shortcut_target.allows(w.is_fullscreen())
                    && this.input.keyboard.ready_for_shortcuts()
                {
                    cx.notify();
                }
            }))
            .children(session_caption(w, self.source.target.label()))
            .child(video)
            .when(active, |root| {
                root.children(controls::capture_hint(&self.input.keyboard, None, w))
            })
            .child(bar)
    }
}
