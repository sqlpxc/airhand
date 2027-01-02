//! The first surviving desktop window accepts new connections. Only a window
//! owns strong references to its tabs; the hub and the overview do not.
use super::*;
use crate::preferences;
use std::rc::Rc;

mod overview;
mod strip;
#[cfg(all(test, windows, debug_assertions))]
mod tests;
use overview::Overview;

#[derive(Clone)]
struct Group {
    window: AnyWindowHandle,
    tabs: WeakEntity<Tabs>,
}

#[derive(Default)]
struct Groups {
    windows: Vec<Group>,
    drop_target: Option<strip::DropTarget>,
    // GPUI opens windows asynchronously. Serialize the first open and the
    // subsequent inserts, including launches for *different* devices.
    opening: Rc<tokio::sync::Mutex<()>>,
}
impl Global for Groups {}

pub(crate) fn init(cx: &mut App) {
    cx.set_global(Groups::default());
    cx.on_window_closed(|cx, id| {
        let groups = cx.global_mut::<Groups>();
        groups.windows.retain(|g| g.window.window_id() != id);
        if groups
            .drop_target
            .as_ref()
            .is_some_and(|d| d.source == id || d.window == id)
        {
            groups.drop_target = None;
        }
    })
    .detach();
}

pub(super) struct Tabs {
    views: Vec<Entity<Remote>>,
    active: Option<EntityId>,
    overview: Option<Entity<Overview>>,
    strip: strip::Strip,
    arrival: Option<strip::Arrival>,
    // 该 tab 窗口最近一次普通态几何（全屏不更新），关闭时写给窗口内各设备。
    geometry: Option<WindowGeometry>,
    // 窗口内各 tab 的已认证 host_key，随 views 变化刷新。
    devices: Vec<String>,
}

impl Remote {
    pub(crate) fn open(
        launch: SessionLaunch,
        controller: Arc<Controller>,
        workspace: Entity<Workspace>,
        cx: &mut App,
    ) -> Task<anyhow::Result<Entity<Self>>> {
        // 新建窗口时按设备恢复上次关闭的几何；无记录或越屏时保持默认 1120x720 居中。
        let geometry = preferences::geometry(launch.device.host_key.as_deref(), cx);
        let options = session_window(&launch.window_title(), geometry, cx);
        if !matches!(launch.mode, ConnectionMode::Control | ConnectionMode::Watch) {
            // Terminals have their own shell tabs; remote apps and extension
            // windows retain their independent size and display semantics.
            let task = open_glass(options, cx, move |w, cx| {
                cx.new(|cx| Self::new(launch, controller, workspace, None, w, cx))
            });
            return cx.spawn(async move |_| Ok(task.await?.1));
        }
        let opening = cx.global::<Groups>().opening.clone();
        cx.spawn(async move |cx| {
            let _guard = opening.lock().await;
            let primary = cx.update(|cx| cx.global::<Groups>().windows.first().cloned());
            let group = match primary {
                Some(group) => group,
                None => cx.update(|cx| Tabs::open(options, cx)).await?,
            };
            group.window.update(cx, |_, w, cx| {
                group.tabs.update(cx, |tabs, cx| {
                    tabs.hide_current(w, cx);
                    let owner = cx.weak_entity();
                    let view =
                        cx.new(|cx| Self::new(launch, controller, workspace, Some(owner), w, cx));
                    tabs.views.push(view.clone());
                    tabs.refresh_devices(cx);
                    tabs.select(view.entity_id(), w, cx);
                    cx.activate(true);
                    w.activate_window();
                    view
                })
            })?
        })
    }

    pub(crate) fn activate(view: &Entity<Self>, cx: &mut App) -> bool {
        let remote = view.read(cx);
        let group = remote.tabs.clone();
        let id = view.entity_id();
        remote
            .window
            .update(cx, |_, w, cx| {
                if let Some(group) = group
                    && group.update(cx, |tabs, cx| tabs.select(id, w, cx)).is_err()
                {
                    return false;
                }
                cx.activate(true);
                w.activate_window();
                true
            })
            .unwrap_or(false)
    }

