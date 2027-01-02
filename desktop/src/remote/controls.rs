//! Local input policy is stricter than the transport: an authenticated host
//! report, live target and a decoded picture are all required before input.
use super::*;
use airhand_proto::handshake::ExtensionPosition;
use gpui_kit::component::Disableable;
use tools::{line, toggle};

pub(super) struct Extension {
    pub state: ExtensionState,
    pub landscape: Option<bool>,
    pub shared: bool,
    pub position: Option<ExtensionPosition>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    #[default]
    Unreported,
    Locked,
    Ready,
    Confirming,
    ToWatch,
    ToControl,
}

#[derive(Default)]
pub(super) struct Access {
    state: State,
    timeout: Option<Task<()>>,
    // A grant to leave view-only belongs to this connection, not the next one.
    watch_on_reconnect: bool,
}

impl Access {
    pub(super) fn reset(&mut self, mode: &mut ConnectionMode) {
        self.timeout = None;
        self.state = State::Unreported;
        self.watch_on_reconnect |= *mode == ConnectionMode::Watch;
        if self.watch_on_reconnect {
            *mode = ConnectionMode::Watch;
        }
    }

    pub(super) fn confirming(&self) -> bool {
        self.state == State::Confirming
    }

    pub(super) fn cancel_confirmation(&mut self) {
        if self.confirming() {
            self.state = State::Ready;
        }
    }

    pub(super) fn pending(&self) -> bool {
        matches!(self.state, State::ToWatch | State::ToControl)
    }

    pub(super) fn control_ready(&self, mode: ConnectionMode) -> bool {
        self.state == State::Ready && mode == ConnectionMode::Control
    }

    pub(super) fn desktop_control(&self, mode: ConnectionMode, platform: Option<Platform>) -> bool {
        self.control_ready(mode) && desktop_platform(platform)
    }

    pub(super) fn reusable(&self, mode: ConnectionMode, view_only: bool) -> bool {
        match mode {
            ConnectionMode::Control | ConnectionMode::Watch => {
                view_only == (mode == ConnectionMode::Watch)
                    && !self.confirming()
                    && !self.pending()
            }
            ConnectionMode::Extend => !view_only,
            ConnectionMode::Terminal | ConnectionMode::Application => false,
        }
    }

    fn begin(&mut self, mode: ConnectionMode, confirmed: bool) -> Option<bool> {
        self.state = match (self.state, mode, confirmed) {
            (State::Ready, ConnectionMode::Control, false) => State::ToWatch,
            (State::Ready, ConnectionMode::Watch, false) => State::Confirming,
            (State::Confirming, ConnectionMode::Watch, true) => State::ToControl,
            _ => return None,
        };
        self.pending().then_some(self.state == State::ToWatch)
    }

    fn enter_watch(&mut self, mode: &mut ConnectionMode) {
        if *mode == ConnectionMode::Control {
            *mode = ConnectionMode::Watch;
            self.watch_on_reconnect = true;
        }
    }

    // A host may revoke at any time. An unlock is NOT a grant. Only a reply
    // to an explicit, successfully queued request may promote this viewer.
    fn report(&mut self, viewing: bool, on: bool, locked: bool) -> bool {
        self.timeout = None;
        let watch = locked || on || (viewing && self.state != State::ToControl);
        self.state = if locked { State::Locked } else { State::Ready };
        watch
    }

    fn failed(&mut self) {
        self.timeout = None;
        self.state = State::Unreported;
    }
}

pub(super) fn input_allowed(
    mode: ConnectionMode,
    platform: Option<Platform>,
    view_only: bool,
    app: Option<ApplicationState>,
    extension: Option<ExtensionState>,
) -> bool {
    if view_only || matches!(platform, None | Some(Platform::Ios)) {
        return false;
    }
    match mode {
        ConnectionMode::Watch | ConnectionMode::Terminal => false,
        ConnectionMode::Application => matches!(
            app,
            Some(ApplicationState::Active | ApplicationState::Inactive)
        ),
        ConnectionMode::Extend => extension == Some(ExtensionState::On),
        ConnectionMode::Control => true,
    }
}

