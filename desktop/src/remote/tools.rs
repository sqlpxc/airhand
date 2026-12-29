//! Session-only tools. Each connection needs a fresh clipboard lease; input
//! capture and peripheral forwarding always require a deliberate action.
use super::*;
use crate::gaming::{Gamepads, MouseLock};
use crate::playback::CaptureDevice;
use airhand_link::files::RemoteOffer;
use airhand_player::microphone::Microphone;
use airhand_proto::session::{GamepadSupport, MicState};
use gpui_kit::component::{Disableable, Sizable};
use raw_window_handle::HasWindowHandle;
#[cfg(windows)]
use {airhand_player::camera::Camera, airhand_proto::session::CameraState};

mod menu;
pub(super) use menu::{button, caption, command, divider, grid, link, section_label, setting};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum GameInput {
    Pads,
    Mouse,
}

// Only metadata lives here. Do not broadcast a list to every connected
// computer, or republish OS virtual paths as if they were local files.
struct Selection {
    from: WindowId,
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

    fn pending(cx: &App) -> Option<&Selection> {
        let s = cx.try_global::<Self>()?.0.as_ref()?;
        (cx.try_global::<Foreground>()?.0 != s.from
            && s.since.elapsed() < Self::LIFETIME
            && s.copy.is_current())
        .then_some(s)
    }
}

#[derive(Default)]
pub(super) struct Tools {
    #[cfg(target_os = "macos")]
    receiving: bool,
    mic_available: bool,
    // Independent reports may arrive in any order or change after the
    // other computer installs the driver. Never infer this from local USB.
    usb_missing: [bool; 3],
    microphone: Option<Microphone>,
    mic_generation: u32,
    pads_available: bool,
    pub gamepads: Option<Gamepads>,
    #[cfg(not(windows))]
    gaming_task: Option<Task<()>>,
    #[cfg(target_os = "linux")]
    gaming_display: crate::gaming::Display,
    #[cfg(windows)]
    camera_available: bool,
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

    pub(super) fn capture_active(&self) -> bool {
        #[cfg(windows)]
        if self.camera_enabled {
            return true;
        }
        self.gamepads.is_some() || self.microphone.is_some()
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
        if interactive && self.in_control_mode() {
            actions.extend(self.gamepad_button(sid, stop_only, cx));
            if self.tools.mic_available && (!stop_only || self.tools.microphone.is_some()) {
                let on = self.tools.microphone.is_some();
                actions.push(
                    help(
                        command(
                            cx,
                            "mic",
                            "mic",
                            if on {
                                tr("关闭麦克风", "Stop mic")
                            } else {
                                tr("转发麦克风", "Forward mic")
                            },
                            on,
                        )
                        .toggled(on),
                        tr(
                            "默认麦克风，失焦自动关闭",
                            "Default mic · stops on focus loss",
                        ),
                        cx,
                    )
                    .on_click(cx.listener(move |this, _, w, cx| {
                        w.focus(&this.focus, cx);
                        if this.tools.microphone.is_some() {
                            this.stop_mic();
                        } else if this.sid() == Some(sid)
                            && this.tools.mic_available
                            && this.interactive()
                            && w.is_window_active()
                        {
                            this.start_mic(sid);
                        }
                        cx.notify();
                    })),
                );
            }
            #[cfg(windows)]
            if self.tools.camera_available && (!stop_only || self.tools.camera_enabled) {
                let title = match (self.tools.camera_enabled, self.tools.camera.is_some()) {
                    (false, _) => tr("转发摄像头", "Forward camera"),
                    (true, false) => tr("摄像头待用", "Camera armed"),
                    (true, true) => tr("关闭摄像头", "Stop camera"),
                };
                actions.push(
                    help(
                        command(cx, "camera", "video", title, self.tools.camera_enabled)
                            .toggled(self.tools.camera_enabled),
                        tr(
                            "首个摄像头按需启用，失焦关闭",
                            "First camera on demand. Stops on focus loss.",
                        ),
                        cx,
                    )
                    .on_click(cx.listener(move |this, _, w, cx| {
                        w.focus(&this.focus, cx);
                        if this.tools.camera_enabled {
                            this.stop_camera();
                        } else if this.sid() == Some(sid)
                            && this.tools.camera_available
                            && this.interactive()
                            && w.is_window_active()
                        {
                            let generation = this.tools.camera_generation.wrapping_add(1).max(1);
                            if this
                                .controller
                                .service
                                .command(Command::Camera { sid, generation })
                                .is_ok()
                            {
                                this.tools.camera_generation = generation;
                                this.tools.camera_enabled = true;
                            }
                        }
                        cx.notify();
                    })),
                );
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
        if self.view_only {
            return panel;
        }
        let screens = self
            .display_button(sid, cx)
            .into_iter()
            .chain(self.annotation_button(sid, cx))
            .collect();
        menu::group(panel, tr("屏幕工具", "Screen tools"), screens)
            .when(!interactive, |p| {
                p.child(caption(tr(
                    "等待画面后即可使用输入和共享工具",
                    "Input and sharing require a live picture.",
                )).px_2())
            })
            .when(
                self.platform == Some(Platform::Windows)
                    && self.in_control_mode()
                    && self.tools.usb_missing.contains(&true),
                |p| {
                    p.child(caption(tr(
                        "外设转发需在对方电脑的「设置 → 组件」安装 usbip-win2。",
                        "For device forwarding, install usbip-win2 on the remote PC under Settings → Components.",
                    )).px_2().py_1())
                },
            )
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

    pub(super) fn leave_clipboard(&mut self, from: WindowId, cx: &mut Context<Self>) {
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

    pub(super) fn stop_sharing(&mut self) {
        self.disable_clipboard();
        self.stop_capture();
    }

    pub(super) fn stop_capture(&mut self) {
        self.stop_mic();
        #[cfg(windows)]
        self.stop_camera();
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
        if self.tools.microphone.take().is_some()
            && let Some(sid) = self.sid()
        {
            self.send(Command::Mic {
                sid,
                enabled: false,
            });
        }
    }

    pub(super) fn mic_status(&mut self, state: MicState) {
        self.tools.usb_missing[0] = state == MicState::NoDriver;
        self.tools.mic_available = state == MicState::Ready
            || (self.tools.microphone.is_some() && state == MicState::Preparing);
        if !self.tools.mic_available && self.tools.microphone.is_some() {
            self.stop_mic();
            self.notice = Some(
                tr(
                    "对方麦克风不可用，已停止转发",
                    "Microphone forwarding stopped. Remote input unavailable.",
                )
                .into(),
            );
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
                        "麦克风不可用，请检查录音设备和权限",
                        "Check microphone access and the recording device.",
                    )
                    .into(),
                );
            }
            #[cfg(windows)]
            CaptureDevice::Camera if generation == self.tools.camera_generation => {
                self.stop_camera();
                self.notice = Some(
                    tr(
                        "摄像头不可用，请检查视频设备和权限",
                        "Check camera access and the video device.",
                    )
                    .into(),
                );
            }
            _ => return,
        }
        tracing::warn!(?device, "peripheral stopped: {error}");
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
            self.tools.usb_missing[1] = state == CameraState::NoDriver;
            self.tools.camera_available = state == CameraState::Available;
            if !self.tools.camera_available {
                self.stop_camera();
            }
            return;
        }
        if !self.tools.camera_enabled || self.tools.camera_generation != generation {
            return;
        }
        match state {
            CameraState::Streaming if self.tools.camera.is_none() && self.interactive() => {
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
                self.notice = Some(
                    tr(
                        "对方虚拟摄像头未就绪，已停止转发",
                        "Camera forwarding stopped. Remote virtual camera not ready.",
                    )
                    .into(),
                );
            }
        }
    }

