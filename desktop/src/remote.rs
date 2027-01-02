//! One window per session. The hub may focus an existing window, but never
//! shares its pairing, retry, input focus or decoder queues with another one.
use std::sync::Arc;
use std::time::Duration;

use airhand_link::controller::{Command, NoticeView, SessionEvent, policy};
use airhand_link::{Problem, ServerState, tasks::OwnedTask};
use airhand_proto::MAX_STREAMS;
use airhand_proto::session::{
    ApplicationState, Codec, ExtensionState, InputEvent, Platform, PrivacyState, QualitySettings,
    SystemAction,
};
use gpui_kit::component::{
    button::{Button, ButtonVariants},
    input::{Input, InputEvent as FieldEvent, InputState},
};
use gpui_kit::{prelude::*, *};

use crate::controller::{Connection, Controller};
use crate::input::{self, Keyboard};
use crate::launch::{self, ConnectionMode, SessionLaunch};
use crate::playback::{Media, SessionUpdate, Surface};
use crate::terminal::{self, Terminal};
use crate::ui::*;
use crate::video_quality;
use crate::workspace::{self, Workspace};

mod annotation;
mod application;
mod controls;
mod cursor;
mod display;
mod drag;
mod keymap;
mod layout;
#[cfg(any(windows, target_os = "macos"))]
mod manager;
mod mouse;
mod notices;
mod outputs;
mod pan;
mod performance;
mod popout;
mod quality;
mod toolbar;
use toolbar::Panel;
pub(crate) use toolbar::Toolbar;
mod tools;
mod video;
use layout::{DisplayMap, Tiles, VideoRect, hit_test};

// A deliberate switch to a *different* Airhand window ends clipboard sharing.
// Switching to Explorer/Finder must still allow the actual file copy/paste.
pub struct Foreground(pub WindowId);
impl Global for Foreground {}

enum Phase {
    Connecting,
    Pairing(bool),
    Failed(Problem),
    Live,
}

// Accept both the raw clipboard value and the grouped code shown on the host.
// This filter allows partial edits; parse_pairing validates the complete code.
fn pairing_edit(value: &str) -> bool {
    value.len() <= 16
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || b.is_ascii_whitespace() || b == b'-')
        && value.bytes().filter(u8::is_ascii_digit).count() <= airhand_proto::PAIRING_DIGITS
}

pub struct Remote {
    launch: SessionLaunch,
    settings: QualitySettings,
    fit_stream: quality::FitStream,
    encoder: Option<String>,
    host_codecs: Vec<Codec>,
    platform: Option<Platform>,
    actions: Vec<SystemAction>,
    dock: toolbar::Dock,
    key_editor: keymap::Editor,
    keymaps: Arc<input::mapping::Keymaps>,
    tools: tools::Tools,
    annotation: annotation::Drawing,
    display: display::Controls,
    workspace: Entity<Workspace>,
    controller: Arc<Controller>,
    phase: Phase,
    pairing: Entity<InputState>,
    focus: FocusHandle,
    updates: Option<Task<()>>,
    connection: Option<Connection>,
    media: std::sync::Weak<Media>,
    surfaces: [Option<Surface>; MAX_STREAMS as usize],
    tiles: Tiles,
    pan: pan::Pan,
    terminal: Option<Terminal>,
    #[cfg(any(windows, target_os = "macos"))]
    manager: Option<Entity<manager::Manager>>,
    #[cfg(any(windows, target_os = "macos"))]
    resume_files: Option<manager::Resume>,
    terminal_name: Option<Entity<InputState>>,
    keyboard: Keyboard,
    cursor: cursor::Cursor,
    mouse: mouse::Mouse,
    screens: DisplayMap,
    popouts: popout::Popouts,
    drag_client: Option<drag::Client>,
    preferred_display: Option<String>,
    stitch: bool,
    apps: application::Applications,
    extension: Option<controls::Extension>,
    access: controls::Access,
    view_only: bool,
    privacy: Option<PrivacyState>,
    host_mute: Option<bool>,
    visible: bool,
    notice: Option<String>,
    host_notices: notices::HostNotices,
    performance: performance::Report,
    waiting: bool,
}

