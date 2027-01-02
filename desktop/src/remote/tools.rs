//! Session-only tools. Each connection needs a fresh clipboard lease; input
//! capture and peripheral forwarding always require a deliberate action.
use super::*;
use crate::gaming::{GamepadFocusLost, Gamepads, MouseLock};
use crate::playback::CaptureDevice;
use airhand_link::files::RemoteOffer;
use airhand_player::microphone::Microphone;
use airhand_proto::session::{GamepadSupport, MicState};
use gpui_kit::component::{Disableable, Sizable};
use raw_window_handle::HasWindowHandle;
#[cfg(windows)]
use {airhand_player::camera::Camera, airhand_proto::session::CameraState};

mod devices;
mod menu;
use devices::{Device, Offer};
pub(super) use menu::{button, caption, command, divider, grid, link, section_label, setting};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum GameInput {
    Pads,
    Mouse,
}

// Only metadata lives here. Do not broadcast a list to every connected
// computer, or republish OS virtual paths as if they were local files.
struct Selection {
    from: EntityId,
    device: String,
    copy: RemoteOffer,
    since: std::time::Instant,
    sent: bool,
    _expiry: Task<()>,
}

impl Drop for Selection {
    fn drop(&mut self) {
        if !self.sent {
            self.copy.discard();
        }
    }
}

#[derive(Default)]
struct SessionCopy(Option<Selection>);
impl Global for SessionCopy {}

impl SessionCopy {
    const LIFETIME: std::time::Duration = std::time::Duration::from_secs(120);

    fn pending<'a>(cx: &'a Context<Remote>) -> Option<&'a Selection> {
        let s = cx.try_global::<Self>()?.0.as_ref()?;
        (cx.entity_id() != s.from && s.since.elapsed() < Self::LIFETIME && s.copy.is_current())
            .then_some(s)
    }
}

#[derive(Default)]
pub(super) struct Tools {
    #[cfg(target_os = "macos")]
    receiving: bool,
    // Only the authenticated host advertises these. Never infer support
    // from the controller's platform, attached devices or local USB driver.
    mic_offer: Option<Offer>,
    microphone: Option<Microphone>,
    mic_generation: u32,
    gamepad_offer: Option<Offer>,
    // The switch belongs to the session, the input devices to the focused window.
    gamepad_enabled: bool,
    pub gamepads: Option<Gamepads>,
    #[cfg(not(windows))]
    gaming_task: Option<Task<()>>,
    #[cfg(target_os = "linux")]
    gaming_display: crate::gaming::Display,
    #[cfg(windows)]
    camera_offer: Option<Offer>,
    #[cfg(windows)]
    camera_enabled: bool,
    #[cfg(windows)]
    camera_generation: u32,
    #[cfg(windows)]
    camera: Option<Camera>,
}

pub(super) fn line() -> Div {
    row().gap(px(6.)).flex_none().flex_wrap().w_full()
}

// Normal tooltips can fall under the native video child. Use the flyout's
// fixed-height header for help without displacing its title or controls.
pub(super) fn help(b: Button, message: &'static str, cx: &Context<Remote>) -> Button {
    b.on_hover(cx.listener(move |this, hover: &bool, _, cx| this.panel_help(message, *hover, cx)))
}

pub(super) fn toggle(
    cx: &App,
    id: impl Into<ElementId>,
    text: impl Into<SharedString>,
    active: bool,
) -> Button {
    button(id, active, cx)
        .label(text)
        .xsmall()
        .px(px(8.))
        .h(px(30.))
}

impl Tools {
    pub(super) fn clear_offers(&mut self) {
        // Late failures from stopped capture workers must not affect even the
        // first device started after a new host grant on this same connection.
        *self = Self {
            mic_generation: self.mic_generation.wrapping_add(1),
            #[cfg(windows)]
            camera_generation: self.camera_generation.wrapping_add(1),
            ..Self::default()
        };
    }