    pub(super) fn gamepad_status(&mut self, state: GamepadSupport) {
        self.tools.usb_missing[2] = state == GamepadSupport::NoDriver;
        self.tools.pads_available = matches!(state, GamepadSupport::Ready | GamepadSupport::Failed);
        if state != GamepadSupport::Ready && self.tools.gamepads.take().is_some() {
            self.notice = Some(
                tr(
                    "对方未能连接手柄，请检查驱动",
                    "Gamepad connection failed. Check the remote driver.",
                )
                .into(),
            );
        }
    }

    fn gamepad_button(&self, sid: u32, stop_only: bool, cx: &mut Context<Self>) -> Option<Button> {
        if self.tools.pads_available && (!stop_only || self.tools.gamepads.is_some()) {
            let pads = self.tools.gamepads.is_some();
            return Some(
                help(
                    command(
                        cx,
                        "gamepad",
                        "gamepad-2",
                        if pads {
                            tr("停用手柄", "Stop gamepad")
                        } else {
                            tr("转发手柄", "Forward gamepad")
                        },
                        pads,
                    )
                    .toggled(pads),
                    tr(
                        "手柄和振动，失焦或 Esc 停用",
                        "Gamepad & rumble · Esc or blur stops",
                    ),
                    cx,
                )
                .on_click(cx.listener(move |this, _, w, cx| {
                    if this.sid() != Some(sid) {
                        return;
                    }
                    w.focus(&this.focus, cx);
                    // A Stop click queued before focus loss must not become
                    // a fresh grant just because blur already dropped it.
                    if pads {
                        this.tools.gamepads = None;
                    } else {
                        this.start_input(w, GameInput::Pads, cx);
                    }
                    cx.notify();
                })),
            );
        }
        None
    }

    fn can_game(&self, window: &Window) -> bool {
        self.interactive()
            && self.launch.mode == ConnectionMode::Control
            && !self.settings.video_paused
            && self.tiles.iter().any(Option::is_some)
            && window.is_window_active()
            && window.is_visible()
            && self.focus.is_focused(window)
    }

    pub(super) fn can_lock(&self, window: &Window) -> bool {
        self.access.desktop_control(self.launch.mode, self.platform) && self.can_game(window)
    }

    pub(super) fn check_mouse(&mut self, w: &Window) {
        let permitted = if self.mouse.capturing() {
            self.can_lock(w)
        } else {
            self.tools.gamepads.is_none() || self.can_game(w)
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
            && (!self.can_game(w) || !self.tools.pads_available || self.tools.gamepads.is_some()))
            || (!pads && (!self.can_lock(w) || self.mouse.lock.is_some()))
        {
            return;
        }
        let Some(sid) = self.sid() else { return };
        if let Err(e) = self.open_input(w, sid, kind) {
            if !pads {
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
                self.input(events);
            }
        }
        if let Some(pads) = &mut self.tools.gamepads {
            pads.poll()?;
        }
        Ok(())
    }
}
