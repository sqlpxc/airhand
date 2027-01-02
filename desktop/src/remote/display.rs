//! The host advertises single-display settings and explicit desktop layouts
//! separately. Neither changes the local zoom or the encoder resolution.
use super::*;
use airhand_profile::Device;
use airhand_proto::handshake::{ExtensionPosition as Position, ExtensionResolution as Size};
use airhand_proto::session::{
    VirtualDisplaySettings as Settings, VirtualDisplayState as State, VirtualDisplayStatus,
    VirtualLayoutStatus, VirtualMonitor, valid_virtual_layout,
};
use gpui_kit::component::{ActiveTheme, Disableable};
use tools::{line, toggle};

const DEFAULT_SIZE: Size = Size {
    width: 1920,
    height: 1080,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Primary,
    Local,
    Custom,
    Extension,
}

fn presets(screen: Size, landscape: bool) -> impl Iterator<Item = Size> {
    [1_f64, 0.75, 2. / 3., 0.5]
        .into_iter()
        .filter_map(move |k| {
            let size = Size {
                width: (screen.width as f64 * k).round() as u32,
                height: (screen.height as f64 * k).round() as u32,
            };
            size.valid().then(|| launch::oriented(size, landscape))
        })
}

fn settings(
    source: Source,
    custom: Option<Size>,
    screen: Option<Size>,
    scale: u16,
) -> Option<Settings> {
    let size = match source {
        Source::Primary | Source::Extension => Size {
            width: 0,
            height: 0,
        },
        Source::Local => screen.filter(|s| s.valid())?,
        Source::Custom => custom.filter(|s| s.valid())?,
    };
    let value = Settings {
        width: size.width,
        height: size.height,
        scale,
        follow: source == Source::Local,
    };
    value.valid().then_some(value)
}

fn position_label(position: Position) -> &'static str {
    match position {
        Position::Left => tr("左", "Left"),
        Position::Right => tr("右", "Right"),
        Position::Above => tr("上", "Above"),
        Position::Below => tr("下", "Below"),
    }
}

fn hint(state: State, layout: bool) -> &'static str {
    match state {
        State::Prepared | State::Ready if layout => tr(
            "依次接在桌面外侧，无物理屏时首块为主屏。可切换或同时查看。",
            "Added at the outer edge in order. Without a physical display, the first is primary.",
        ),
        State::Prepared => tr(
            "用于物理屏隔离或无屏补屏，不改变物理屏或隐私屏保。",
            "For display isolation or headless use. Physical displays are unchanged.",
        ),
        State::Ready => tr(
            "更改可能让画面短暂停顿。",
            "Changes may briefly pause video.",
        ),
        State::Applying => tr("正在调整虚拟屏…", "Adjusting virtual displays…"),
        State::Deferred if layout => tr(
            "退出隔离后生效，届时物理屏将恢复显示。",
            "Applies when isolation ends and physical displays become visible again.",
        ),
        State::Deferred => tr(
            "本次连接中下次开启物理屏隔离时生效。",
            "Applies next time you enable isolation in this session.",
        ),
        State::Failed if layout => tr(
            "布局应用失败，请减少屏幕数量或降低分辨率。",
            "Layout failed. Try fewer displays or a lower resolution.",
        ),
        State::Failed => tr(
            "分辨率应用失败，请尝试其他尺寸。",
            "Resolution failed. Try another size.",
        ),
        State::ScaleFailed => tr(
            "Windows 未能应用缩放，请尝试推荐值。",
            "Windows could not apply this scale. Try Recommended.",
        ),
        State::Shared => tr(
            "多台控制端共用时不能更改虚拟屏。",
            "Cannot change a shared virtual display.",
        ),
        State::Unknown(_) => tr("虚拟屏暂不可用。", "Virtual display unavailable."),
    }
}

struct Draft {
    width: Entity<InputState>,
    height: Entity<InputState>,
    scale: u16,
    position: Position,
}

impl Draft {
    fn new(
        size: Size,
        scale: u16,
        position: Position,
        w: &mut Window,
        cx: &mut Context<Remote>,
    ) -> Self {
        let mut input = |label: &'static str, n: u32| {
            let field = cx.new(|cx| {
                InputState::new(w, cx)
                    .placeholder(label)
                    .default_value(n.to_string())
                    .validate(|s, _| s.len() <= 4 && s.bytes().all(|b| b.is_ascii_digit()))
            });
            cx.subscribe_in(&field, w, |this, _, event: &FieldEvent, w, cx| {
                let Some(editor) = &mut this.display.editor else {
                    return;
                };
                match event {
                    FieldEvent::Change => {
                        editor.error = None;
                        editor.confirm = None;
                        cx.notify();
                    }
                    FieldEvent::PressEnter { .. } if editor.confirm.is_none() => {
                        if let Some(sid) = this.sid() {
                            this.display_edit(sid, Edit::Apply, w, cx);
                        }
                    }
                    _ => {}
                }
            })
            .detach();
            field
        };
        Self {
            width: input(tr("宽", "Width"), size.width),
            height: input(tr("高", "Height"), size.height),
            scale,
            position,
        }
    }

    fn size(&self, cx: &App) -> Option<Size> {
        launch::custom_size(&self.width.read(cx).value(), &self.height.read(cx).value())
    }
}

struct Editor {
    source: Source,
    single: Draft,
    monitors: Vec<Draft>,
    selected: usize,
    confirm: Option<Vec<VirtualMonitor>>,
    error: Option<&'static str>,
}