fn desktop_platform(platform: Option<Platform>) -> bool {
    matches!(
        platform,
        Some(Platform::Mac | Platform::Windows | Platform::Linux)
    )
}

pub(super) fn sync_caps(mode: ConnectionMode, platform: Option<Platform>) -> bool {
    platform == Some(Platform::Windows)
        && matches!(mode, ConnectionMode::Control | ConnectionMode::Extend)
}

pub(super) fn focused(focus: &FocusHandle, w: &Window) -> bool {
    w.is_window_active() && w.is_visible() && focus.is_focused(w)
}

pub(super) fn capture_hint(
    keyboard: &Keyboard,
    mouse: Option<&mouse::Mouse>,
    w: &Window,
) -> Option<Div> {
    let progress = keyboard.release_progress();
    let text = if progress.is_some() {
        w.request_animation_frame();
        match (
            keyboard.locked(),
            mouse.is_some_and(mouse::Mouse::capturing),
        ) {
            (true, true) => tr(
                "长按 Ctrl+Alt+Shift 释放键盘和鼠标",
                "Hold Ctrl+Alt+Shift to release both",
            ),
            (false, true) => tr(
                "长按 Ctrl+Alt+Shift 释放鼠标",
                "Hold Ctrl+Alt+Shift to release mouse",
            ),
            (true, false) => tr(
                "长按 Ctrl+Alt+Shift 解除键盘接管",
                "Hold Ctrl+Alt+Shift to release keyboard",
            ),
            (false, false) => return None,
        }
    } else if w.is_window_active()
        && (keyboard.shortcuts_paused() || mouse.is_some_and(mouse::Mouse::paused))
    {
        tr(
            "接管已暂停 · 点击画面恢复",
            "Capture paused · Click video to resume",
        )
    } else {
        return None;
    };
    Some(
        div()
            .absolute()
            .top(px(86.))
            .left_0()
            .right_0()
            .flex()
            .justify_center()
            .child(
                column()
                    .w(px(288.))
                    .gap_2()
                    .p_3()
                    .rounded_lg()
                    .bg(rgba(0x141821ec))
                    .text_color(white())
                    .text_sm()
                    .child(text)
                    .when_some(progress, |hint, progress| {
                        hint.child(
                            div()
                                .h(px(3.))
                                .w_full()
                                .bg(rgba(0xffffff40))
                                .child(div().h_full().w(relative(progress)).bg(rgb(0x80bfff))),
                        )
                    }),
            ),
    )
}