    pub(super) fn disconnect(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if let Some(tabs) = self.tabs.clone() {
            let id = cx.entity_id();
            w.defer(cx, move |w, cx| {
                let _ = tabs.update(cx, |tabs, cx| tabs.close(id, w, cx));
            });
        } else {
            self.close_media(w);
            w.remove_window();
        }
    }

    fn hide_tab(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.release();
        self.leave_clipboard(cx);
        self.access.cancel_confirmation();
        self.switch_panel(w);
        self.dock.cancel_interaction();
        self.dock.clear_frost(w);
        self.tiles.fill(None);
        self.drag_client = None;
        for surface in self.surfaces.iter_mut().flatten() {
            surface.place(None, 0);
            #[cfg(target_os = "linux")]
            surface.position_underlay(None, cx);
        }
        self.selected = false;
        self.visible = false;
        self.tab_display_changed(w, cx);
        self.refresh_visibility(None);
        cx.notify();
    }

    fn show_tab(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.selected = true;
        self.visible = w.is_visible();
        self.drag_client = drag::Client::new(w);
        self.update_title(w);
        if self.connection.is_some() {
            Self::live_background(w);
        } else {
            w.set_background_appearance(glass_appearance());
        }
        if matches!(self.phase, Phase::Pairing(_)) {
            cx.focus_view(&self.pairing, w);
        } else {
            w.focus(&self.focus, cx);
        }
        self.tab_display_changed(w, cx);
        self.sync_stream_settings(self.stream_settings(), w);
        self.refresh_visibility(None);
        cx.notify();
    }

    fn reparent(
        &mut self,
        owner: WeakEntity<Tabs>,
        from: &mut Window,
        to: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.tabs = Some(owner);
        self.window_events.clear();
        self.pairing = Self::pairing_field(self.pairing.read(cx).value().to_string(), to, cx);
        self.bind_window(to, cx);
        self.dock.quality = Default::default();
        self.dock.clear_frost(from);
        let media = self.media.upgrade();
        for stream in 0..MAX_STREAMS {
            let i = stream as usize;
            if let Some(old) = self.surfaces[i].take() {
                old.retire(from);
                if let Some(media) = &media {
                    let surface = self.new_surface(stream, to);
                    media.move_surface(stream, &surface);
                    self.surfaces[i] = Some(surface);
                    if let Some(sid) = self.sid() {
                        self.send(Command::Keyframe { sid, stream });
                    }
                }
            }
        }
    }
}

impl Tabs {
    /// 跟踪 tab 窗口的普通态几何；全屏中不更新，避免把全屏 bounds 写进记忆。
    fn capture_geometry(&mut self, window: &Window) {
        if window.is_fullscreen() {
            return;
        }
        // Maximized 变体的 bounds 即恢复态几何，各平台语义一致。
        let (WindowBounds::Windowed(bounds) | WindowBounds::Maximized(bounds)) =
            window.window_bounds()
        else {
            return;
        };
        let geometry = WindowGeometry {
            x: f32::from(bounds.origin.x),
            y: f32::from(bounds.origin.y),
            width: f32::from(bounds.size.width),
            height: f32::from(bounds.size.height),
            maximized: window.is_maximized(),
        };
        if geometry.valid() {
            self.geometry = Some(geometry);
        }
    }

    /// 刷新窗口内各 tab 的 host_key 集合（去重），用于关闭时落盘。
    fn refresh_devices(&mut self, cx: &App) {
        self.devices = self
            .views
            .iter()
            .filter_map(|v| v.read(cx).launch.device.host_key.clone())
            .collect();
        self.devices.sort();
        self.devices.dedup();
    }

    /// 窗口释放时把最近一次普通态几何写给窗口内每台已配对设备。
    fn persist_geometry(&mut self, cx: &mut App) {
        let Some(geometry) = self.geometry else {
            return;
        };
        for key in &self.devices {
            crate::preferences::save_geometry(key, geometry, cx);
        }
    }