impl Editor {
    fn manual(&self) -> bool {
        !self.monitors.is_empty()
    }

    fn current(&self) -> &Draft {
        self.monitors.get(self.selected).unwrap_or(&self.single)
    }

    fn custom(&self) -> bool {
        self.manual() || self.source == Source::Custom
    }

    fn request(&self, screen: Option<Size>, cx: &App) -> Result<Request, usize> {
        if !self.manual() {
            let s = settings(self.source, self.single.size(cx), screen, self.single.scale);
            return s.map(Request::Single).ok_or(0);
        }
        let mut monitors = Vec::new();
        for (i, draft) in self.monitors.iter().enumerate() {
            monitors.push(VirtualMonitor {
                settings: settings(Source::Custom, draft.size(cx), None, draft.scale).ok_or(i)?,
                position: draft.position,
            });
        }
        Ok(Request::Layout(monitors))
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Request {
    Single(Settings),
    Layout(Vec<VirtualMonitor>),
}

fn accepted(state: State) -> bool {
    // Prepared and Deferred both acknowledge a stored request even though
    // the driver cannot change the active outputs yet.
    matches!(state, State::Prepared | State::Ready | State::Deferred)
}

impl Request {
    fn layout(&self) -> bool {
        matches!(self, Self::Layout(_))
    }

    fn reported(&self, d: &Controls) -> Option<State> {
        match self {
            Self::Single(settings) => d
                .status
                .filter(|s| s.settings == *settings)
                .map(|s| s.state),
            Self::Layout(monitors) => {
                let status = d.layout.as_ref().filter(|s| s.monitors == *monitors)?;
                if accepted(status.state) && status.actual.iter().any(|a| !accepted(a.state)) {
                    return Some(State::Failed);
                }
                Some(status.state)
            }
        }
    }

    fn remember(self, target: &mut Device) -> bool {
        match self {
            Self::Single(s) => {
                let value = (s != Settings::default()).then_some(s);
                if target.virtual_display == value {
                    return false;
                }
                target.virtual_display = value;
            }
            Self::Layout(list) => {
                if target.virtual_layout == list {
                    return false;
                }
                target.virtual_layout = list;
            }
        }
        true
    }
}

struct Pending {
    request: Request,
    // Only an explicit desktop Apply (not restore, follow or extension)
    // can change this device's saved preferences.
    save_for: Option<u32>,
}

fn same_target(target: &Device, code: &str, key: &str) -> bool {
    !key.is_empty() && target.host_key.as_deref() == Some(key) && target.matches_session_code(code)
}

#[derive(Clone, Copy)]
enum Edit {
    Source(Source),
    Scale(u16),
    Position(Position),
    Size(Size),
    Add,
    Remove,
    Select(usize),
    Cancel,
    Clear,
    Apply,
    Confirm,
    Back,
}

#[derive(Default)]
pub(super) struct Controls {
    status: Option<VirtualDisplayStatus>,
    layout: Option<VirtualLayoutStatus>,
    editor: Option<Editor>,
    pending: Option<Pending>,
    restored_layout: bool,
    restored_display: bool,
    screen: Option<Size>,
    follow: Option<Settings>,
    active: bool,
    observers: Vec<Subscription>,
}

impl Controls {
    pub(super) fn editing(&self) -> bool {
        self.editor.is_some()
    }

    pub(super) fn close(&mut self) {
        self.editor = None;
    }

    fn monitors(&self) -> &[VirtualMonitor] {
        self.layout.as_ref().map_or(&[], |layout| &layout.monitors)
    }

    fn replacing(layout: Option<&VirtualLayoutStatus>, list: &[VirtualMonitor]) -> bool {
        layout.is_some_and(|s| !s.monitors.is_empty() && s.monitors != list)
    }

    fn follow_update(&self) -> Option<Settings> {
        let last = self.follow?;
        let status = self.status?;
        if !self.active || status.settings != last || !accepted(status.state) {
            return None;
        }
        let next = settings(Source::Local, None, self.screen, last.scale)?;
        (next != last && self.allows(ConnectionMode::Control, &Request::Single(next)))
            .then_some(next)
    }

    fn restore(&mut self, target: &Device) -> Option<Request> {
        // Drivers without layout support advertise only a single display.
        // Never clear a host layout merely because the
        // local profile has no layout, or chase changes in actual pixels.
        let layout = &target.virtual_layout;
        if !self.restored_layout
            && self.layout.is_some()
            && !layout.is_empty()
            && valid_virtual_layout(layout)
        {
            if self.busy(true) {
                return None;
            }
            self.restored_layout = true;
            if self.monitors() != layout.as_slice() {
                return Some(Request::Layout(layout.clone()));
            }
        }
        let current = self.status?.settings;
        if !self.monitors().is_empty() || self.busy(false) {
            return None;
        }
        if !self.restored_display {
            let mut s = target
                .virtual_display
                .filter(|s| s.valid() && *s != Settings::default())?;
            if s.follow {
                if !self.active {
                    return None;
                }
                s = settings(Source::Local, None, self.screen, s.scale)?;
            }
            self.restored_display = true;
            if current != s {
                return Some(Request::Single(s));
            }
            self.follow = s.follow.then_some(s);
        }
        self.follow_update().map(Request::Single)
    }

    fn acknowledge(&mut self, layout: bool) -> Option<(u32, Request)> {
        let pending = self.pending.as_ref()?;
        if pending.request.layout() != layout {
            return None;
        }
        let state = pending.request.reported(self);
        if state == Some(State::Applying) {
            return None;
        }
        let pending = self.pending.take()?;
        if !state.is_some_and(accepted) || self.state(layout) == State::Shared {
            return None;
        }
        let sid = pending.save_for?;
        if matches!(&pending.request, Request::Layout(list) if list.is_empty()) {
            self.restored_display = false;
            self.follow = None;
        }
        Some((sid, pending.request))
    }

    fn state(&self, manual: bool) -> State {
        let single = self.status.map(|s| s.state);
        let layout = self.layout.as_ref().map(|s| s.state);
        for state in [State::Shared, State::Applying] {
            if single == Some(state) || layout == Some(state) {
                return state;
            }
        }
        if self
            .pending
            .as_ref()
            .is_some_and(|p| p.request.reported(self).is_none())
        {
            return State::Applying;
        }
        if manual { layout } else { single.or(layout) }.unwrap_or(State::Unknown(0))
    }

    fn busy(&self, manual: bool) -> bool {
        matches!(
            self.state(manual),
            State::Applying | State::Shared | State::Unknown(_)
        )
    }

    fn allows(&self, mode: ConnectionMode, request: &Request) -> bool {
        match request {
            Request::Single(s) => {
                self.status.is_some()
                    && self.monitors().is_empty()
                    && !self.busy(false)
                    && s.valid()
                    && (mode == ConnectionMode::Control
                        || mode == ConnectionMode::Extend && s.width == 0)
            }
            Request::Layout(list) => {
                mode == ConnectionMode::Control
                    && self.layout.is_some()
                    && !self.busy(true)
                    && valid_virtual_layout(list)
            }
        }
    }

    fn watch_screen(&mut self, w: &mut Window, cx: &mut Context<Remote>) {
        self.active = w.is_window_active();
        self.screen = local_screen(w, cx);
        if self.observers.is_empty() {
            self.observers
                .push(cx.observe_window_display(w, Remote::display_screen_changed));
            self.observers
                .push(cx.observe_window_bounds(w, Remote::display_screen_changed));
            self.observers
                .push(cx.observe_window_activation(w, Remote::display_screen_changed));
        }
    }

    fn open(&mut self, extension: bool, w: &mut Window, cx: &mut Context<Remote>) {
        self.watch_screen(w, cx);
        let s = self.status.map(|s| s.settings).unwrap_or_default();
        let source = if extension {
            Source::Extension
        } else if s.follow {
            Source::Local
        } else if s.width > 0 {
            Source::Custom
        } else {
            Source::Primary
        };
        let requested = Size {
            width: s.width,
            height: s.height,
        };
        let size = requested
            .valid()
            .then_some(requested)
            .or_else(|| {
                self.status
                    .map(|s| Size {
                        width: s.width,
                        height: s.height,
                    })
                    .filter(|s| s.valid())
            })
            .or(self.screen.filter(|s| s.valid()))
            .unwrap_or(DEFAULT_SIZE);
        self.editor = Some(Editor {
            source,
            single: Draft::new(size, s.scale, Position::Right, w, cx),
            monitors: self
                .monitors()
                .iter()
                .map(|m| {
                    let s = m.settings;
                    Draft::new(
                        Size {
                            width: s.width,
                            height: s.height,
                        },
                        s.scale,
                        m.position,
                        w,
                        cx,
                    )
                })
                .collect(),
            selected: 0,
            error: None,
            confirm: None,
        });
    }
}

impl Remote {
    pub(super) fn tab_display_changed(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if !self.display.observers.is_empty() {
            self.display.observers.clear();
            self.display.active = false;
        }
        if self.selected {
            self.sync_display_preferences(w, cx);
        }
    }

    pub(super) fn display_status(
        &mut self,
        status: Option<VirtualDisplayStatus>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let d = &mut self.display;
        let changed = d.status.map(|s| s.settings) != status.map(|s| s.settings);
        d.status = status;
        let expected = d
            .pending
            .as_ref()
            .is_some_and(|p| !p.request.layout() && p.request.reported(d).is_some());
        if changed && !expected && d.editor.as_ref().is_some_and(|e| !e.manual()) {
            d.close();
        }
        if status.is_none() && d.layout.is_none() {
            d.close();
        }
        self.acknowledge_display(false, cx);
        self.sync_display_preferences(w, cx);
    }

    pub(super) fn layout_status(
        &mut self,
        status: Option<VirtualLayoutStatus>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let d = &mut self.display;
        let status = status.filter(|_| self.launch.mode == ConnectionMode::Control);
        let changed = d.monitors() != status.as_ref().map_or(&[][..], |s| s.monitors.as_slice());
        // Capability withdrawal precedes the companion single-display
        // report. Do not restore or follow using the old permission.
        if status.is_none() && d.layout.is_some() {
            d.status = None;
            d.pending = None;
        }
        d.layout = status;
        let expected = d
            .pending
            .as_ref()
            .is_some_and(|p| p.request.layout() && p.request.reported(d).is_some());
        if d.layout.is_none() || changed && (!expected || d.monitors().is_empty()) {
            d.close();
        }
        if let Some(editor) = &mut d.editor {
            editor.confirm = None;
        }
        self.acknowledge_display(true, cx);
        self.sync_display_preferences(w, cx);
    }

    fn display_screen_changed(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let d = &mut self.display;
        d.active = self.selected && w.is_window_active();
        if !d.active
            && let Some(e) = &mut d.editor
        {
            e.confirm = None;
        }
        d.screen = local_screen(w, cx);
        self.sync_display_preferences(w, cx);
        cx.notify();
    }

    pub(super) fn display_available(&self, sid: u32) -> bool {
        self.sid() == Some(sid)
            && matches!(self.phase, Phase::Live)
            && !self.view_only
            && matches!(
                self.launch.mode,
                ConnectionMode::Control | ConnectionMode::Extend
            )
            && (self.display.status.is_some() || self.display.layout.is_some())
    }

    fn display_target(&self) -> Option<u32> {
        let info = &self.connection.as_ref()?.info;
        (self.launch.mode == ConnectionMode::Control
            && self.display_available(info.sid)
            && same_target(&self.launch.device, &info.code, &info.host_key))
        .then_some(info.sid)
    }

    fn acknowledge_display(&mut self, layout: bool, cx: &mut Context<Self>) {
        if let Some((sid, request)) = self.display.acknowledge(layout)
            && self.display_target() == Some(sid)
            && request.remember(&mut self.launch.device)
        {
            let device = self.launch.device.clone();
            let save = self.workspace.update(cx, |state, cx| {
                state.edit(cx, move |p| workspace::save_layout(p, &device))
            });
            cx.spawn(async move |this, cx| {
                if let Err(e) = save.await {
                    tracing::warn!("cannot save display layout: {e:#}");
                    let _ = this.update(cx, |this, cx| {
                        if this.sid() == Some(sid) {
                            this.notice = Some(
                                tr("布局已应用，但未能保存。", "Layout applied but not saved.")
                                    .into(),
                            );
                            cx.notify();
                        }
                    });
                }
            })
            .detach();
        }
    }

    fn sync_display_preferences(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some(sid) = self.display_target() else {
            return;
        };
        if self.selected
            && self.launch.device.virtual_display.is_some_and(|s| s.follow)
            && self.display.observers.is_empty()
        {
            self.display.watch_screen(w, cx);
        }
        if let Some(request) = self.display.restore(&self.launch.device) {
            self.send_display(sid, request, false, cx);
        }
    }

    fn send_display(&mut self, sid: u32, request: Request, explicit: bool, cx: &mut Context<Self>) {
        if !self.display_available(sid) || !self.display.allows(self.launch.mode, &request) {
            return;
        }
        let command = match &request {
            Request::Single(settings) => Command::VirtualDisplay {
                sid,
                settings: *settings,
            },
            Request::Layout(monitors) => Command::VirtualLayout {
                sid,
                monitors: monitors.clone(),
            },
        };
        if self.controller.service.command(command).is_err() {
            self.notice =
                Some(tr("无法发送虚拟屏设置。", "Could not send display settings.").into());
            return;
        }
        if let Request::Single(s) = &request {
            self.display.follow = s.follow.then_some(*s);
        }
        if explicit {
            self.display.restored_layout = true;
            self.display.restored_display = true;
        }
        // Host reports are change-only. An existing successful report for
        // this exact request also counts when the user explicitly applies it.
        let acknowledged = request.reported(&self.display).is_some_and(accepted);
        let layout = request.layout();
        self.display.pending = Some(Pending {
            request,
            save_for: (explicit && self.launch.mode == ConnectionMode::Control).then_some(sid),
        });
        if acknowledged {
            self.acknowledge_display(layout, cx);
        }
    }

    pub(super) fn display_button(&self, sid: u32, cx: &mut Context<Self>) -> Option<Button> {
        if !self.display_available(sid) {
            return None;
        }
        Some(
            tools::link(
                cx,
                "virtual-display",
                "monitor-cog",
                tr("虚拟屏", "Virtual display"),
                self.display.editor.is_some(),
            )
            .on_click(cx.listener(move |this, _, w, cx| {
                if !this.display_available(sid) || !w.is_window_active() {
                    return;
                }
                if this.display.editor.is_some() {
                    this.display.close();
                } else {
                    this.release();
                    this.dock.panel = Some(Panel::More);
                    this.display
                        .open(this.launch.mode == ConnectionMode::Extend, w, cx);
                }
                w.focus(&this.focus, cx);
                cx.notify();
            })),
        )
    }

    fn display_edit(&mut self, sid: u32, edit: Edit, w: &mut Window, cx: &mut Context<Self>) {
        if !w.is_window_active()
            || self.dock.panel != Some(Panel::More)
            || !self.display_available(sid)
        {
            return;
        }
        let d = &self.display;
        let Some(editor) = &d.editor else { return };
        if d.busy(editor.manual()) && !matches!(edit, Edit::Select(_) | Edit::Back) {
            return;
        }
        let active = !d.monitors().is_empty();
        let d = &mut self.display;
        let Some(e) = &mut d.editor else { return };
        e.error = None;
        let confirmation = e.confirm.take();
        w.focus(&self.focus, cx);
        cx.notify();
        match edit {
            Edit::Source(source) if !e.manual() && e.source != Source::Extension => {
                e.source = source
            }
            Edit::Add if d.layout.is_some() && e.monitors.len() < MAX_STREAMS as usize => {
                let (size, scale) = if e.manual() {
                    (DEFAULT_SIZE, 0)
                } else {
                    (e.single.size(cx).unwrap_or(DEFAULT_SIZE), e.single.scale)
                };
                e.selected = e.monitors.len();
                e.monitors
                    .push(Draft::new(size, scale, Position::Right, w, cx));
            }
            Edit::Select(i) if i < e.monitors.len() => e.selected = i,
            Edit::Remove if e.monitors.len() > 1 => {
                e.monitors.remove(e.selected);
                e.selected = e.selected.min(e.monitors.len() - 1);
            }
            Edit::Cancel if !active => {
                e.monitors.clear();
                e.selected = 0;
            }
            Edit::Position(p) if e.manual() => e.monitors[e.selected].position = p,
            Edit::Scale(scale) => {
                e.monitors
                    .get_mut(e.selected)
                    .unwrap_or(&mut e.single)
                    .scale = scale
            }
            Edit::Size(size) if e.custom() => {
                let draft = e.current();
                draft
                    .width
                    .update(cx, |v, cx| v.set_value(size.width.to_string(), w, cx));
                draft
                    .height
                    .update(cx, |v, cx| v.set_value(size.height.to_string(), w, cx));
            }
            Edit::Clear if active => e.confirm = Some(Vec::new()),
            Edit::Confirm if active => {
                if let Some(list) = confirmation {
                    if list.is_empty() {
                        d.close();
                    }
                    self.send_display(sid, Request::Layout(list), true, cx);
                }
            }
            Edit::Apply => {
                d.screen = local_screen(w, cx);
                let request = match e.request(d.screen, cx) {
                    Err(index) => {
                        e.selected = index;
                        e.error = Some(tr(
                            "宽高须为 320–8192 的整数，总像素不超过 8192 × 4320。",
                            "Use 320–8192 whole pixels per side, at most 8192 × 4320 pixels.",
                        ));
                        if e.custom() {
                            cx.focus_view(&e.current().width, w);
                        }
                        return;
                    }
                    Ok(Request::Layout(list)) if !valid_virtual_layout(&list) => {
                        e.error = Some(tr(
                            "所有虚拟屏总像素不能超过 8192 × 4320。",
                            "All virtual displays together must fit within 8192 × 4320 pixels.",
                        ));
                        return;
                    }
                    Ok(Request::Layout(list)) if Controls::replacing(d.layout.as_ref(), &list) => {
                        e.confirm = Some(list);
                        return;
                    }
                    Ok(request) => request,
                };
                self.send_display(sid, request, true, cx);
            }
            _ => {}
        }
    }

    pub(super) fn display_panel(&self, sid: u32, cx: &mut Context<Self>) -> Div {
        let d = &self.display;
        let mut panel = column().flex_none().w_full().gap(px(8.));
        let Some(e) = &d.editor else { return panel };
        let manual = e.manual();
        let draft = e.current();
        let busy = d.busy(manual);
        let edit = |button: Button, action: Edit| {
            button
                .disabled(busy && !matches!(action, Edit::Select(_) | Edit::Back))
                .on_click(cx.listener(move |this, _, w, cx| this.display_edit(sid, action, w, cx)))
        };
        if let Some(layout) = &d.layout {
            let mut tabs = line();
            for (i, m) in e.monitors.iter().enumerate() {
                let title = format!(
                    "#{} {} · {}×{}",
                    i + 1,
                    position_label(m.position),
                    m.width.read(cx).value(),
                    m.height.read(cx).value()
                );
                tabs = tabs.child(edit(
                    toggle(cx, ("virtual-tab", i), title, e.selected == i).max_w(px(176.)),
                    Edit::Select(i),
                ));
            }
            if e.monitors.len() < MAX_STREAMS as usize {
                tabs = tabs.child(edit(
                    toggle(cx, "vd-add", tr("添加虚拟屏", "Add display"), false)
                        .icon(icon("plus", 14.))
                        .text_color(shade(BLUE)),
                    Edit::Add,
                ));
            }
            if e.monitors.len() > 1 {
                tabs = tabs.child(edit(
                    toggle(cx, "vd-remove", tr("移除所选", "Remove selected"), false),
                    Edit::Remove,
                ));
            }
            if manual && layout.monitors.is_empty() {
                tabs = tabs.child(edit(
                    toggle(cx, "vd-cancel", tr("取消", "Cancel"), false),
                    Edit::Cancel,
                ));
            }
            panel = panel.child(tabs).child(tools::divider());
        }
        let enabled = manual || d.status.is_some();
        if enabled && e.source != Source::Extension {
            let mut size = line();
            if manual {
                size = size.child(tools::section_label(tr("位置", "Position")));
                for p in [
                    Position::Left,
                    Position::Right,
                    Position::Above,
                    Position::Below,
                ] {
                    size = size.child(edit(
                        toggle(
                            cx,
                            ("vd-position", p as usize),
                            position_label(p),
                            draft.position == p,
                        )
                        .flex_1(),
                        Edit::Position(p),
                    ));
                }
            } else {
                size = size.child(tools::section_label(tr("分辨率", "Resolution")));
                for (id, source, title) in [
                    ("vd-host", Source::Primary, tr("对方主屏", "Host primary")),
                    ("vd-local", Source::Local, tr("跟随本机", "Follow screen")),
                    ("vd-custom", Source::Custom, tr("自定义", "Custom")),
                ] {
                    size = size.child(edit(
                        toggle(cx, id, title, e.source == source),
                        Edit::Source(source),
                    ));
                }
                if e.source == Source::Local
                    && let Some(s) = d.screen
                {
                    size = size.child(tools::caption(format!("{} × {} px", s.width, s.height)));
                }
            }
            panel = panel.child(size);
            if e.custom() {
                let current = draft.size(cx);
                let mut fields = row()
                    .w_full()
                    .flex_none()
                    .child(tools::section_label(tr("宽", "Width")))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .child(Input::new(&draft.width).disabled(busy)),
                    )
                    .child(tools::section_label(tr("高", "Height")))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .child(Input::new(&draft.height).disabled(busy)),
                    );
                if let Some(size) = current
                    && size.width != size.height
                {
                    fields = fields.child(edit(
                        toggle(cx, "vd-swap", tr("交换宽高", "Swap axes"), false)
                            .icon(icon("arrow-left-right", 14.)),
                        Edit::Size(launch::oriented(size, size.width < size.height)),
                    ));
                }
                panel = panel.child(fields);
                if let Some(s) = d.screen {
                    let mut sizes = tools::grid(4).gap(px(3.));
                    for (i, size) in
                        presets(s, current.is_none_or(|s| s.width >= s.height)).enumerate()
                    {
                        sizes = sizes.child(edit(
                            toggle(
                                cx,
                                ("vd-preset", i),
                                format!("{}×{}", size.width, size.height),
                                Some(size) == current,
                            )
                            .w_full()
                            .min_w_0()
                            .px_0(),
                            Edit::Size(size),
                        ));
                    }
                    panel = panel.child(sizes);
                }
            }
        }
        if enabled {
            let mut scale = line().child(tools::section_label(tr("Windows 缩放", "Windows scale")));
            for (n, label) in [
                (0u16, tr("对方主屏", "Host primary")),
                (1, tr("推荐", "Recommended")),
            ] {
                scale = scale.child(edit(
                    toggle(cx, ("vd-scale", n as usize), label, n == draft.scale),
                    Edit::Scale(n),
                ));
            }
            let mut levels = tools::grid(5);
            for n in [100u16, 125, 150, 175, 200] {
                levels = levels.child(edit(
                    toggle(
                        cx,
                        ("vd-scale", n as usize),
                        format!("{n}%"),
                        n == draft.scale,
                    )
                    .w_full()
                    .px_0(),
                    Edit::Scale(n),
                ));
            }
            panel = panel.child(scale).child(levels);
            let actual = if manual {
                d.layout
                    .as_ref()
                    .and_then(|s| s.actual.get(e.selected))
                    .copied()
            } else {
                d.status
            };
            if let Some(a) = actual.filter(|s| s.width > 0) {
                let mut text = format!("{} {}×{}", tr("实际", "Actual"), a.width, a.height);
                if a.scale > 0 {
                    text.push_str(&format!(" · {}%", a.scale));
                }
                panel = panel.child(tools::caption(text));
            }
        }
        let primary = |id: &'static str, title: &'static str| {
            Button::new(id)
                .compact()
                .primary()
                .label(title)
                .rounded(px(8.))
                .h(px(30.))
        };
        if let Some(list) = &e.confirm {
            return panel.child(tools::divider()).child(
                line()
                    .justify_end()
                    .child(tools::caption(if list.is_empty() {
                        tr(
                            "移除全部虚拟屏并恢复自动补屏？",
                            "Remove all virtual displays and restore automatic mode?",
                        )
                    } else {
                        tr(
                            "替换当前虚拟屏布局？画面可能短暂停顿。",
                            "Replace the current layout? Video may pause briefly.",
                        )
                    }))
                    .child(edit(
                        toggle(cx, "vd-back", tr("取消", "Cancel"), false),
                        Edit::Back,
                    ))
                    .child(edit(
                        primary("vd-confirm", tr("确认", "Confirm")),
                        Edit::Confirm,
                    )),
            );
        }
        let state = d.state(manual);
        let text = e
            .error
            .unwrap_or_else(|| hint(state, manual || d.status.is_none()));
        let mut footer = line().justify_end().child(tools::caption(text).when(
            e.error.is_some() || matches!(state, State::Failed | State::ScaleFailed),
            |n| n.text_color(cx.theme().danger),
        ));
        if manual && !d.monitors().is_empty() {
            footer = footer.child(edit(
                toggle(
                    cx,
                    "vd-clear",
                    tr("移除全部并恢复自动", "Remove all & use auto"),
                    false,
                ),
                Edit::Clear,
            ));
        }
        if enabled {
            let title = if manual {
                tr("应用布局", "Apply layout")
            } else {
                tr("应用到虚拟屏", "Apply")
            };
            footer = footer.child(edit(primary("vd-apply", title), Edit::Apply));
        }
        panel.child(footer)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ConnectionMode, Controls, DEFAULT_SIZE, Device, MAX_STREAMS, Pending, Position, Request,
        Settings, Size, Source, State, VirtualDisplayStatus, VirtualLayoutStatus, VirtualMonitor,
        presets, same_target, settings,
    };