type Combo = (&'static str, &'static [&'static str]);

pub(super) fn combos(platform: Option<Platform>) -> &'static [Combo] {
    match platform {
        Some(Platform::Windows) => &[
            ("Ctrl+Alt+Del", &["ControlLeft", "AltLeft", "Delete"]),
            ("Win", &["MetaLeft"]),
            ("Alt+Tab", &["AltLeft", "Tab"]),
            ("Win+D", &["MetaLeft", "KeyD"]),
            ("Win+E", &["MetaLeft", "KeyE"]),
            ("Win+R", &["MetaLeft", "KeyR"]),
            ("Ctrl+Shift+Esc", &["ControlLeft", "ShiftLeft", "Escape"]),
            ("Alt+F4", &["AltLeft", "F4"]),
            ("PrtSc", &["PrintScreen"]),
        ],
        Some(Platform::Mac) => &[
            ("⌘ Tab", &["MetaLeft", "Tab"]),
            ("⌘ Space", &["MetaLeft", "Space"]),
            ("Ctrl+↑", &["ControlLeft", "ArrowUp"]),
            ("⌘ ⌥ Esc", &["MetaLeft", "AltLeft", "Escape"]),
            ("⌘ Q", &["MetaLeft", "KeyQ"]),
            ("Ctrl+⌘ Q", &["ControlLeft", "MetaLeft", "KeyQ"]),
            ("⌘ ⇧ 5", &["MetaLeft", "ShiftLeft", "Digit5"]),
        ],
        Some(Platform::Linux) => &[
            ("Super", &["MetaLeft"]),
            ("Alt+Tab", &["AltLeft", "Tab"]),
            ("Super+D", &["MetaLeft", "KeyD"]),
            ("Ctrl+Alt+T", &["ControlLeft", "AltLeft", "KeyT"]),
            ("Alt+F2", &["AltLeft", "F2"]),
            ("Super+L", &["MetaLeft", "KeyL"]),
            ("Alt+F4", &["AltLeft", "F4"]),
            ("PrtSc", &["PrintScreen"]),
        ],
        _ => &[],
    }
}

pub(super) use input::mapping::chord;

// Render only a known subset, in a stable order even if a host repeats an
// action or supplies extra values in Hello.
pub(super) fn mobile_actions() -> [(SystemAction, &'static str); 10] {
    use SystemAction::*;
    [
        (Back, tr("返回", "Back")),
        (Home, tr("主页", "Home")),
        (Recents, tr("最近应用", "Recents")),
        (Notifications, tr("通知", "Notifications")),
        (QuickSettings, tr("快捷设置", "Quick settings")),
        (Screenshot, tr("截屏", "Screenshot")),
        (LockScreen, tr("锁屏", "Lock screen")),
        (PowerMenu, tr("电源菜单", "Power menu")),
        (VolumeUp, tr("增大音量", "Volume up")),
        (VolumeDown, tr("减小音量", "Volume down")),
    ]
}

impl Remote {
    fn watch(&mut self, w: &mut Window) {
        if self.view_only {
            return;
        }
        // Unwind before closing the transport's input gate. Drop old device
        // offers too: the host republishes capabilities after granting control.
        self.stop_annotation();
        self.release();
        self.stop_sharing();
        self.stop_screen();
        self.annotation = Default::default();
        self.display = Default::default();
        self.tools.clear_offers();
        self.switch_panel(w);
        self.host_mute = None;
        self.privacy = None;
        self.view_only = true;
        self.access.enter_watch(&mut self.launch.mode);
        self.update_title(w);
    }

    pub(super) fn access_report(&mut self, on: bool, locked: bool, w: &mut Window) {
        let locked = locked || self.platform == Some(Platform::Ios);
        let requested = self.access.state == State::ToControl;
        if self.access.report(self.view_only, on, locked) {
            self.watch(w);
            if requested {
                self.notice = Some(
                    tr(
                        "对方未允许控制，仍为仅观看。",
                        "The host did not grant control. Still viewing only.",
                    )
                    .into(),
                );
            }
        } else if self.view_only && self.launch.mode == ConnectionMode::Watch {
            self.stop_screen();
            self.view_only = false;
            self.launch.mode = ConnectionMode::Control;
            // Do not resume earlier host-side effects or peripheral captures.
            self.launch.device.auto_host_mute = false;
            self.launch.device.auto_privacy = false;
            self.update_title(w);
        }
    }

    fn change_access(&mut self, sid: u32, confirmed: bool, w: &mut Window, cx: &mut Context<Self>) {
        if self.sid() != Some(sid)
            || !w.is_window_active()
            || matches!(self.platform, None | Some(Platform::Ios))
        {
            return;
        }
        if !confirmed {
            self.switch_panel(w);
        }
        w.focus(&self.focus, cx);
        cx.notify();
        let Some(on) = self.access.begin(self.launch.mode, confirmed) else {
            return;
        };
        if on {
            self.watch(w);
        }
        if self
            .controller
            .service
            .command(Command::ViewOnly { sid, on })
            .is_err()
        {
            self.access_failed();
            return;
        }
        self.access.timeout = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_secs(10))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.sid() == Some(sid) && this.access.pending() {
                    // Revoke an unacknowledged grant even if its reply is late.
                    this.send(Command::ViewOnly { sid, on: true });
                    this.access_failed();
                    cx.notify();
                }
            });
        }));
    }

    fn access_failed(&mut self) {
        self.access.failed();
        self.notice = Some(
            tr(
                "未收到模式确认。本机已停止控制，请重新连接。",
                "Mode not confirmed. Local control is off. Reconnect to try again.",
            )
            .into(),
        );
    }

    pub(super) fn access_button(
        &self,
        sid: u32,
        cx: &Context<Self>,
    ) -> Option<(Button, &'static str)> {
        if !matches!(
            self.launch.mode,
            ConnectionMode::Watch | ConnectionMode::Control
        ) || self.platform.is_none()
            || self.access.state == State::Unreported
        {
            return None;
        }
        let (title, hint) = match self.access.state {
            State::Locked => (
                tr("仅限观看", "View locked"),
                tr(
                    "对方仅允许观看，无法切换为控制。",
                    "The host only allows viewing.",
                ),
            ),
            State::ToControl | State::ToWatch => (
                tr("等待确认", "Waiting"),
                tr(
                    "正在等待对方确认模式。",
                    "Waiting for the host to confirm the mode.",
                ),
            ),
            _ if self.view_only => (
                tr("切换控制", "Take control"),
                tr("切换为远程控制…", "Switch to remote control…"),
            ),
            _ => (
                tr("仅观看", "View only"),
                tr(
                    "停止控制、共享和标注，切换为仅观看。",
                    "Stop control, sharing and annotation. Switch to view only.",
                ),
            ),
        };
        let mode = self.launch.mode;
        let icon = if self.access.state == State::Locked {
            "shield-alert"
        } else if self.view_only {
            "monitor"
        } else {
            "eye"
        };
        Some((
            toolbar::glass::action(cx, "access", icon, title)
                .accessibility_label(hint)
                .disabled(self.access.state != State::Ready)
                .on_click(cx.listener(move |this, _, w, cx| {
                    if this.launch.mode == mode {
                        this.change_access(sid, false, w, cx);
                    }
                })),
            title,
        ))
    }

    pub(super) fn confirm_control(&self, sid: u32, cx: &mut Context<Self>) -> Div {
        column()
            .w_full()
            .gap_3()
            .child(note(if self.launch.session.clipboard_sync {
                tr(
                    "允许向对方发送键鼠输入，并双向同步新复制的文字、图片和文件？",
                    "Send keyboard and mouse input and sync newly copied text, images and files both ways?",
                )
            } else {
                tr(
                    "允许向对方发送键鼠输入？剪贴板和外设仍将关闭。",
                    "Send keyboard and mouse input? Clipboard and devices will stay off.",
                )
            }))
            .child(
                row()
                    .justify_end()
                    .child(
                        toggle(cx,"cancel-control", tr("继续观看", "Keep watching"), false).on_click(
                            cx.listener(|this, _, w, cx| {
                                this.access.cancel_confirmation();
                                w.focus(&this.focus, cx);
                                cx.notify();
                            }),
                        ),
                    )
                    .child(
                        Button::new("confirm-control")
                            .label(tr("确认控制", "Take control"))
                            .primary()
                            .on_click(cx.listener(move |this, _, w, cx| {
                                this.change_access(sid, true, w, cx);
                            })),
                    ),
            )
    }

    fn can_swap(&self) -> bool {
        self.launch.mode != ConnectionMode::Application && desktop_platform(self.platform)
    }

    pub(super) fn swap_modifiers(&self) -> bool {
        self.can_swap() && self.launch.device.swap_ctrl_command
    }

    pub(super) fn key_options<'a>(
        &self,
        w: &Window,
        maps: &'a input::mapping::Keymaps,
    ) -> input::KeyOptions<'a> {
        input::KeyOptions {
            swap: self.swap_modifiers(),
            caps_lock: sync_caps(self.launch.mode, self.platform).then(|| w.capslock().on),
            // Each window checks its own focus and overlays. A menu left open
            // in the session must not disable mappings in a focused popout.
            bindings: if self.mapping_allowed() {
                maps.effective(self.launch.device.host_key.as_deref())
            } else {
                &[]
            },
        }
    }

    fn keyboard_input(
        &mut self,
        w: &Window,
        cx: &mut Context<Self>,
        handle: impl FnOnce(&mut Keyboard, input::KeyOptions<'_>) -> Vec<InputEvent>,
    ) {
        let options = self.key_options(w, &self.keymaps);
        let events = handle(&mut self.keyboard, options);
        self.input(events);
        if let Some(mut keys) =
            self.keyboard
                .check_release(self.mouse.capturing(), w, cx, Self::shortcut_wake)
        {
            // Unlike focus loss, this gesture must leave gamepads and the
            // session alone. Each capture unwinds only its own held inputs.
            keys.extend(self.pause_mouse());
            self.input(keys);
            self.refresh_cursor(w, cx);
            cx.notify();
        }
    }

    pub(super) fn shortcut_target(&self) -> airhand_profile::ShortcutMode {
        if self.access.desktop_control(self.launch.mode, self.platform)
            && self.keyboard_ready()
            && !self.settings.video_paused
        {
            self.launch.session.shortcuts
        } else {
            airhand_profile::ShortcutMode::Off
        }
    }

    fn picture_owns_keys(&self) -> bool {
        self.keyboard_ready()
            && !self.settings.video_paused
            && self.tiles.iter().any(Option::is_some)
            && !self.blocking_panel()
    }

    // Ordinary keys (including Tab) do not require OS shortcut capture.
    // Recording is the only local panel that wants raw keys instead of Tab navigation.
    pub(super) fn wants_raw_keys(&self, sid: u32, w: &Window) -> bool {
        if self.view_only || !focused(&self.focus, w) {
            return false;
        }
        if let Some(term) = &self.terminal {
            return term.accepts_input(sid);
        }
        self.picture_owns_keys() || (self.key_editor.recording() && self.mapping_allowed())
    }

    pub(super) fn check_keyboard(&mut self, w: &Window, _cx: &Context<Self>) {
        let active = self.picture_owns_keys() && focused(&self.focus, w);
        if active && self.shortcut_target().allows(w.is_fullscreen()) {
            if self.keyboard.locked() && !self.keyboard.lock_active() {
                self.keyboard.lost_shortcuts();
                // Losing the keyboard lease isn't necessarily a focus loss.
                if self.keyboard.pressed() {
                    let keys = self.keyboard.release_keys();
                    self.input(keys);
                }
            } else {
                self.keyboard.ensure_shortcuts(w, _cx, Self::shortcut_wake);
            }
        } else if self.keyboard.pressed() && (!active || self.keyboard.locked()) {
            // A panel can take the next key-up even with OS capture turned off.
            self.release();
        } else if self.keyboard.locked() {
            self.keyboard.stop_lock();
        }
        if active {
            self.keyboard
                .prime_caps(self.key_options(w, &self.keymaps).caps_lock);
        }
    }

    fn shortcut_wake(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.check_keyboard(w, cx);
        if self.picture_owns_keys() && focused(&self.focus, w) {
            self.keyboard_input(w, cx, Keyboard::shortcuts);
        } else {
            cx.notify();
        }
    }

    pub(super) fn key(
        &mut self,
        key: &Keystroke,
        down: bool,
        repeat: bool,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(sid) = self.sid() else { return };
        if !focused(&self.focus, w) {
            return;
        }
        if self.keyboard.consumed(key, down) {
            if !down && self.keyboard.ready_for_shortcuts() {
                self.check_keyboard(w, cx);
            }
            cx.stop_propagation();
            return;
        }
        let mut local = down && !repeat;
        let escape = !self.keyboard.locked() && matches!(key.key.as_str(), "escape" | "esc");
        if self.annotation.active() {
            if !repeat {
                self.annotation_key(key, down);
                cx.notify();
            }
        } else if escape && self.blocking_panel() {
            if down && !repeat {
                self.dismiss_panel(w, cx);
            }
        } else if self.key_editor.editing() {
            cx.stop_propagation();
            return;
        } else if down && self.terminal.is_none() && self.keyboard.fullscreen_shortcut(key, repeat)
        {
            self.launch.session.auto_fullscreen = false;
            w.toggle_fullscreen();
        } else if self.view_only {
            return;
        } else if let Some(term) = &mut self.terminal {
            if self.keyboard.terminal_key(key, down, repeat) {
                if let Some(action) = term.window_shortcut(key) {
                    self.terminal_action(sid, action, w, cx);
                } else {
                    let commands = term.key(sid, key);
                    // A local shortcut can also send a pointer release to the
                    // old PTY. Only a real key press may arm auto-repeat.
                    if matches!(commands.as_slice(), [Command::TerminalInput { term: id, .. }]
                        if term.active_id() == Some(*id) && term.accepts_input(sid))
                    {
                        self.keyboard.terminal_sent(key);
                        local = false;
                    }
                    for command in commands {
                        self.send(command);
                    }
                    self.edit_terminal_name(sid, w, cx);
                    cx.notify();
                }
            }
        } else if self.picture_owns_keys() {
            local = false;
            self.check_keyboard(w, cx);
            self.keyboard_input(w, cx, |k, o| k.key_event(key, down, repeat, o));
            if !down && self.keyboard.ready_for_shortcuts() {
                self.check_keyboard(w, cx);
            }
        }
        // Record after the action: dismissing a panel or pasting can reset input.
        if local {
            self.keyboard.consume(key);
        }
        cx.stop_propagation();
    }

    pub(super) fn modifiers(
        &mut self,
        event: &ModifiersChangedEvent,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.picture_owns_keys() && focused(&self.focus, w) {
            self.check_keyboard(w, cx);
            self.keyboard_input(w, cx, |k, o| k.modifiers_changed(event.modifiers, o));
            if !event.modifiers.modified() && self.keyboard.ready_for_shortcuts() {
                self.check_keyboard(w, cx);
            }
        }
    }

    pub(super) fn extension_row(&self, sid: u32, cx: &Context<Self>) -> Div {
        use ExtensionPosition::*;
        let Some(ext) = &self.extension else {
            return line().child(tools::caption(tr(
                "正在等待扩展屏…",
                "Waiting for extension…",
            )));
        };
        if self.view_only || ext.state != ExtensionState::On || ext.shared {
            let msg = if ext.shared {
                tr(
                    "扩展屏正在共享，无法更改布局。",
                    "Cannot change a shared display layout.",
                )
            } else if ext.state == ExtensionState::Starting {
                tr("正在创建扩展屏…", "Starting extension…")
            } else if ext.state == ExtensionState::Unavailable
                && self.platform == Some(Platform::Windows)
            {
                tr(
                    "请在对方电脑的「设置 → 组件」检查 VDD。",
                    "Check VDD under Settings → Components on the remote PC.",
                )
            } else {
                tr("扩展屏暂时不可用。", "Extension is unavailable.")
            };
            return line().child(tools::caption(msg));
        }
        let mut header = row()
            .w_full()
            .px_2()
            .justify_between()
            .child(tools::section_label(tr("扩展屏", "Extension")));
        if let Some(landscape) = ext.landscape {
            let title = if landscape {
                tr("转为竖屏", "Rotate to portrait")
            } else {
                tr("转为横屏", "Rotate to landscape")
            };
            header = header.child(
                toggle(cx, "orientation", title, false)
                    .icon(icon("rotate-cw", 14.))
                    .on_click(cx.listener(move |this, _, w, cx| {
                        if !this.view_only
                            && this.sid() == Some(sid)
                            && this.extension.as_ref().is_some_and(|e| {
                                e.state == ExtensionState::On
                                    && !e.shared
                                    && e.landscape == Some(landscape)
                            })
                        {
                            this.release();
                            this.send(Command::OrientExtension {
                                sid,
                                landscape: !landscape,
                            });
                        }
                        w.focus(&this.focus, cx);
                    })),
            );
        }
        let mut panel = column().w_full().flex_none().gap(px(4.)).child(header);
        if let Some(current) = ext.position {
            let mut positions = tools::grid(4);
            for (position, title) in [
                (Left, tr("左", "Left")),
                (Right, tr("右", "Right")),
                (Above, tr("上", "Above")),
                (Below, tr("下", "Below")),
            ] {
                positions = positions.child(
                    toggle(cx, title, title, current == position)
                        .w_full()
                        .on_click(cx.listener(move |this, _, w, cx| {
                            if !this.view_only
                                && this.sid() == Some(sid)
                                && position != current
                                && this.extension.as_ref().is_some_and(|e| {
                                    e.state == ExtensionState::On
                                        && !e.shared
                                        && e.position == Some(current)
                                })
                            {
                                this.release();
                                this.send(Command::PositionExtension { sid, position });
                            }
                            w.focus(&this.focus, cx);
                        })),
                );
            }
            panel = panel.child(positions);
        }
        panel
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Access, ApplicationState, ConnectionMode, ExtensionState, InputEvent, Platform, chord,
        combos, input_allowed, sync_caps,
    };

    #[test]
    fn caps_state_only_belongs_to_windows_desktops() {
        use ConnectionMode::*;
        let windows = Some(Platform::Windows);
        assert!(sync_caps(Control, windows));
        assert!(sync_caps(Extend, windows));
        for mode in [Watch, Application, Terminal] {
            assert!(!sync_caps(mode, windows));
        }
        for host in [
            Platform::Mac,
            Platform::Linux,
            Platform::Ios,
            Platform::Android,
        ] {
            assert!(!sync_caps(Control, Some(host)));
        }
        assert!(!sync_caps(Control, None));
    }

    #[test]
    fn clipboard_requires_a_current_control_grant() {
        use ConnectionMode::*;
        let mut access = Access::default();
        assert!(!access.control_ready(Control));
        assert!(!access.report(false, false, false));
        assert!(access.control_ready(Control));
        for mode in [Watch, Terminal, Application, Extend] {
            assert!(!access.control_ready(mode));
        }
        assert_eq!(access.begin(Control, false), Some(true));
        assert!(!access.control_ready(Control));
        assert!(access.report(true, true, true));
        assert!(!access.control_ready(Control));
        let mut mode = Control;
        access.reset(&mut mode);
        assert!(!access.control_ready(mode));
    }

    #[test]
    fn shortcut_policy_uses_the_focused_display_windows_own_fullscreen_state() {
        use airhand_profile::ShortcutMode::*;
        for fullscreen in [false, true] {
            assert!(!Off.allows(fullscreen));
            assert_eq!(Fullscreen.allows(fullscreen), fullscreen);
            assert!(Focused.allows(fullscreen));
        }
    }

    #[test]
    fn shortcut_forwarding_requires_confirmed_desktop_control() {
        use ConnectionMode::*;
        let mut access = Access::default();
        let windows = Some(Platform::Windows);
        assert!(!access.desktop_control(Control, windows));
        assert!(!access.report(false, false, false));
        for host in [Platform::Windows, Platform::Mac, Platform::Linux] {
            assert!(access.desktop_control(Control, Some(host)));
        }
        for host in [None, Some(Platform::Android), Some(Platform::Ios)] {
            assert!(!access.desktop_control(Control, host));
        }
        for mode in [Watch, Extend, Application, Terminal] {
            assert!(!access.desktop_control(mode, windows));
        }
        assert_eq!(access.begin(Control, false), Some(true));
        assert!(!access.desktop_control(Control, windows));
        assert!(access.report(false, true, true));
        assert!(!access.desktop_control(Control, windows));
    }

    #[test]
    fn taking_control_needs_confirmation_and_an_unlocked_ack_for_this_connection() {
        let mut access = Access::default();
        let mut mode = ConnectionMode::Watch;
        access.reset(&mut mode);
        assert_eq!(access.begin(mode, false), None); // no capability report yet
        assert!(!access.confirming());
        assert!(access.report(true, false, false)); // unsolicited
        assert_eq!(access.begin(mode, true), None); // cannot bypass the first click
        assert_eq!(access.begin(mode, false), None);
        assert!(access.confirming());
        assert!(!access.reusable(mode, true));
        access.cancel_confirmation();
        assert_eq!(access.begin(mode, true), None);
        assert!(access.reusable(mode, true));

        assert_eq!(access.begin(mode, false), None);
        assert_eq!(access.begin(mode, true), Some(false));
        assert!(!access.reusable(mode, true));
        assert_eq!(access.begin(mode, true), None);
        assert!(!access.report(true, false, false));
        mode = ConnectionMode::Control;
        assert!(access.reusable(mode, false));
        access.reset(&mut mode);
        assert_eq!(mode, ConnectionMode::Watch);
        assert!(access.report(true, false, false));
    }

    #[test]
    fn locked_denied_failed_and_late_replies_never_grant_control() {
        let mut access = Access::default();
        let mut mode = ConnectionMode::Control;
        access.reset(&mut mode);
        assert!(!access.report(false, false, false));
        assert_eq!(access.begin(mode, false), Some(true));
        access.enter_watch(&mut mode);
        assert_eq!(mode, ConnectionMode::Watch);
        assert!(!access.reusable(mode, true));
        assert!(access.report(true, false, false));

        // Locking while the prompt is open invalidates even a late click.
        assert_eq!(access.begin(mode, false), None);
        assert!(access.report(true, false, true));
        assert_eq!(access.begin(mode, true), None);
        assert_eq!(access.begin(mode, false), None);
        assert!(!access.confirming());
        assert!(access.report(true, false, false)); // unlocked, not promoted
        for failed in [false, true] {
            assert_eq!(access.begin(mode, false), None);
            assert_eq!(access.begin(mode, true), Some(false));
            if failed {
                access.failed();
            } else {
                assert!(access.report(true, true, false)); // refused
            }
            assert!(access.report(true, false, false));
        }
        assert_eq!(access.begin(mode, false), None);
        assert_eq!(access.begin(mode, true), Some(false));
        access.reset(&mut mode); // disconnect during a request
        assert_eq!(mode, ConnectionMode::Watch);
        assert!(access.report(true, false, false));
    }

    #[test]
    fn reuse_never_changes_access_or_reuses_a_terminal_or_app() {
        let access = Access::default();
        for mode in [ConnectionMode::Terminal, ConnectionMode::Application] {
            assert!(!access.reusable(mode, false));
            assert!(!access.reusable(mode, true));
        }
        assert!(access.reusable(ConnectionMode::Control, false));
        assert!(!access.reusable(ConnectionMode::Control, true));
        assert!(!access.reusable(ConnectionMode::Watch, false));
        assert!(access.reusable(ConnectionMode::Watch, true));
        assert!(access.reusable(ConnectionMode::Extend, false));
        assert!(!access.reusable(ConnectionMode::Extend, true));
    }

    #[test]
    fn shortcuts_press_and_unwind_once_in_physical_order() {
        let (_, keys) = combos(Some(Platform::Windows))[0];
        let events = chord(keys);
        let edge = |code: &str, down| InputEvent::Key {
            code: code.into(),
            down,
            caps_lock: None,
        };
        assert_eq!(
            events,
            [
                edge("ControlLeft", true),
                edge("AltLeft", true),
                edge("Delete", true),
                edge("Delete", false),
                edge("AltLeft", false),
                edge("ControlLeft", false)
            ]
        );
        for platform in [None, Some(Platform::Android), Some(Platform::Ios)] {
            assert!(combos(platform).is_empty());
        }
        assert_eq!(combos(Some(Platform::Mac))[0].1, ["MetaLeft", "Tab"]);
    }

    #[test]
    fn permissions_and_live_target_are_both_required() {
        let win = Some(Platform::Windows);
        let allowed = |mode, state, ext| input_allowed(mode, win, false, state, ext);
        assert!(allowed(ConnectionMode::Control, None, None));
        for (os, watch) in [(None, false), (Some(Platform::Ios), false), (win, true)] {
            assert!(!input_allowed(
                ConnectionMode::Control,
                os,
                watch,
                None,
                None
            ));
        }
        assert!(!allowed(ConnectionMode::Watch, None, None));
        assert!(!allowed(ConnectionMode::Terminal, None, None));
        for state in [
            None,
            Some(ApplicationState::Locked),
            Some(ApplicationState::Minimized),
        ] {
            assert!(!allowed(ConnectionMode::Application, state, None));
        }
        assert!(allowed(
            ConnectionMode::Application,
            Some(ApplicationState::Active),
            None
        ));
        assert!(!allowed(
            ConnectionMode::Extend,
            None,
            Some(ExtensionState::Starting)
        ));
        assert!(allowed(
            ConnectionMode::Extend,
            None,
            Some(ExtensionState::On)
        ));
    }
}