    pub(super) fn release_input(&mut self) {
        self.gamepads = None;
        #[cfg(not(windows))]
        {
            // A tab may next resume in a different native window.
            self.gaming_task = None;
        }
    }

    fn stop_gamepads(&mut self) -> bool {
        self.gamepads = None;
        std::mem::take(&mut self.gamepad_enabled)
    }

    pub(super) fn mic_enabled(&self) -> bool {
        self.microphone.is_some()
    }

    pub(super) fn camera_enabled(&self) -> bool {
        #[cfg(windows)]
        {
            self.camera_enabled
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    pub(super) fn forwarding_enabled(&self) -> bool {
        self.gamepad_enabled || self.mic_enabled() || self.camera_enabled()
    }
}

impl Remote {
    fn syncing(&self) -> bool {
        self.connection
            .as_ref()
            .is_some_and(|c| c.clipboard.is_enabled())
    }

    pub(super) fn input_actions(
        &self,
        sid: u32,
        mut panel: Div,
        stop_only: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let interactive = self.interactive();
        let mut actions = Vec::new();
        let mut hints = Vec::new();
        if self.in_control_mode() {
            for &device in Device::ALL {
                // An existing grant must remain stoppable during annotation or
                // while waiting for a new picture after a display change.
                let Some(action) =
                    self.tools
                        .action(device, stop_only || !interactive, self.platform)
                else {
                    continue;
                };
                actions.push(action.button(sid, cx));
                if let Some(hint) = action.hint(self.platform)
                    && !hints.contains(&hint)
                {
                    hints.push(hint);
                }
            }
        }
        if stop_only {
            if actions.is_empty() {
                return panel;
            }
            // Keep stop actions above scrollable settings, even while changing panels.
            return menu::group(
                column().w_full().flex_none().gap_1(),
                tr("正在转发", "Forwarding"),
                actions,
            )
            .child(divider())
            .child(panel);
        }
        let mut clipboard = Vec::new();
        if self.keyboard_ready() {
            clipboard.push(
                help(
                    command(
                        cx,
                        "paste-text",
                        "clipboard-paste",
                        tr("单次粘贴", "Paste once"),
                        false,
                    ),
                    tr(
                        "仅粘贴本机剪贴板文字，无需同步",
                        "Paste local clipboard text, even with sync off.",
                    ),
                    cx,
                )
                .on_click(cx.listener(move |this, _, w, cx| this.paste(sid, w, cx))),
            );
        }
        if self.in_control_mode() {
            clipboard.push(self.clipboard_switch(sid, cx));
        }
        panel = menu::group(panel, tr("剪贴板", "Clipboard"), clipboard);
        if self.syncing()
            && self.clipboard_ready()
            && let Some(selection) = SessionCopy::pending(cx)
        {
            let expected = selection.copy.clone();
            let first = expected.items()[0].name();
            let summary = format!(
                "{} · {} {} · {}",
                selection.device,
                expected.items().len(),
                tr("项", "items"),
                first
            );
            panel = panel.child(caption(summary).truncate()).child(
                help(
                    command(
                        cx,
                        "forward-files",
                        "files",
                        tr("复制到此会话", "Copy files here"),
                        false,
                    ),
                    tr(
                        "仅将上方文件清单发到此电脑，在对方文件夹里粘贴时才传输。",
                        "Share this list with this computer. Paste in a remote folder to transfer.",
                    ),
                    cx,
                )
                .on_click(cx.listener(move |this, _, w, cx| {
                    if !w.is_window_active()
                        || this.sid() != Some(sid)
                        || !this.syncing()
                        || !this.clipboard_ready()
                    {
                        return;
                    }
                    let ok = SessionCopy::pending(cx).is_some_and(|s| s.copy == expected)
                        && this
                            .controller
                            .service
                            .forward_clipboard_files(sid, expected.clone());
                    this.notice = Some(
                        if ok {
                            if let Some(mut selection) = cx.global_mut::<SessionCopy>().0.take() {
                                selection.sent = true;
                            }
                            tr(
                                "已复制，请在目标文件夹粘贴并保持两个会话连接。",
                                "Paste in the destination folder. Keep both sessions connected.",
                            )
                        } else {
                            tr(
                                "文件清单已失效，请重新复制。",
                                "File selection expired. Copy again.",
                            )
                        }
                        .into(),
                    );
                    w.focus(&this.focus, cx);
                    cx.notify();
                })),
            );
        }

        #[cfg(any(windows, target_os = "linux"))]
        actions.extend(self.screen_button(sid, cx));
        if self.in_control_mode()
            && let Some(on) = self.host_mute
        {
            actions.push(
                setting(
                    cx,
                    "host-mute",
                    tr("静音对方扬声器", "Mute host speakers"),
                    on,
                )
                .on_click(cx.listener(move |this, _, w, cx| {
                    if this.sid() == Some(sid)
                        && w.is_window_active()
                        && this.in_control_mode()
                        && this.host_mute == Some(on)
                    {
                        this.launch.device.auto_host_mute = !on;
                        this.send(Command::HostMute { sid, on: !on });
                        w.focus(&this.focus, cx);
                    }
                })),
            );
        }
        panel = menu::group(panel, tr("外设与输出", "Devices & output"), actions);
        // Disabled buttons don't receive hover events. Keep fixes visible
        // next to the affected controls and show a shared driver hint once.
        if !hints.is_empty() {
            panel = panel.child(
                row()
                    .w_full()
                    .flex_none()
                    .items_start()
                    .rounded(px(8.))
                    .bg(shade(BLUE).opacity(0.06))
                    .px_2()
                    .py(px(6.))
                    .child(icon("info", 15.).text_color(shade(BLUE)).mt(px(1.)))
                    .child(
                        column()
                            .min_w_0()
                            .flex_1()
                            .gap_1()
                            .children(hints.into_iter().map(caption)),
                    ),
            );
        }
        if self.view_only {
            return panel;
        }
        let screens = self
            .display_button(sid, cx)
            .into_iter()
            .chain(self.annotation_button(sid, cx))
            .collect();
        menu::group(panel, tr("屏幕工具", "Screen tools"), screens).when(!interactive, |p| {
            p.child(
                caption(tr(
                    "等待画面后即可使用输入和共享工具",
                    "Input and sharing require a live picture.",
                ))
                .px_2(),
            )
        })
    }

    fn clipboard_ready(&self) -> bool {
        self.access.control_ready(self.launch.mode)
            && !self.settings.video_paused
            && self.interactive()
    }

    // The access report, first frame and window activation can arrive in
    // any order. Start once they coincide, never while pairing or viewing.
    // An existing lease stays live when switching to another app to copy.
    pub(super) fn check_clipboard(&mut self, w: &Window) {
        if self.launch.session.clipboard_sync
            && w.is_window_active()
            && w.is_visible()
            && self.clipboard_ready()
            && let Some(c) = &self.connection
            && !c.clipboard.is_enabled()
            && !c.sync_clipboard(true)
        {
            // A failed lease must not silently turn on later or retry each frame.
            self.launch.session.clipboard_sync = false;
            self.notice = Some(
                tr(
                    "剪贴板被其他会话占用或连接已结束",
                    "Clipboard is in use by another session or disconnected.",
                )
                .into(),
            );
        }
    }

    fn clipboard_switch(&self, sid: u32, cx: &Context<Self>) -> Button {
        let on = self.launch.session.clipboard_sync;
        let waiting = on && !self.syncing();
        let (title, hint) = if waiting {
            (
                tr("等待同步", "Sync pending"),
                tr(
                    "获得控制权限并显示画面后开始，点击可取消",
                    "Starts with control and video. Click to cancel.",
                ),
            )
        } else {
            (
                tr("同步剪贴板", "Sync clipboard"),
                tr(
                    "双向同步新复制的文字、图片和文件",
                    "Sync new text, images and files both ways",
                ),
            )
        };
        help(
            setting(cx, "clip", title, on).disabled(!on && !self.clipboard_ready()),
            hint,
            cx,
        )
        .on_click(cx.listener(move |this, _, w, cx| {
            if this.sid() != Some(sid)
                || !w.is_window_active()
                || this.launch.session.clipboard_sync != on
            {
                return;
            }
            if on {
                this.launch.session.clipboard_sync = false;
                this.disable_clipboard();
            } else if this.clipboard_ready() {
                this.launch.session.clipboard_sync = true;
                this.check_clipboard(w);
            }
            w.focus(&this.focus, cx);
            cx.notify();
        }))
    }

    /// The inbox belongs to the exclusive clipboard lease. Keep a visible
    /// action in the main toolbar even when the tools panel is closed. An
    /// offer is not consent to transfer; the user still chooses a folder.
    #[cfg(target_os = "macos")]
    pub(super) fn files_button(&self, cx: &Context<Self>) -> Option<Button> {
        use airhand_clipboard::clipfiles::macos;
        let c = self.connection.as_ref()?;
        if !self.syncing() || self.view_only {
            return None;
        }
        let sid = c.info.sid;
        let cancel = self.tools.receiving && macos::menu_item().0 == "cancel_receive";
        if !cancel && (!self.interactive() || !c.clipboard.has_files()) {
            return None;
        }
        let title = if cancel {
            tr("取消接收", "Cancel transfer")
        } else {
            tr("接收文件到…", "Receive files…")
        };
        Some(
            toolbar::glass::action(
                cx,
                "receive-files",
                if cancel { "square-stop" } else { "files" },
                title,
            )
            .on_click(cx.listener(move |this, _, w, cx| {
                if !w.is_window_active()
                    || this.sid() != Some(sid)
                    || !this.syncing()
                    || this.view_only
                {
                    return;
                }
                if cancel && this.tools.receiving {
                    macos::cancel();
                    this.tools.receiving = false;
                } else if !cancel
                    && this.interactive()
                    && let Some(c) = &this.connection
                {
                    if c.clipboard.choose_files() {
                        this.tools.receiving = macos::menu_item().0 == "cancel_receive";
                    } else {
                        this.notice = Some(
                            tr(
                                "文件清单已失效，请重新复制。",
                                "This file offer expired. Copy the files again.",
                            )
                            .into(),
                        );
                    }
                }
                cx.notify();
            })),
        )
    }

    pub(super) fn leave_clipboard(&mut self, cx: &mut Context<Self>) {
        if !self.syncing() {
            return;
        }
        // The compositor can mark B fully occluded and pause its video
        // before notifying us that C took focus. That is not a revocation
        // of the control grant under which B already supplied this copy.
        if self.view_only || !self.access.control_ready(self.launch.mode) {
            self.disable_clipboard();
            return;
        }
        #[cfg(target_os = "macos")]
        {
            self.tools.receiving = false;
        }
        if let Some(c) = &self.connection {
            let copy = self.controller.service.detach_clipboard_files(c.info.sid);
            let _ = c.clipboard.set_enabled(false);
            if let Some(copy) = copy {
                let expected = copy.clone();
                let expiry = cx.spawn(async move |_, cx| {
                    cx.background_executor().timer(SessionCopy::LIFETIME).await;
                    cx.update(|cx| {
                        if cx
                            .try_global::<SessionCopy>()
                            .and_then(|s| s.0.as_ref())
                            .is_some_and(|s| s.copy == expected)
                        {
                            cx.set_global(SessionCopy::default());
                        }
                    });
                });
                let from = cx.entity_id();
                cx.set_global(SessionCopy(Some(Selection {
                    from,
                    device: self.launch.device.title(),
                    copy,
                    since: std::time::Instant::now(),
                    sent: false,
                    _expiry: expiry,
                })));
            }
        }
    }

    fn disable_clipboard(&mut self) {
        #[cfg(target_os = "macos")]
        {
            self.tools.receiving = false;
        }
        if let Some(c) = &self.connection {
            c.sync_clipboard(false);
        }
    }

    // Only session teardown or loss of control revokes all forwarding grants.
    pub(super) fn stop_sharing(&mut self) {
        self.disable_clipboard();
        self.tools.stop_gamepads();
        self.stop_mic();
        #[cfg(windows)]
        self.stop_camera();
    }

    pub(super) fn mic_button(&self, sid: u32, cx: &Context<Self>) -> Option<Button> {
        let on = self.tools.mic_enabled();
        if !self.in_control_mode() || (!on && !self.interactive()) {
            return None;
        }
        let title = self.tools.mic_offer?.mic_title(on);
        let button =
            toolbar::glass::action(cx, "mic-toolbar", if on { "mic" } else { "mic-off" }, title)
                .toggled(on);
        if on {
            let action = self.tools.action(Device::Mic, true, self.platform)?;
            return Some(action.bind(sid, toolbar::glass::selected(button, cx), cx));
        }
        // Only the explicit menu switch starts audio.
        let generation = self.tools.mic_generation;
        Some(button.on_click(cx.listener(move |this, _, w, cx| {
            if this.sid() == Some(sid)
                && this.tools.mic_generation == generation
                && this.tools.mic_offer.is_some()
                && w.is_window_active()
                && this.in_control_mode()
                && this.interactive()
            {
                w.focus(&this.focus, cx);
                this.switch_panel(w);
                this.dock.panel = Some(Panel::More);
                cx.notify();
            }
        })))
    }

    fn start_mic(&mut self, sid: u32) {
        let Some(media) = self.media.upgrade() else {
            return;
        };
        let controller = self.controller.clone();
        let generation = self.tools.mic_generation.wrapping_add(1);
        self.tools.mic_generation = generation;
        if self
            .controller
            .service
            .command(Command::Mic { sid, enabled: true })
            .is_err()
        {
            return;
        }
        match Microphone::start(
            move |data| {
                let _ = controller.service.mic(sid, data.into());
            },
            media.capture_error_handler(CaptureDevice::Microphone, generation),
        ) {
            Ok(mic) => self.tools.microphone = Some(mic),
            Err(e) => self.capture_failed(CaptureDevice::Microphone, generation, e.to_string()),
        }
    }

    fn stop_mic(&mut self) {
        if self.tools.microphone.take().is_none() {
            return;
        }
        self.tools.mic_generation = self.tools.mic_generation.wrapping_add(1);
        if let Some(sid) = self.sid() {
            self.send(Command::Mic {
                sid,
                enabled: false,
            });
        }
    }

    pub(super) fn mic_status(&mut self, state: MicState) {
        self.tools.mic_offer = Offer::mic(state);
        if !matches!(state, MicState::Ready | MicState::Preparing)
            && self.tools.microphone.is_some()
        {
            self.stop_mic();
            if self.dock.panel != Some(Panel::More) || self.tools.mic_offer.is_none() {
                self.notice = Some(
                    tr(
                        "对方麦克风不可用，已停止转发",
                        "Host microphone unavailable. Forwarding stopped.",
                    )
                    .into(),
                );
            }
        }
    }

    pub(super) fn capture_failed(&mut self, device: CaptureDevice, generation: u32, error: String) {
        match device {
            CaptureDevice::Microphone if generation == self.tools.mic_generation => {
                self.tools.microphone = None;
                if let Some(sid) = self.sid() {
                    self.send(Command::Mic {
                        sid,
                        enabled: false,
                    });
                }
                self.notice = Some(
                    tr(
                        "请检查本机麦克风和录音权限后重试。",
                        "Check the microphone and recording permissions on this computer, then retry.",
                    )
                    .into(),
                );
            }
            #[cfg(windows)]
            CaptureDevice::Camera
                if self.tools.camera_enabled && generation == self.tools.camera_generation =>
            {
                self.stop_camera();
                self.notice = Some(
                    tr(
                        "请检查本机摄像头和使用权限后重试。",
                        "Check the camera and its permissions on this computer, then retry.",
                    )
                    .into(),
                );
            }
            _ => return,
        }
        tracing::warn!(?device, "peripheral stopped: {error}");
    }

    #[cfg(windows)]
    pub(super) fn camera_button(&self, sid: u32, cx: &Context<Self>) -> Option<Button> {
        let action = self.tools.action(Device::Camera, true, self.platform)?;
        let title = if self.tools.camera.is_some() {
            tr(
                "关闭摄像头转发（使用中）",
                "Stop camera forwarding (streaming)",
            )
        } else {
            tr(
                "关闭摄像头转发（待用）",
                "Stop camera forwarding (on standby)",
            )
        };
        let button = toolbar::glass::action(cx, "camera-toolbar", "video", title);
        Some(action.bind(sid, toolbar::glass::selected(button, cx), cx))
    }

    #[cfg(windows)]
    fn start_camera(&mut self, sid: u32) {
        let generation = self.tools.camera_generation.wrapping_add(1).max(1);
        if self
            .controller
            .service
            .command(Command::Camera { sid, generation })
            .is_ok()
        {
            self.tools.camera_generation = generation;
            self.tools.camera_enabled = true;
            self.tools.camera_offer = Some(Offer::Ready);
        }
    }

    #[cfg(windows)]
    fn stop_camera(&mut self) {
        self.tools.camera = None;
        if std::mem::take(&mut self.tools.camera_enabled)
            && let Some(sid) = self.sid()
        {
            self.send(Command::Camera { sid, generation: 0 });
        }
    }

    #[cfg(windows)]
    pub(super) fn camera_status(&mut self, generation: u32, state: CameraState) {
        if generation == 0 {
            self.tools.camera_offer = Offer::camera(state, generation);
            if self.tools.camera_offer != Some(Offer::Ready) {
                self.stop_camera();
            }
            return;
        }
        if !self.tools.camera_enabled || self.tools.camera_generation != generation {
            return;
        }
        match state {
            // A reader can arrive while the video is paused or being remapped.
            // The user already armed this generation on a live picture.
            CameraState::Streaming
                if self.tools.camera.is_none() && self.access.control_ready(self.launch.mode) =>
            {
                let Some(media) = self.media.upgrade() else {
                    return;
                };
                let Some(sid) = self.sid() else { return };
                let controller = self.controller.clone();
                match Camera::start(
                    move |jpeg| controller.service.camera(sid, generation, jpeg.into()),
                    media.capture_error_handler(CaptureDevice::Camera, generation),
                ) {
                    Ok(camera) => self.tools.camera = Some(camera),
                    Err(e) => self.capture_failed(CaptureDevice::Camera, generation, e.to_string()),
                }
            }
            CameraState::Streaming => {}
            CameraState::Ready => self.tools.camera = None,
            _ => {
                self.stop_camera();
                self.tools.camera_offer = Offer::camera(state, generation);
                if self.dock.panel != Some(Panel::More) || self.tools.camera_offer.is_none() {
                    self.notice = Some(
                        tr(
                            "摄像头转发已停止，请在「更多」中检查。",
                            "Camera forwarding stopped. Check More.",
                        )
                        .into(),
                    );
                }
            }
        }
    }

    pub(super) fn gamepad_status(&mut self, state: GamepadSupport) {
        self.tools.gamepad_offer = Offer::gamepad(state);
        if state != GamepadSupport::Ready
            && self.tools.stop_gamepads()
            && (self.dock.panel != Some(Panel::More) || self.tools.gamepad_offer.is_none())
        {
            self.notice = Some(tr("手柄转发已停止", "Gamepad forwarding stopped.").into());
        }
    }

    fn can_capture_input(&self, window: &Window) -> bool {
        self.selected
            && self.interactive()
            && self.access.control_ready(self.launch.mode)
            && !self.settings.video_paused
            && self.tiles.iter().any(Option::is_some)
            && window.is_window_active()
            && window.is_visible()
            && self.focus.is_focused(window)
    }

    pub(super) fn can_lock(&self, window: &Window) -> bool {
        self.access.desktop_control(self.launch.mode, self.platform)
            && self.can_capture_input(window)
    }

    pub(super) fn check_gamepads(&mut self, w: &Window, cx: &mut Context<Self>) {
        // XInput can see a brief native focus change between two GPUI frames.
        #[cfg(windows)]
        if self.tools.gamepads.as_ref().is_some_and(Gamepads::finished) {
            self.tools.gamepads = None;
        }
        if self.tools.gamepad_enabled && self.tools.gamepads.is_none() {
            self.start_input(w, GameInput::Pads, cx);
        }
    }

    pub(super) fn check_mouse(&mut self, w: &Window) {
        let permitted = if self.mouse.capturing() {
            self.can_lock(w)
        } else {
            self.tools.gamepads.is_none() || self.can_capture_input(w)
        };
        if !permitted
            || self.mouse.lock.as_ref().is_some_and(|m| {
                !m.is_active()
                    || !cursor::contains(&self.visible_tiles(w), w.scale_factor(), m.point())
            })
        {
            self.release();
        }
    }

    pub(super) fn start_input(&mut self, w: &Window, kind: GameInput, cx: &mut Context<Self>) {
        let pads = kind == GameInput::Pads;
        if (pads
            && (!self.can_capture_input(w)
                || !self.tools.gamepad_offer.is_some_and(Offer::can_start)
                || self.tools.gamepads.is_some()))
            || (!pads && (!self.can_lock(w) || self.mouse.lock.is_some()))
        {
            return;
        }
        let Some(sid) = self.sid() else { return };
        if let Err(e) = self.open_input(w, sid, kind) {
            if pads {
                if self.tools.gamepad_enabled && e.is::<GamepadFocusLost>() {
                    return;
                }
                self.tools.stop_gamepads();
            } else {
                self.mouse.disarm();
                self.cursor.cancel();
            }
            tracing::warn!("gaming input: {e:#}");
            self.notice = Some(
                if pads {
                    tr(
                        "无法启用手柄，请检查窗口焦点和设备占用",
                        "Cannot start gamepads. Check focus and device availability.",
                    )
                } else {
                    tr(
                        "无法锁定鼠标。请检查窗口焦点和系统对相对指针锁定的支持。",
                        "Mouse lock failed. Check window focus and relative pointer lock support.",
                    )
                }
                .into(),
            );
            cx.notify();
        } else {
            #[cfg(not(windows))]
            if self.mouse.lock.is_some() || self.tools.gamepads.is_some() {
                self.poll_gaming(w, cx);
            }
        }
    }

    fn open_input(&mut self, w: &Window, sid: u32, kind: GameInput) -> anyhow::Result<()> {
        let parent = HasWindowHandle::window_handle(w)?;
        #[cfg(windows)]
        let parent = match parent.as_raw() {
            raw_window_handle::RawWindowHandle::Win32(handle) => handle.hwnd.get(),
            _ => anyhow::bail!("no game HWND"),
        };
        let controller = self.controller.clone();
        let send = move |events| {
            let _ = controller.service.command(Command::Input { sid, events });
        };
        if kind == GameInput::Pads {
            self.tools.gamepads = Some(Gamepads::start(parent, send)?);
            self.tools.gamepad_enabled = true;
            return Ok(());
        }
        let scale = w.scale_factor();
        let visible = self.visible_tiles(w);
        let valid_point = |p| {
            cursor::contains(&visible, scale, p)
                && (self.mouse.game() || !cursor::contains(&self.dock.bounds(), scale, p))
        };
        let pin = if self.mouse.game() {
            let Some(tile) = visible.iter().flatten().next() else {
                return Ok(());
            };
            let [x, y, width, height] = tile.pixels(scale);
            Some([x + width / 2, y + height / 2])
        } else {
            None
        };
        #[cfg(windows)]
        let lock = {
            let Some(point) = pin.or_else(|| {
                crate::gaming::pointer(windows::Win32::Foundation::HWND(parent as _))
                    .filter(|&p| valid_point(p))
            }) else {
                return Ok(());
            };
            MouseLock::new(parent, point, send)?
        };
        #[cfg(not(windows))]
        let lock = {
            #[cfg(target_os = "linux")]
            let pin = pin.filter(|_| !crate::gaming::wayland(&parent));
            if pin.is_none() && hit_test(&visible, w.mouse_position()).is_none() {
                return Ok(());
            }
            // Recheck the native pointer: a queued GPUI move or cursor
            // packet may describe a position that's no longer over video.
            #[cfg(target_os = "linux")]
            let lock = MouseLock::new(
                parent,
                raw_window_handle::HasDisplayHandle::display_handle(w)?,
                &mut self.tools.gaming_display,
                pin,
                scale,
            )?;
            #[cfg(target_os = "macos")]
            let lock = MouseLock::new(parent, pin)?;
            if !valid_point(lock.point()) {
                return Ok(());
            }
            lock
        };
        self.mouse.lock = Some(lock);
        self.pan.stop();
        Ok(())
    }

    // Service only this window's private native queues, with a fresh GPUI
    // activation/focus check each time. No device polling before opt-in.
    #[cfg(not(windows))]
    fn poll_gaming(&mut self, w: &Window, cx: &mut Context<Self>) {
        if self
            .tools
            .gaming_task
            .as_ref()
            .is_some_and(|t| !t.is_ready())
        {
            return;
        }
        self.tools.gaming_task = Some(cx.spawn_in(w, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(4))
                    .await;
                let active = this.update_in(cx, |this, w, cx| {
                    if this.mouse.lock.is_none() && this.tools.gamepads.is_none() {
                        return false;
                    }
                    this.check_mouse(w);
                    if let Err(e) = this.poll_input() {
                        tracing::warn!("gaming input stopped: {e:#}");
                        this.release();
                        this.notice = Some(
                            tr(
                                "游戏输入已停止，请检查窗口焦点和设备。",
                                "Game input stopped. Check focus and connected devices.",
                            )
                            .into(),
                        );
                        cx.notify();
                        return false;
                    }
                    if this.mouse.lock.is_none() && this.tools.gamepads.is_none() {
                        cx.notify();
                        return false;
                    }
                    #[cfg(target_os = "linux")]
                    if this.mouse.lock.is_some() && !this.mouse.game() {
                        // An X11 grab receives button-up on its own connection.
                        this.sync_mouse(false, w, cx);
                    }
                    true
                });
                if !matches!(active, Ok(true)) {
                    break;
                }
            }
        }));
    }

    #[cfg(not(windows))]
    fn poll_input(&mut self) -> anyhow::Result<()> {
        if let Some(mouse) = &mut self.mouse.lock {
            let mut events = mouse.poll()?;
            events.retain(|event| self.mouse.buttons.accept(event));
            if !events.is_empty() {
                if events
                    .iter()
                    .any(|event| matches!(event, InputEvent::MouseButton { down: true, .. }))
                {
                    self.keyboard.interrupt_hold();
                }
                self.input(events);
            }
        }
        if let Some(pads) = &mut self.tools.gamepads
            && let Err(e) = pads.poll()
        {
            if !e.is::<GamepadFocusLost>() {
                // Don't retry a broken backend on every render.
                self.tools.stop_gamepads();
                return Err(e);
            }
            self.release();
        }
        Ok(())
    }
}