    fn status(settings: Settings) -> VirtualDisplayStatus {
        VirtualDisplayStatus {
            settings,
            state: State::Ready,
            width: 1280,
            height: 720,
            scale: 100,
        }
    }

    fn monitor(size: Size) -> VirtualMonitor {
        VirtualMonitor {
            settings: settings(Source::Custom, Some(size), None, 125).unwrap(),
            position: Position::Right,
        }
    }

    fn available() -> Controls {
        Controls {
            status: Some(status(Settings::default())),
            layout: Some(VirtualLayoutStatus {
                state: State::Prepared,
                monitors: vec![],
                actual: vec![],
            }),
            ..Default::default()
        }
    }

    #[test]
    fn extension_only_changes_scale_and_custom_never_falls_back_to_auto() {
        let full = Some(DEFAULT_SIZE);
        let scale_only = Settings {
            scale: 150,
            ..Default::default()
        };
        for source in [Source::Primary, Source::Extension] {
            assert_eq!(settings(source, full, full, 150), Some(scale_only));
        }
        assert!(settings(Source::Custom, None, full, 125).is_none());
        assert!(settings(Source::Local, full, None, 125).is_none());
        assert!(settings(Source::Custom, full, None, 110).is_none());
        assert!(
            settings(
                Source::Custom,
                Some(Size {
                    width: 0,
                    height: 0
                }),
                full,
                0
            )
            .is_none()
        );
        let d = available();
        assert!(d.allows(ConnectionMode::Extend, &Request::Single(scale_only)));
        let custom = Request::Single(monitor(DEFAULT_SIZE).settings);
        assert!(d.allows(ConnectionMode::Control, &custom));
        for mode in [
            ConnectionMode::Watch,
            ConnectionMode::Terminal,
            ConnectionMode::Application,
            ConnectionMode::Extend,
        ] {
            assert!(!d.allows(mode, &custom));
            assert!(!d.allows(mode, &Request::Layout(vec![])));
        }
    }