impl Remote {
    pub fn new(
        launch: SessionLaunch,
        controller: Arc<Controller>,
        workspace: Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let pairing = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder(tr("6 位配对码", "6-digit pairing code"))
                .validate(|value, _| pairing_edit(value))
        });
        cx.subscribe_in(&pairing, window, |this, _, e: &FieldEvent, window, cx| {
            if matches!(e, FieldEvent::PressEnter { .. }) {
                this.pair(window, cx);
            }
        })
        .detach();
        let id = window.window_handle().window_id();
        cx.observe_global::<Foreground>(move |this, cx| {
            if cx.global::<Foreground>().0 != id {
                this.leave_clipboard(id, cx);
                this.stop_capture();
                cx.notify();
            }
        })
        .detach();
        cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() {
                this.key_editor.cancel_recording();
                this.access.cancel_confirmation();
                if let Some(terminal) = &mut this.terminal {
                    terminal.cancel_confirmation();
                    if this.terminal_name.take().is_some() {
                        window.focus(&this.focus, cx);
                    }
                }
                this.stop_annotation();
                this.release();
                this.stop_capture();
                this.dock.cancel_interaction();
            } else {
                cx.set_global(Foreground(window.window_handle().window_id()));
            }
            cx.notify();
        })
        .detach();
        cx.observe_window_bounds(window, |this, window, cx| {
            this.drag_client = drag::Client::new(window);
            if let Some(term) = &mut this.terminal {
                term.measure_window(window, cx);
            }
            this.schedule_stream_fit(window, cx);
        })
        .detach();
        cx.observe_window_visibility(window, |this, visibility, w, _| {
            this.drag_client = drag::Client::new(w);
            this.visible = visibility.is_visible();
            if !this.visible {
                this.release();
                this.stop_capture();
            }
            this.refresh_visibility(None);
        })
        .detach();
        let focus = cx.focus_handle();
        cx.observe_global::<crate::preferences::Shortcuts>(|this, cx| {
            this.keymaps = cx.global::<crate::preferences::Shortcuts>().0.clone();
            cx.notify();
        })
        .detach();
        cx.on_focus(&focus, window, |this, _, cx| {
            this.keyboard.resume_shortcuts();
            cx.notify();
        })
        .detach();
        cx.on_blur(&focus, window, |this, _, _| this.release())
            .detach();
        // Closing through the window manager bypasses the disconnect button.
        // Revoke captures and outputs before the network task finishes.
        cx.on_release(|this, _| {
            this.release();
            this.stop_sharing();
            this.stop_screen();
            if let Some(media) = this.media.upgrade() {
                media.set_audio(false);
                for stream in 0..MAX_STREAMS {
                    media.stop_decoder(stream);
                }
            }
        })
        .detach();
        let mut this = Self {
            settings: launch.options(None).settings,
            fit_stream: Default::default(),
            encoder: None,
            host_codecs: Vec::new(),
            platform: None,
            actions: Vec::new(),
            dock: toolbar::Dock::new(window, cx),
            key_editor: Default::default(),
            keymaps: cx.global::<crate::preferences::Shortcuts>().0.clone(),
            tools: Default::default(),
            annotation: Default::default(),
            display: Default::default(),
            terminal: (launch.mode == ConnectionMode::Terminal).then(Terminal::new),
            #[cfg(any(windows, target_os = "macos"))]
            manager: None,
            #[cfg(any(windows, target_os = "macos"))]
            resume_files: None,
            terminal_name: None,
            access: Default::default(),
            view_only: launch.mode == ConnectionMode::Watch,
            mouse: mouse::Mouse::new(launch.session.mouse),
            launch,
            controller,
            workspace,
            pairing,
            focus,
            phase: Phase::Connecting,
            updates: None,
            connection: None,
            media: Default::default(),
            surfaces: Default::default(),
            tiles: Default::default(),
            pan: Default::default(),
            keyboard: Keyboard::default(),
            cursor: Default::default(),
            screens: DisplayMap::default(),
            popouts: Default::default(),
            drag_client: drag::Client::new(window),
            preferred_display: None,
            stitch: false,
            apps: Default::default(),
            extension: None,
            privacy: None,
            host_mute: None,
            visible: window.is_visible(),
            notice: None,
            host_notices: Default::default(),
            performance: Default::default(),
            waiting: false,
        };
        this.connect(None, false, window, cx);
        this
    }

    pub fn reusable(&self, device: &airhand_profile::Device, mode: ConnectionMode) -> bool {
        let target = &self.launch.device;
        let key = self
            .connection
            .as_ref()
            .map(|c| c.info.host_key.as_str())
            .or(target.host_key.as_deref());
        !matches!(self.phase, Phase::Failed(_))
            && self.launch.mode == mode
            && target.same_target(device)
            && device.host_key.as_deref() == key
            && self.access.reusable(mode, self.view_only)
    }

    fn sid(&self) -> Option<u32> {
        self.connection.as_ref().map(|conn| conn.info.sid)
    }

    fn send(&self, command: Command) {
        if let Err(e) = self.controller.service.command(command) {
            tracing::debug!("session command: {e}");
        }
    }

    fn pair(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.phase, Phase::Pairing(_)) {
            return;
        }
        let Some(code) = airhand_proto::parse_pairing(&self.pairing.read(cx).value()) else {
            self.notice = Some(
                tr(
                    "请输入完整的 6 位配对码。",
                    "Enter all six digits of the pairing code.",
                )
                .into(),
            );
            cx.notify();
            return;
        };
        self.pairing
            .update(cx, |field, cx| field.set_value("", window, cx));
        self.connect(Some(code), false, window, cx);
    }

    fn close_media(&mut self, window: &mut Window) {
        #[cfg(any(windows, target_os = "macos"))]
        {
            // The old channel and its grants never cross a connection boundary.
            self.manager = None;
        }
        self.stop_annotation();
        self.annotation = Default::default();
        self.display = Default::default();
        self.release();
        self.cursor = Default::default();
        self.stop_sharing();
        self.stop_screen();
        if self.connection.take().is_some() {
            window.set_background_appearance(glass_appearance());
        }
        let previous = self.launch.mode;
        self.access.reset(&mut self.launch.mode);
        self.view_only = self.launch.mode == ConnectionMode::Watch;
        if previous != self.launch.mode {
            self.update_title(window);
        }
        self.clear_video(window);
        self.media = Default::default();
        self.apps = Default::default();
        self.key_editor = Default::default();
        self.dock.reset(window);
        self.terminal_name = None;
        self.fit_stream = Default::default();
    }

    fn connect(
        &mut self,
        pairing: Option<String>,
        automatic: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let retrying = automatic || matches!(self.phase, Phase::Failed(_));
        self.updates = None;
        self.close_media(window);
        self.phase = Phase::Connecting;
        self.waiting = false;
        self.notice = None;
        #[cfg(any(windows, target_os = "macos"))]
        if !automatic {
            // Never resume through a new pairing, an explicit retry after a
            // failed handshake or a change of the trusted host identity.
            self.resume_files = None;
        } else if let Some(resume) = &self.resume_files {
            self.notice = resume.notice();
        }
        self.host_notices = Default::default();
        self.performance = Default::default();
        self.settings = self.launch.options(None).settings;
        self.encoder = None;
        self.host_codecs.clear();
        self.platform = None;
        self.actions.clear();
        self.extension = None;
        self.tools = Default::default();
        self.screens = DisplayMap::default();
        self.privacy = None;
        self.host_mute = None;
        window.focus(&self.focus, cx);
        cx.notify();
        let (media, inbox) = Media::channel(1024);
        self.media = Arc::downgrade(&media);
        if self.launch.mode.has_video()
            && self.launch.mode != ConnectionMode::Application
            && !self.start_stream(0, None, window)
        {
            return;
        }
        let controller = self.controller.clone();
        let mut launch = self.launch.clone();
        let route = (retrying && !launch.device.is_lan()).then(|| {
            let target = launch.device.clone();
            let fallback = launch.route;
            self.workspace.update(cx, |state, cx| {
                state.edit(cx, move |p| Ok(p.reconnect_route(&target, fallback)))
            })
        });
        let (waiting, mut wait) = tokio::sync::watch::channel(false);
        let mut state = controller.state.clone();
        // The first hello or media packet can arrive before connect() returns.
        // Do not handle any queued events until we own the corresponding sid.
        self.updates = Some(cx.spawn_in(window, async move |this, cx| {
            if let Some(route) = route {
                launch.route = route.await.unwrap_or(launch.route);
            }
            let mut connect = OwnedTask(tokio::spawn(async move {
                let result = controller
                    .connect(&launch, pairing, automatic, media.clone(), |offline| {
                        waiting.send_replace(offline);
                    })
                    .await;
                if result.is_ok() && launch.audio_enabled() {
                    media.set_audio(true);
                }
                result
            }));
            let result = loop {
                tokio::select! {
                    biased;
                    result = &mut connect.0 => break result.unwrap_or_else(|e| Err(Problem::failed(e))),
                    Ok(()) = wait.changed() => {
                        let offline = *wait.borrow_and_update();
                        if this.update(cx, |view, cx| { view.waiting = offline; cx.notify(); }).is_err() { return }
                    }
                    Ok(()) = state.changed() => {
                        if this.update(cx, |_, cx| cx.notify()).is_err() { return }
                    }
                }
            };
            let live = this.update_in(cx, |view, window, cx| {
                view.connected(result, window, cx);
                view.connection.is_some()
            });
            if !matches!(live, Ok(true)) {
                return;
            }
            loop {
                let update = inbox.next().await;
                let active = this.update_in(cx, |view, window, cx| {
                    view.handle_update(update, window, cx);
                    view.connection.is_some()
                });
                if !matches!(active, Ok(true)) { return }
            }
        }));
    }

    fn connected(
        &mut self,
        result: Result<Connection, Problem>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.notify();
        let connection = match result {
            Ok(c) => c,
            Err(error) => {
                #[cfg(any(windows, target_os = "macos"))]
                if self.resume_files.take().is_some() {
                    self.notice = None;
                }
                self.close_media(window);
                self.phase = match error {
                    Problem::PairingRequired | Problem::PairingFailed => {
                        cx.focus_view(&self.pairing, window);
                        Phase::Pairing(error == Problem::PairingFailed)
                    }
                    e => Phase::Failed(e),
                };
                return;
            }
        };
        let info = &connection.info;
        let sid = info.sid;
        #[cfg(any(windows, target_os = "macos"))]
        if self.launch.mode == ConnectionMode::Files {
            let resume = self
                .resume_files
                .take()
                .filter(|r| r.matches(&info.host_key));
            self.notice = None;
            let Some(channel) = self.controller.service.file_manager(sid) else {
                self.close_media(window);
                self.phase = Phase::Failed(Problem::NoSession);
                return;
            };
            self.manager = Some(cx.new(|cx| manager::Manager::new(channel, resume, window, cx)));
        }
        let target = &mut self.launch.device;
        let save = self.workspace.update(cx, |state, cx| {
            let (device, session) = (target.clone(), info.clone());
            state.edit(cx, move |p| workspace::remember(p, &device, &session))
        });
        cx.spawn(async move |this, cx| {
            if let Err(e) = save.await {
                tracing::warn!("cannot save paired device: {e:#}");
                let _ = this.update(cx, |this, cx| {
                    if this.sid() == Some(sid) {
                        this.notice = Some(tr(
                            "已连接，但未能保存设备，请检查本机资料。",
                            "Connected, but the device could not be saved. Check local storage.",
                        ).into());
                        cx.notify();
                    }
                });
            }
        })
        .detach();
        target.resume = info.resume;
        target.host_key = Some(info.host_key.clone());
        target.name = info.host_name.clone();
        target.os.clone_from(&info.host_os);
        self.update_title(window);
        self.connection = Some(connection);
        // The prompt uses glass, but video and terminals must not composite
        // the desktop or give up subpixel text during a live session.
        let appearance = WindowBackgroundAppearance::Opaque;
        #[cfg(target_os = "linux")]
        let appearance = if matches!(
            raw_window_handle::HasWindowHandle::window_handle(window).map(|h| h.as_raw()),
            Ok(raw_window_handle::RawWindowHandle::Wayland(_))
        ) {
            WindowBackgroundAppearance::Transparent
        } else {
            appearance
        };
        if self.launch.mode != ConnectionMode::Files {
            window.set_background_appearance(appearance);
        }
        self.phase = Phase::Live;
        self.view_only = self.launch.mode == ConnectionMode::Watch;
        self.refresh_visibility(None);
        // The file manager owns its own local keyboard shortcuts and focus.
        if self.launch.mode != ConnectionMode::Files {
            window.focus(&self.focus, cx);
        }
        if let Some(term) = &mut self.terminal {
            term.measure_window(window, cx);
            for command in term.start(sid) {
                self.send(command)
            }
        }
    }

    fn handle_update(
        &mut self,
        update: SessionUpdate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(sid) = self.sid() else { return };
        // The standalone manager owns the file stream. Other host reports
        // cannot arm an input device, change audio or create a video surface.
        if self.launch.mode == ConnectionMode::Files {
            if let SessionUpdate::Event(event) = update {
                match *event {
                    closed @ SessionEvent::Closed { .. } => self.event(closed, window, cx),
                    SessionEvent::ViewOnly { on: true, .. }
                    | SessionEvent::ViewOnly { locked: true, .. } => {
                        self.close_media(window);
                        self.phase = Phase::Failed(Problem::HostEnded);
                    }
                    _ => return,
                }
                cx.notify();
            }
            return;
        }
        match update {
            SessionUpdate::Event(event) => {
                if let Some(term) = &mut self.terminal {
                    for command in term.event(sid, &event) {
                        self.send(command);
                    }
                }
                self.event(*event, window, cx);
            }
            SessionUpdate::RequestKeyframe(stream, slot) => {
                if self.surfaces[stream as usize]
                    .as_ref()
                    .is_some_and(|s| s.owns(&slot))
                {
                    self.send(Command::Keyframe { sid, stream });
                }
            }
            SessionUpdate::UnsupportedCodec(stream, slot, failure) => {
                if self.surfaces[stream as usize]
                    .as_ref()
                    .is_some_and(|s| s.owns(&slot))
                    && video_quality::fallback_for(&mut self.settings, failure)
                {
                    self.notice = Some(if self.settings.codec == Codec::Riv {
                        tr(
                            "视频层解码失败，切换至 RIV 无损桌面",
                            "Video decode failed. Using lossless RIV.",
                        )
                        .into()
                    } else {
                        format!(
                            "{} {}",
                            video_quality::codec_name(failure.codec),
                            tr("解码失败，切换至 H.264", "decode failed. Using H.264.")
                        )
                    });
                    self.send_settings(sid);
                }
            }
            SessionUpdate::CaptureFailed {
                device,
                generation,
                error,
            } => {
                self.capture_failed(device, generation, error);
            }
            SessionUpdate::Cursor { packet, .. } => self.cursor_packet(packet, window, cx),
            SessionUpdate::OutputChanged { stream, joined } => {
                self.refresh_visibility(joined.then_some(stream))
            }
            SessionUpdate::AudioOutputFailed(generation) => {
                if !self.media.upgrade().is_some_and(|m| m.audio(generation)) {
                    return;
                }
                self.sound(sid, false);
                self.notice = Some(
                    tr(
                        "本机音频设备不可用，请恢复设备后点击声音按钮重试。",
                        "Audio unavailable. Restore the device and turn sound back on to retry.",
                    )
                    .into(),
                );
            }
            SessionUpdate::PictureReady(stream, slot) => {
                if let Some(surface) = &mut self.surfaces[stream as usize] {
                    surface.receive(slot, window);
                    if self.launch.session.auto_fullscreen
                        && surface.picture.is_some()
                        && self.launch.take_fullscreen(
                            window.is_window_active() && window.is_visible(),
                            window.is_fullscreen(),
                        )
                    {
                        window.toggle_fullscreen();
                    }
                }
            }
            SessionUpdate::Backdrop(stream, slot, mask, colors) => {
                if !self.surfaces[stream as usize]
                    .as_mut()
                    .is_some_and(|s| s.accept_backdrop(&slot, mask, colors))
                {
                    return;
                }
            }
        }
        cx.notify();
    }

    fn event(&mut self, event: SessionEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            SessionEvent::Hello {
                displays,
                shown,
                max_streams,
                codecs,
                platform,
                actions,
                ..
            } => {
                let before = self.stream_settings();
                self.host_codecs = codecs;
                if self.terminal.is_none() {
                    video_quality::fit_host(&mut self.settings, &self.host_codecs);
                    #[cfg(target_os = "linux")]
                    {
                        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
                        // GPUI owns the native Wayland pointer and enter serial.
                        // Ask the host to draw its own shape instead of silently
                        // losing the cursor or touching an unrelated X display.
                        if self.platform.is_none()
                            && matches!(
                                self.launch.mode,
                                ConnectionMode::Control | ConnectionMode::Watch
                            )
                            && matches!(
                                HasWindowHandle::window_handle(window).map(|h| h.as_raw()),
                                Ok(RawWindowHandle::Wayland(_))
                            )
                        {
                            self.settings.draw_cursor = true;
                        }
                    }
                }
                self.platform = Some(platform);
                self.actions = actions;
                if platform == Platform::Ios {
                    self.access_report(true, true, window);
                }
                let limit = if self.launch.mode == ConnectionMode::Extend {
                    1
                } else {
                    max_streams
                };
                self.set_screens(DisplayMap::new(displays, shown, limit), window);
                self.sync_stream_settings(before, window);
            }
            SessionEvent::Displays { displays, shown } => {
                let before = self.stream_settings();
                self.set_screens(DisplayMap::new(displays, shown, self.screens.limit), window);
                self.sync_stream_settings(before, window);
            }
            SessionEvent::ViewOnly { on, locked } => self.access_report(on, locked, window),
            SessionEvent::Encoder {
                stream: 0,
                name,
                hardware,
                width,
                height,
                ..
            } => {
                let kind = if hardware {
                    tr("硬件", "Hardware")
                } else {
                    tr("软件", "Software")
                };
                self.encoder = Some(format!("{kind} · {name} · {width}×{height}"));
            }
            SessionEvent::FileError { name, .. } => {
                self.notice = Some(format!(
                    "{} {name}",
                    tr("文件传输失败：", "File transfer failed:")
                ));
            }
            SessionEvent::Mic { state, .. } if !self.view_only => self.mic_status(state),
            SessionEvent::Annotation { generation } if !self.view_only => {
                self.annotation_status(generation)
            }
            SessionEvent::VirtualDisplay { status } if !self.view_only => {
                self.display_status(status, window, cx)
            }
            SessionEvent::VirtualLayout { status } if !self.view_only => {
                self.layout_status(status, window, cx)
            }
            #[cfg(windows)]
            SessionEvent::Camera { generation, state } if !self.view_only => {
                self.camera_status(generation, state)
            }
            SessionEvent::Gamepad { state, .. } if !self.view_only => self.gamepad_status(state),
            SessionEvent::Rumble { pad, large, small } => {
                if let Some(pads) = &self.tools.gamepads {
                    pads.rumble(pad, large, small);
                }
            }
            SessionEvent::Privacy { state, .. } if !self.view_only => {
                if self.privacy != Some(state) {
                    self.stop_annotation();
                }
                self.privacy = Some(state);
                if matches!(
                    state,
                    PrivacyState::Failed | PrivacyState::Unavailable | PrivacyState::NotAllowed
                ) && self.launch.mode == ConnectionMode::Control
                    && self.launch.device.auto_privacy
                {
                    self.notice = Some(
                        tr(
                            "未能开启防窥，对方仍可看见画面",
                            "Privacy mode failed. The remote screen is still visible.",
                        )
                        .into(),
                    );
                }
            }
            SessionEvent::HostMute { on, failed } if self.in_control_mode() => {
                // The first status is also the capability advertisement. Never
                // retry a refusal in response to a status update.
                let first = self.host_mute.replace(on).is_none();
                if failed {
                    self.notice = Some(
                        tr(
                            "未能更改对方扬声器静音状态",
                            "Could not change remote speaker mute.",
                        )
                        .into(),
                    );
                } else if first
                    && !on
                    && self.launch.device.auto_host_mute
                    && let Some(sid) = self.sid()
                {
                    self.send(Command::HostMute { sid, on: true });
                }
            }
            SessionEvent::Extension {
                state,
                landscape,
                shared,
                position,
            } if self.launch.mode == ConnectionMode::Extend => {
                if state != ExtensionState::On {
                    self.release();
                    self.stop_sharing();
                } else {
                    self.launch.confirm_extension(landscape, position);
                }
                self.extension = Some(controls::Extension {
                    state,
                    landscape,
                    shared,
                    position,
                });
            }
            SessionEvent::Applications {
                state,
                windows,
                first_seq,
            } if self.launch.mode == ConnectionMode::Application => {
                self.applications_event(state, windows, first_seq, window, cx)
            }
            SessionEvent::Stats {
                fps,
                rtt_ms,
                direct,
                jitter_ms,
                kbps,
                stall_pct,
                width,
                height,
                route,
                ..
            } => {
                self.check_screen();
                self.check_mouse(window);
                let path = if self.launch.device.is_lan() {
                    tr("局域网", "LAN")
                } else if direct {
                    tr("直连", "Direct")
                } else {
                    tr("中转", "Relay")
                };
                self.dock.stats = Some(toolbar::LinkStats { path, fps, rtt_ms });
                if self.terminal.is_none() {
                    self.performance.update(
                        self.media.upgrade(),
                        performance::Sample {
                            path,
                            route,
                            fps,
                            kbps,
                            rtt_ms,
                            jitter_ms,
                            stall_pct,
                            width,
                            height,
                            lan: self.launch.device.is_lan(),
                            #[cfg(windows)]
                            gpu: self.surfaces[0].as_ref().and_then(Surface::gpu),
                            #[cfg(not(windows))]
                            gpu: None,
                        },
                    );
                }
            }
            SessionEvent::Notice { notice } => self.host_notices.update(notice),
            SessionEvent::Closed { reason, recovery } => {
                #[cfg(any(windows, target_os = "macos"))]
                if matches!(recovery, policy::Retry::After { .. })
                    && let (Some(manager), Some(connection)) = (&self.manager, &self.connection)
                {
                    self.resume_files = Some(
                        manager.update(cx, |m, _| m.suspend(connection.info.host_key.clone())),
                    );
                    self.notice = self.resume_files.as_ref().and_then(manager::Resume::notice);
                }
                self.close_media(window);
                if let policy::Retry::After { delay_ms, .. } = recovery {
                    // A scheduled reconnect still owns its window. Don't offer
                    // a competing manual retry or open another one in the gap.
                    self.waiting = false;
                    self.phase = Phase::Connecting;
                    self.updates = Some(cx.spawn_in(window, async move |this, cx| {
                        cx.background_executor()
                            .timer(Duration::from_millis(delay_ms))
                            .await;
                        let _ = this
                            .update_in(cx, |view, window, cx| view.connect(None, true, window, cx));
                    }));
                } else {
                    self.phase = Phase::Failed(reason);
                }
            }
            _ => (),
        }
    }

    fn update_title(&self, window: &mut Window) {
        window.set_window_title(&self.launch.window_title());
    }

    fn in_control_mode(&self) -> bool {
        self.launch.mode == ConnectionMode::Control && !self.view_only
    }

    fn interactive(&self) -> bool {
        self.connection.is_some()
            && !self.annotation.active()
            && controls::input_allowed(
                self.launch.mode,
                self.platform,
                self.view_only,
                self.apps.state,
                self.extension.as_ref().map(|e| e.state),
            )
            && self.surfaces.iter().flatten().any(|s| s.picture.is_some())
    }

    fn keyboard_ready(&self) -> bool {
        self.interactive() && self.apps.state != Some(ApplicationState::Inactive)
    }

    fn input(&self, events: Vec<InputEvent>) {
        if !events.is_empty()
            && self.interactive()
            && let Some(sid) = self.sid()
        {
            self.send(Command::Input { sid, events });
        }
    }

    fn release(&mut self) {
        self.pan.stop();
        self.cursor.cancel();
        if let Some(sid) = self.sid()
            && let Some(term) = &self.terminal
            && let Some(command) = term.release_pointer(sid)
        {
            self.send(command);
        }
        self.release_mouse();
        self.tools.gamepads = None;
        let events = self.keyboard.release();
        if let Some(sid) = self.sid()
            && self.launch.mode.has_video()
            && !self.view_only
        {
            self.send(Command::Input { sid, events });
        }
    }

    fn paste(&mut self, sid: u32, window: &mut Window, cx: &mut Context<Self>) {
        // In particular do not even *read* the local clipboard while waiting
        // for a picture, shell/replay, window activation or host permission.
        if self.sid() != Some(sid)
            || !window.is_window_active()
            || self.view_only
            || !(self.keyboard_ready()
                || self.terminal.as_ref().is_some_and(|t| t.accepts_input(sid)))
        {
            return;
        }
        self.release();
        window.focus(&self.focus, cx);
        if let Some(text) = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .filter(|t| !t.is_empty())
        {
            if let Some(term) = &mut self.terminal {
                if let Some(command) = term.paste(sid, &text) {
                    self.send(command);
                }
            } else if text.len() > 32 * 1024 {
                self.notice = Some(
                    tr(
                        "文本超过 32 KiB，请分段发送。",
                        "Text exceeds 32 KiB. Send smaller sections.",
                    )
                    .into(),
                );
            } else {
                self.input(vec![InputEvent::Text { text }]);
            }
        } else {
            self.notice = Some(tr("剪贴板中没有文本", "The clipboard has no text.").into());
        }
        cx.notify();
    }

    fn terminal_action(
        &mut self,
        sid: u32,
        action: terminal::Control,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use terminal::Op;
        if self.sid() != Some(sid) || !w.is_window_active() {
            return;
        }
        let Some(term) = self
            .terminal
            .as_mut()
            .filter(|t| t.current_action(sid, action))
        else {
            return;
        };
        match action.op {
            Op::Disconnect => {
                self.close_media(w);
                w.remove_window();
                return;
            }
            Op::Fullscreen => {
                self.launch.session.auto_fullscreen = false;
                w.toggle_fullscreen();
            }
            _ if self.view_only => return,
            Op::Copy => {
                term.copy_selection(cx);
            }
            Op::Paste => self.paste(sid, w, cx),
            Op::SaveName => {
                if let Some(input) = &self.terminal_name {
                    term.save_name(&input.read(cx).value());
                }
            }
            _ => {
                // A key held across a mouse-driven tab switch must not repeat
                // into another shell. The terminal releases its own drag.
                self.keyboard.release();
                for command in term.control(sid, action) {
                    self.send(command);
                }
            }
        }
        if !self.edit_terminal_name(sid, w, cx) {
            w.focus(&self.focus, cx);
        }
        cx.notify();
    }

    // Use a real input so IME composition and editing shortcuts stay local.
    fn edit_terminal_name(&mut self, sid: u32, w: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(term) = self.terminal.as_ref() else {
            return false;
        };
        let Some(name) = term.editing_name() else {
            self.terminal_name = None;
            return false;
        };
        if self.terminal_name.is_none() {
            let save = term.action(terminal::Op::SaveName);
            let input = cx.new(|cx| {
                InputState::new(w, cx)
                    .placeholder(tr("留空恢复默认名称", "Leave blank to reset"))
                    .default_value(name.to_owned())
                    .validate(|s, _| s.chars().count() <= 32)
            });
            cx.subscribe_in(&input, w, move |this, _, e: &FieldEvent, w, cx| {
                if matches!(e, FieldEvent::PressEnter { .. }) {
                    this.terminal_action(sid, save, w, cx);
                }
            })
            .detach();
            input.update(cx, |field, cx| field.select_all(w, cx));
            self.terminal_name = Some(input);
        }
        cx.focus_view(self.terminal_name.as_ref().unwrap(), w);
        true
    }

    fn prompt(&self, w: &Window, cx: &mut Context<Self>) -> Div {
        let target = &self.launch.device;
        let local = target.is_lan();
        let (id, badge, title) = match self.phase {
            Phase::Pairing(_) => (
                1usize,
                badge_icon("shield-check", shade(BLUE), 50.),
                tr("验证配对码", "Pair with device"),
            ),
            Phase::Failed(_) => (
                2,
                badge_icon("wifi-off", rgb(ORANGE), 50.),
                tr("连接未完成", "Connection failed"),
            ),
            _ => (
                0,
                device_badge(&self.launch.device.os, shade(BLUE), 50.),
                tr("正在连接", "Connecting"),
            ),
        };
        let mut panel = panel_surface()
            .w(px(436.))
            .gap_4()
            .p_6()
            .child(
                row().gap_3().child(badge).child(
                    column()
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .child(heading(title).text_size(px(21.)))
                        .child(
                            note(if local {
                                format!("{}   ·   {}", tr("局域网", "LAN"), target.code)
                            } else {
                                format!("{}   ·   {}", target.title(), target.server)
                            })
                            .truncate(),
                        ),
                ),
            )
            .child(div().h(px(1.)).bg(shade(LINE)));
        let mut actions = row().justify_end().gap_3().pt_1().child(
            Button::new("cancel")
                .h(px(38.))
                .min_w(px(88.))
                .label(if id == 2 {
                    tr("关闭", "Close")
                } else {
                    tr("取消", "Cancel")
                })
                .on_click(|_, w, _| w.remove_window()),
        );
        match &self.phase {
            Phase::Connecting => {
                let msg = match &*self.controller.state.borrow() {
                    _ if local => tr(
                        "正在建立加密的局域网直连…",
                        "Establishing a secure LAN connection…",
                    )
                    .into(),
                    ServerState::Disconnected { reason } => problem_message(reason),
                    ServerState::Connecting => {
                        tr("正在连接中转服务器…", "Connecting to relay…").into()
                    }
                    ServerState::Connected if self.waiting => {
                        problem_message(&Problem::HostOffline)
                    }
                    ServerState::Connected => {
                        tr("正在建立加密会话…", "Establishing secure session…").into()
                    }
                };
                panel = panel.child(
                    row()
                        .gap_3()
                        .child(gpui_kit::component::spinner::Spinner::new())
                        .child(note(msg).flex_1().min_w_0()),
                );
            }
            Phase::Pairing(failed) => {
                panel = panel
                    .child(
                        note(session_problem(
                            if *failed {
                                &Problem::PairingFailed
                            } else {
                                &Problem::PairingRequired
                            },
                            local,
                        ))
                        .when(*failed, |v| v.text_color(color(0xb72a40, 0xffadba))),
                    )
                    .child(
                        Input::new(&self.pairing)
                            .prefix(icon("lock-keyhole", 17.))
                            .h(px(44.))
                            .bg(elevated())
                            .mask_toggle(),
                    );
                actions = actions.child(
                    Button::new("pair")
                        .primary()
                        .h(px(38.))
                        .px_4()
                        .label(tr("配对并连接", "Pair and connect"))
                        .on_click(cx.listener(|this, _, w, cx| this.pair(w, cx))),
                );
            }
            Phase::Failed(problem) => {
                panel = panel.child(session_problem(problem, local));
                if self.launch.mode == ConnectionMode::Files
                    && matches!(
                        problem,
                        Problem::Failed { .. }
                            | Problem::PeerIncompatible { .. }
                            | Problem::NoSession
                            | Problem::HostUnresponsive
                            | Problem::HostEnded
                            | Problem::Kicked
                            | Problem::SessionEnded
                    )
                {
                    panel = panel.child(note(tr(
                        "请确认双方均已更新至支持文件管理器的 Windows 或 macOS 版本。请对方在「共享本机 → 访问与隐私」中开启「允许文件管理器」，并关闭「仅允许观看」。",
                        "Both computers need a Windows or macOS build with file transfer. On the host, open Share this device → Access & privacy, enable Allow file manager and turn off view-only mode.",
                    )));
                }
                if !problem.is_final() {
                    actions = actions.child(
                        Button::new("retry")
                            .primary()
                            .h(px(38.))
                            .icon(icon("refresh-cw", 16.))
                            .label(tr("重试", "Retry"))
                            .on_click(
                                cx.listener(|this, _, w, cx| this.connect(None, false, w, cx)),
                            ),
                    );
                }
            }
            Phase::Live => (),
        }
        backdrop(w)
            .when(!w.is_fullscreen(), |r| {
                r.child(caption(
                    w,
                    row()
                        .justify_end()
                        .when(self.launch.mode != ConnectionMode::Control, |bar| {
                            bar.child(note(self.launch.mode.title()).mr_4())
                        }),
                ))
            })
            .child(
                column()
                    .flex_1()
                    .min_h_0()
                    .items_center()
                    .justify_center()
                    .pb_8()
                    .child(appear(
                        panel.children(self.notice.clone().map(note)).child(actions),
                        ("session-phase", id),
                    )),
            )
    }
}