    fn open(options: WindowOptions, cx: &mut App) -> Task<anyhow::Result<Group>> {
        let task = open_glass(options, cx, |w, cx| {
            cx.new(|cx| {
                cx.observe_window_activation(w, |tabs: &mut Self, w, cx| {
                    if w.is_window_active() {
                        cx.set_global(Foreground(w.window_handle().window_id()));
                    } else {
                        tabs.cancel_drag(w, cx);
                    }
                })
                .detach();
                // tab 窗口里多个会话共享一个窗口：几何在窗口级跟踪，释放时写给窗口内所有设备。
                cx.observe_window_bounds(w, |tabs: &mut Self, w, _| tabs.capture_geometry(w))
                    .detach();
                cx.on_release(|tabs: &mut Self, cx: &mut App| tabs.persist_geometry(cx))
                    .detach();
                Self {
                    views: Vec::new(),
                    active: None,
                    overview: None,
                    strip: strip::Strip::new(w, cx),
                    arrival: None,
                    geometry: None,
                    devices: Vec::new(),
                }
            })
        });
        cx.spawn(async move |cx| {
            let (window, tabs) = task.await?;
            let group = Group {
                window,
                tabs: tabs.downgrade(),
            };
            cx.update(|cx| cx.global_mut::<Groups>().windows.push(group.clone()));
            Ok(group)
        })
    }

    fn current(&self) -> Option<&Entity<Remote>> {
        self.views
            .iter()
            .find(|view| Some(view.entity_id()) == self.active)
    }

    fn hide_current(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.clear_arrival(w);
        if let Some(overview) = self.overview.take() {
            overview.update(cx, |grid, _| grid.clear(w));
        } else if let Some(view) = self.current() {
            view.update(cx, |view, cx| view.hide_tab(w, cx));
        }
        self.active = None;
    }

    fn select(&mut self, id: EntityId, w: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.views.iter().position(|v| v.entity_id() == id) else {
            return;
        };
        if self.active != Some(id) || self.overview.is_some() {
            self.hide_current(w, cx);
            self.active = Some(id);
            self.views[index].update(cx, |view, cx| view.show_tab(w, cx));
        }
        self.strip.scroll.scroll_to_item(index);
        cx.notify();
    }

    fn toggle_overview(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some(active) = self.active else { return };
        if self.overview.is_some() {
            self.select(active, w, cx);
            return;
        }
        self.hide_current(w, cx);
        self.active = Some(active);
        w.blur(cx);
        w.set_window_title(tr("所有会话 — Airhand", "All sessions — Airhand"));
        w.set_background_appearance(WindowBackgroundAppearance::Opaque);
        self.overview = Some(cx.new(|cx| Overview::new(w, cx)));
        cx.notify();
    }