    #[test]
    fn layout_requires_an_exclusive_capability_and_one_shared_pixel_budget() {
        let mut d = available();
        assert!(!d.editing());
        let four = Request::Layout(vec![monitor(DEFAULT_SIZE); MAX_STREAMS as usize]);
        assert!(d.allows(ConnectionMode::Control, &four));
        assert!(!d.allows(
            ConnectionMode::Control,
            &Request::Layout(vec![monitor(DEFAULT_SIZE); MAX_STREAMS as usize + 1])
        ));
        let max = monitor(Size {
            width: 8192,
            height: 4320,
        });
        assert!(!d.allows(
            ConnectionMode::Control,
            &Request::Layout(vec![max, monitor(DEFAULT_SIZE)])
        ));
        let single = Request::Single(Settings::default());
        for state in [State::Applying, State::Shared, State::Unknown(99)] {
            d.layout.as_mut().unwrap().state = state;
            assert!(!d.allows(ConnectionMode::Control, &four));
        }
        d.layout.as_mut().unwrap().state = State::Shared;
        assert!(!d.allows(ConnectionMode::Control, &single));
        d.layout.as_mut().unwrap().state = State::Ready;
        d.layout.as_mut().unwrap().monitors = vec![max];
        assert!(!d.allows(ConnectionMode::Control, &single));
        assert!(Controls::replacing(d.layout.as_ref(), &[]));
        assert!(!Controls::replacing(d.layout.as_ref(), &[max]));
        assert!(d.allows(ConnectionMode::Control, &Request::Layout(vec![])));
        d.layout = None;
        assert!(!d.allows(ConnectionMode::Control, &four));
        assert!(d.allows(ConnectionMode::Control, &single));
        d.status = None;
        assert!(!d.allows(ConnectionMode::Control, &single));
    }