impl Render for Remote {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(connection) = &self.connection else {
            return self.prompt(window, cx);
        };
        let sid = connection.info.sid;
        #[cfg(any(windows, target_os = "macos"))]
        if let Some(manager) = &self.manager {
            // Return before attaching the remote keyboard, mouse and
            // clipboard handlers. Text fields and drag targets stay local.
            let header = row()
                .min_w_0()
                .pr_2()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(13.))
                        .child(self.launch.title()),
                )
                .child(icon("shield-check", 15.).text_color(shade(GREEN)))
                .child(note(format!(
                    "{}  {}",
                    tr("安全码", "Safety code"),
                    connection.info.safety
                )))
                .child(
                    Button::new("disconnect-files")
                        .ghost()
                        .h(px(26.))
                        .icon(icon("unplug", 14.))
                        .label(tr("断开", "Disconnect"))
                        .on_click(|_, w, _| w.remove_window()),
                );
            let header = if window.is_fullscreen() {
                header
                    .h(px(CAPTION))
                    .px_3()
                    .bg(session_material())
                    .into_any_element()
            } else {
                caption(window, header)
                    .bg(session_material())
                    .into_any_element()
            };
            return backdrop(window)
                .child(header)
                .when(self.has_notice(), |r| r.child(self.notice_row(cx)))
                .child(column().flex_1().min_w_0().min_h_0().child(manager.clone()));
        }
        let content = if let Some(term) = &self.terminal {
            let controller = self.controller.clone();
            term.view(
                terminal::Session {
                    sid,
                    width: window.viewport_size().width.as_f32(),
                    fullscreen: window.is_fullscreen(),
                    device: self.launch.device.title(),
                    name_editor: self.terminal_name.as_ref(),
                    safety: &connection.info.safety,
                    link: self.dock.stats.map(|stats| (stats.path, stats.rtt_ms)),
                    notice: self.has_notice().then(|| self.notice_row(cx)),
                },
                move |command| {
                    let _ = controller.service.command(command);
                },
                cx.listener(move |this, action: &terminal::Control, w, cx| {
                    this.terminal_action(sid, *action, w, cx)
                }),
                cx,
            )
        } else if self.apps.choices.is_some() {
            self.applications(cx)
        } else {
            self.video(window, cx)
        };
        self.check_clipboard(window);
        self.check_keyboard(window, cx);
        let body = column()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(self.session_content(content));
        let (bar, popup) = if self.terminal.is_some() {
            (None, None)
        } else {
            let (bar, popup) = self.toolbar(sid, window, cx);
            (Some(bar), popup)
        };
        self.refresh_cursor(window, cx);
        let caption = session_caption(window, self.launch.title()).map(|bar| {
            bar.when(self.terminal.is_some(), |bar| {
                bar.bg(rgb(0x151923))
                    .text_color(rgb(0xe3e8f4))
                    .border_color(rgb(0x292f3d))
            })
        });
        // DirectComposition clips the pixels but GPUI hit-tests the full
        // native surface. A panned picture can extend behind the caption, so
        // keep its drag region and window controls on the overlay as well.
        #[cfg(windows)]
        let caption = caption.map(deferred);
        let mut root = column().relative().size_full().overflow_hidden();
        // The Wayland video is *below* this window. Only the fitted tile
        // is transparent. Keep the bars and caption opaque, with the same
        // integer logical edges used to place the subsurface.
        #[cfg(target_os = "linux")]
        let underlay = self.surfaces[0]
            .as_ref()
            .filter(|s| s.underlay_visible())
            .and(self.tiles[0]);
        #[cfg(not(target_os = "linux"))]
        let underlay: Option<VideoRect> = None;
        if let Some(tile) = underlay {
            let [x, y, w, h] = tile.pixels(1.);
            let size = window.viewport_size();
            let (width, height) = (
                size.width.as_f32().ceil() as i32,
                size.height.as_f32().ceil() as i32,
            );
            for [left, top, width, height] in [
                [0, 0, width, y],
                [0, y + h, width, height - y - h],
                [0, y, x, h],
                [x + w, y, width - x - w, h],
            ] {
                if width > 0 && height > 0 {
                    root = root.child(
                        div()
                            .absolute()
                            .left(px(left as f32))
                            .top(px(top as f32))
                            .w(px(width as f32))
                            .h(px(height as f32))
                            .bg(rgb(0x101420)),
                    );
                }
            }
        } else {
            root = root.bg(rgb(0x101420));
        }
        let terminal_input = self.terminal.as_ref().is_some_and(|t| t.accepts_input(sid))
            && !self.view_only
            && controls::focused(&self.focus, window);
        root.text_color(white())
            .text_size(px(14.))
            .track_focus(&self.focus)
            .when(terminal_input, |root| {
                root.key_context(terminal::INPUT_CONTEXT)
            })
            .capture_key_down(cx.listener(|this, e: &KeyDownEvent, w, cx| {
                if this.terminal_name.is_some()
                    && matches!(e.keystroke.key.as_str(), "escape" | "esc")
                    && let (Some(term), Some(sid)) = (&this.terminal, this.sid())
                {
                    this.terminal_action(sid, term.action(terminal::Op::Cancel), w, cx);
                    this.keyboard.consume(&e.keystroke);
                    cx.stop_propagation();
                    return;
                }
                if this.key_editor.recording() && w.is_window_active() {
                    if !e.is_held && this.record_key(&e.keystroke, w, cx) {
                        this.keyboard.consume(&e.keystroke);
                    }
                    cx.stop_propagation();
                    return;
                }
                // A text field in a flyout is not the remote keyboard target.
                // Handle its escape here and consume the matching key-up.
                if this.dock.has_popup()
                    && !this.focus.is_focused(w)
                    && !e.is_held
                    && matches!(e.keystroke.key.as_str(), "escape" | "esc")
                    && this.dismiss_panel(w, cx)
                {
                    this.keyboard.consume(&e.keystroke);
                    cx.stop_propagation();
                }
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, w, cx| {
                this.key(&event.keystroke, true, event.is_held, w, cx);
            }))
            .on_key_up(cx.listener(|this, event: &KeyUpEvent, w, cx| {
                this.key(&event.keystroke, false, false, w, cx)
            }))
            .on_modifiers_changed(cx.listener(|this, e: &ModifiersChangedEvent, w, cx| {
                this.modifiers(e, w, cx);
            }))
            .children(caption)
            .child(body)
            // Deferred draws live on the transparent GPUI layer above native
            // composition surfaces. Their layout stays in this same window.
            .children(bar.map(deferred))
            .children(popup.map(deferred))
    }
}

#[cfg(test)]
mod tests {
    use super::pairing_edit;

    #[test]
    fn pairing_accepts_grouped_pastes_but_not_addresses_or_extra_digits() {
        for pasted in ["012345", "012 345", "012-345", " 012 345\r\n"] {
            assert!(pairing_edit(pasted));
            assert_eq!(
                airhand_proto::parse_pairing(pasted).as_deref(),
                Some("012345")
            );
        }
        for invalid in ["1234567", "192.168.0.1", "123abc", "-----------------"] {
            assert!(!pairing_edit(invalid));
        }
    }
}