    fn take(
        &mut self,
        id: EntityId,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<Remote>> {
        let index = self.views.iter().position(|v| v.entity_id() == id)?;
        let selected = self.active == Some(id);
        if selected && self.overview.is_none() {
            self.hide_current(w, cx);
        }
        let view = self.views.remove(index);
        self.refresh_devices(cx);
        if self.views.is_empty() {
            self.hide_current(w, cx);
            w.remove_window();
        } else if selected {
            let next = self.views[index.min(self.views.len() - 1)].entity_id();
            if self.overview.is_some() {
                self.active = Some(next);
            } else {
                self.select(next, w, cx);
            }
        }
        cx.notify();
        Some(view)
    }

    fn close(&mut self, id: EntityId, w: &mut Window, cx: &mut Context<Self>) {
        // 关闭标签前先把当前窗口几何记到该标签对应设备的 host_key 下。
        self.capture_geometry(w);
        if let Some(key) = self
            .views
            .iter()
            .find(|v| v.entity_id() == id)
            .and_then(|v| v.read(cx).launch.device.host_key.clone())
            && let Some(geometry) = self.geometry
        {
            crate::preferences::save_geometry(&key, geometry, cx);
        }
        if let Some(view) = self.take(id, w, cx) {
            view.update(cx, |view, _| {
                view.updates = None;
                view.close_media(w);
            });
        }
    }

    // Resolve both windows before modifying either. If a window closed
    // during the async open, the original tab is never lost or duplicated.
    fn transfer(from: Group, to: Group, tab: strip::Transfer, index: usize, cx: &mut App) -> bool {
        let id = tab.id;
        if from.window == to.window {
            return false;
        }
        let (Some(source), Some(target)) = (from.tabs.upgrade(), to.tabs.upgrade()) else {
            return false;
        };
        to.window
            .update(cx, |_, dest, cx| {
                from.window
                    .update(cx, |_, old, cx| {
                        let Some(view) = source.update(cx, |tabs, cx| tabs.take(id, old, cx))
                        else {
                            return false;
                        };
                        view.update(cx, |view, cx| view.reparent(to.tabs, old, dest, cx));
                        target.update(cx, |tabs, cx| {
                            tabs.views.insert(index.min(tabs.views.len()), view);
                            tabs.refresh_devices(cx);
                            tabs.select(id, dest, cx);
                            tabs.arrival = tab.arrive(dest);
                        });
                        dest.activate_window();
                        true
                    })
                    .unwrap_or(false)
            })
            .unwrap_or(false)
    }

    fn move_tab(
        &mut self,
        id: EntityId,
        target: Option<(Group, usize)>,
        position: Point<Pixels>,
        w: &Window,
        cx: &mut Context<Self>,
    ) {
        let from = Group {
            window: w.window_handle(),
            tabs: cx.weak_entity(),
        };
        let tab = self.strip.transfer(id, w.bounds().origin + position);
        if let Some((target, index)) = target {
            cx.defer(move |cx| {
                Self::transfer(from, target, tab, index, cx);
            });
            return;
        }
        if self.views.len() <= 1 {
            return;
        }
        let mut options = window("Airhand", 1120., 720., cx);
        let cursor = w.bounds().origin + position;
        if let Some(display) = cx
            .displays()
            .into_iter()
            .find(|d| d.bounds().contains(&cursor))
            .or_else(|| w.display(cx))
        {
            let area = display.visible_bounds();
            let at = cursor - point(px(180.), px(16.));
            let size = size(
                px(1120.).min(area.size.width),
                px(720.).min(area.size.height),
            );
            let origin = point(
                at.x.min(area.right() - size.width).max(area.left()),
                at.y.min(area.bottom() - size.height).max(area.top()),
            );
            options.display_id = Some(display.id());
            options.window_bounds = Some(WindowBounds::Windowed(Bounds::new(origin, size)));
        }
        // Do not briefly slide the tab back into its old slot while the OS
        // is creating the new window. A failed open restores it in place.
        self.strip.departing = Some(id);
        cx.notify();
        let task = Self::open(options, cx);
        cx.spawn(async move |this, cx| {
            let opened = task.await;
            cx.update(|cx| {
                let _ = this.update(cx, |tabs, cx| {
                    tabs.strip.departing = None;
                    cx.notify();
                });
                match opened {
                    Ok(to) => {
                        let window = to.window;
                        if !Self::transfer(from, to, tab, 0, cx) {
                            let _ = window.update(cx, |_, w, _| w.remove_window());
                        }
                    }
                    Err(e) => tracing::warn!("cannot detach session tab: {e:#}"),
                }
            });
        })
        .detach();
    }
}

impl Render for Tabs {
    fn render(&mut self, w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut root = column()
            .relative()
            .size_full()
            .overflow_hidden()
            .capture_key_down(cx.listener(|tabs, event: &KeyDownEvent, w, cx| {
                if tabs.strip.dragging() && matches!(event.keystroke.key.as_str(), "escape" | "esc")
                {
                    tabs.cancel_drag(w, cx);
                    cx.stop_propagation();
                }
            }));
        if let Some(overview) = &self.overview {
            root = root.child(overview.clone());
        } else if let Some(view) = self.current() {
            root = root.child(view.clone());
        }
        if let Some(arrival) = self.arrival_overlay(w, cx) {
            root = root.child(arrival);
        }
        if !w.is_fullscreen() {
            let bar = column()
                .absolute()
                .top_0()
                .left_0()
                .w_full()
                .child(self.tab_bar(w, cx));
            // Keep title-bar hit tests above the panned native video plane.
            root = root.child(deferred(bar).with_priority(1));
            if let Some(ghost) = self.drag_overlay(w, cx) {
                root = root.child(ghost);
            }
        }
        root
    }
}