    #[test]
    fn follow_compares_confirmed_requests_not_windows_readback() {
        let mut d = available();
        let last = settings(Source::Local, None, Some(DEFAULT_SIZE), 125).unwrap();
        d.status = Some(status(last));
        d.screen = Some(DEFAULT_SIZE);
        d.active = true;
        d.follow = Some(last);
        assert_eq!(d.follow_update(), None);
        let portrait = Size {
            width: 1080,
            height: 1920,
        };
        d.screen = Some(portrait);
        d.close();
        assert_eq!(
            d.follow_update(),
            settings(Source::Local, None, Some(portrait), 125)
        );
        d.active = false;
        assert_eq!(d.follow_update(), None);
        d.active = true;
        d.pending = Some(Pending {
            request: Request::Layout(vec![monitor(DEFAULT_SIZE)]),
            save_for: None,
        });
        assert_eq!(d.follow_update(), None);
        d.pending = None;
        d.status = Some(status(Settings::default()));
        assert_eq!(d.follow_update(), None);
    }

    #[test]
    fn restore_waits_for_exclusive_access_and_does_not_retry_failed_layouts() {
        let m = monitor(DEFAULT_SIZE);
        let target = Device {
            virtual_display: Some(m.settings),
            virtual_layout: vec![m],
            ..Default::default()
        };
        let mut d = available();
        for state in [State::Shared, State::Applying] {
            d.layout.as_mut().unwrap().state = state;
            assert_eq!(d.restore(&target), None);
        }
        d.layout.as_mut().unwrap().state = State::Prepared;
        assert_eq!(d.restore(&target), Some(Request::Layout(vec![m])));
        let layout = d.layout.as_mut().unwrap();
        layout.monitors.push(m);
        layout.state = State::ScaleFailed;
        assert_eq!(d.restore(&target), None);
        assert_eq!(d.acknowledge(true), None);

        let mut single = available();
        single.layout = None;
        assert_eq!(single.restore(&target), Some(Request::Single(m.settings)));
        assert_eq!(single.restore(&target), None);
        let mut reconnected = available();
        reconnected.layout.as_mut().unwrap().monitors.push(m);
        assert_eq!(reconnected.restore(&target), None);
    }

    #[test]
    fn saved_follow_uses_current_pixels_and_never_saves_automatic_updates() {
        let mut saved = monitor(DEFAULT_SIZE).settings;
        saved.follow = true;
        let target = Device {
            virtual_display: Some(saved),
            ..Default::default()
        };
        let mut d = available();
        d.screen = Some(Size {
            width: 900,
            height: 1600,
        });
        assert_eq!(d.restore(&target), None);
        d.active = true;
        let request = d.restore(&target).unwrap();
        let next = Settings {
            width: 900,
            height: 1600,
            ..saved
        };
        assert_eq!(request, Request::Single(next));
        d.pending = Some(Pending {
            request,
            save_for: None,
        });
        d.status = Some(status(next));
        assert_eq!(d.acknowledge(false), None);
        assert!(d.pending.is_none());
        assert_eq!(d.restore(&target), None);
    }

    #[test]
    fn lan_display_changes_require_the_exact_pinned_endpoint() {
        let target = Device {
            server: airhand_link::lan::NAMESPACE.into(),
            code: "10.0.0.9:4434".into(),
            host_key: Some("test-host".into()),
            ..Default::default()
        };
        assert!(same_target(&target, "10.0.0.9:4434", "test-host"));
        assert!(!same_target(&target, "10.0.0.9:4434", "other-host"));
        assert!(!same_target(&target, "10.0.0.9:4435", "test-host"));
        assert!(!same_target(&target, "123 456", "test-host"));
    }

    #[test]
    fn only_a_matching_successful_user_request_changes_the_target() {
        let s = monitor(DEFAULT_SIZE).settings;
        let mut target = Device {
            code: "123456".into(),
            host_key: Some("test-host".into()),
            ..Default::default()
        };
        assert!(same_target(&target, "123 456", "test-host"));
        assert!(!same_target(&target, "123 457", "test-host"));
        assert!(!same_target(&target, "123 456", "other-host"));
        let mut d = available();
        let pending = || {
            Some(Pending {
                request: Request::Single(s),
                save_for: Some(7),
            })
        };
        for state in [
            State::Failed,
            State::ScaleFailed,
            State::Shared,
            State::Unknown(99),
        ] {
            d.pending = pending();
            d.status = Some(VirtualDisplayStatus { state, ..status(s) });
            assert_eq!(d.acknowledge(false), None);
            assert!(d.pending.is_none());
        }
        for missing in [None, Some(status(Settings::default()))] {
            d.pending = pending();
            d.status = missing;
            assert_eq!(d.acknowledge(false), None);
            assert!(d.pending.is_none());
        }
        d.pending = pending();
        d.status = Some(VirtualDisplayStatus {
            state: State::Applying,
            ..status(s)
        });
        assert_eq!(d.acknowledge(false), None);
        assert_eq!(d.acknowledge(true), None);
        d.status = Some(status(s));
        let (sid, request) = d.acknowledge(false).unwrap();
        assert_eq!(sid, 7);
        assert!(request.remember(&mut target));
        assert_eq!(target.virtual_display, Some(s));
        assert_eq!(d.acknowledge(false), None);
        assert!(Request::Single(Settings::default()).remember(&mut target));
        assert!(target.virtual_display.is_none());
        assert!(same_target(&target, "123 456", "test-host"));
    }

    #[test]
    fn clearing_layout_preserves_and_restores_the_saved_single_display() {
        let m = monitor(DEFAULT_SIZE);
        let mut target = Device {
            virtual_display: Some(m.settings),
            ..Default::default()
        };
        let mut d = available();
        d.restored_display = true;
        d.restored_layout = true;
        let apply = || {
            Some(Pending {
                request: Request::Layout(vec![m]),
                save_for: Some(8),
            })
        };
        d.layout = Some(VirtualLayoutStatus {
            state: State::Ready,
            monitors: vec![m],
            actual: vec![VirtualDisplayStatus {
                state: State::ScaleFailed,
                ..status(m.settings)
            }],
        });
        d.pending = apply();
        assert_eq!(d.acknowledge(true), None);
        d.pending = apply();
        d.layout.as_mut().unwrap().actual[0].state = State::Ready;
        let (_, layout) = d.acknowledge(true).unwrap();
        assert!(layout.remember(&mut target));
        assert_eq!(target.virtual_layout, [m]);
        d.layout = Some(VirtualLayoutStatus {
            state: State::Deferred,
            monitors: vec![],
            actual: vec![],
        });
        d.pending = Some(Pending {
            request: Request::Layout(vec![]),
            save_for: Some(8),
        });
        let (_, clear) = d.acknowledge(true).unwrap();
        assert!(clear.remember(&mut target));
        assert!(target.virtual_layout.is_empty());
        assert_eq!(d.restore(&target), Some(Request::Single(m.settings)));
    }

    #[test]
    fn presets_preserve_orientation_and_skip_unsupported_sizes() {
        let sizes = presets(DEFAULT_SIZE, false).collect::<Vec<_>>();
        assert_eq!(sizes.len(), 4);
        assert_eq!(
            sizes[2],
            Size {
                width: 720,
                height: 1280
            }
        );
        assert_eq!(
            presets(
                Size {
                    width: 320,
                    height: 480
                },
                true
            )
            .count(),
            1
        );
    }
}
