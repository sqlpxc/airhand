//! Linux Wayland portal 会话。
//!
//! RemoteDesktop 和 ScreenCast 必须共用同一个 portal session：用户只授权一次，PipeWire
//! 节点用于采集，输入事件通过 RemoteDesktop 接口注入。会话在进程内共享，避免每个控制端都
//! 弹一次系统授权框。

use std::{
    os::fd::OwnedFd,
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};

use airhand_proto::session::{DisplayInfo, InputEvent, MouseButton};
use anyhow::{Context, Result, anyhow, bail};
use ashpd::desktop::{
    PersistMode, Session,
    remote_desktop::{
        DeviceType, KeyState, NotifyPointerAxisOptions, RemoteDesktop, SelectDevicesOptions,
    },
    screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType, Stream},
};
use tracing::{info, warn};

use crate::config;

use super::input::evdev;

#[derive(Default)]
struct PortalCache {
    session: Option<Arc<PortalSession>>,
    failure: Option<PortalFailure>,
    leases: usize,
}

struct PortalFailure {
    detail: String,
    permission: bool,
}

static PORTAL: LazyLock<Mutex<PortalCache>> = LazyLock::new(Default::default);

const AUTHORIZATION_TIMEOUT: Duration = Duration::from_secs(30);
const SYSTEM_QUERY_TIMEOUT: Duration = Duration::from_secs(2);

async fn session_locked() -> ashpd::zbus::Result<bool> {
    let bus = ashpd::zbus::Connection::system().await?;
    let login_session = ashpd::zbus::Proxy::new(
        &bus,
        "org.freedesktop.login1",
        "/org/freedesktop/login1/session/auto",
        "org.freedesktop.login1.Session",
    )
    .await?;
    login_session.get_property("LockedHint").await
}

async fn portal_proxies() -> Result<(RemoteDesktop, Screencast)> {
    // ashpd's default constructors cache a process-wide connection. Its socket
    // reader would stop with this session's runtime, leaving the next session
    // with a cached connection that can no longer receive replies.
    let bus = ashpd::zbus::Connection::session().await?;
    let remote = RemoteDesktop::with_connection(bus.clone()).await?;
    let screencast = Screencast::with_connection(bus).await?;
    Ok((remote, screencast))
}

#[cfg(test)]
#[test]
#[ignore = "requires a desktop portal on the session bus"]
fn wayland_portal_dbus_reconnect() {
    for round in 1..=2 {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(3), portal_proxies())
                .await
                .unwrap_or_else(|_| {
                    panic!("Wayland portal D-Bus initialization timed out on attempt {round}")
                })
                .unwrap();
        });
    }
}

pub(crate) struct PortalSession {
    runtime: tokio::runtime::Runtime,
    remote: RemoteDesktop,
    screencast: Screencast,
    session: Session<RemoteDesktop>,
    streams: Vec<Stream>,
}

impl PortalSession {
    fn open() -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("airhand-portal")
            .build()
            .context("creating the Wayland portal runtime")?;
        let (remote, screencast, session, streams) = runtime
            .block_on(async {
                // Some desktop portals wait for the session to unlock before replying to Start.
                if matches!(
                    tokio::time::timeout(SYSTEM_QUERY_TIMEOUT, session_locked()).await,
                    Ok(Ok(true))
                ) {
                    bail!("the Wayland desktop is locked; unlock it locally and reconnect");
                }
                let (remote, screencast) = portal_proxies().await?;
                let session = remote.create_session(Default::default()).await?;
                let mut devices = SelectDevicesOptions::default()
                    .set_devices(DeviceType::KEYBOARD | DeviceType::POINTER);
                let restore_token = if remote.version() >= 2 {
                    let token = config::wayland_restore_token();
                    devices = devices
                        .set_persist_mode(PersistMode::ExplicitlyRevoked)
                        .set_restore_token(token.as_deref());
                    token
                } else {
                    None
                };
                remote.select_devices(&session, devices).await?.response()?;
                // Only RemoteDesktop manages persistence for a combined session.
                screencast
                    .select_sources(
                        &session,
                        SelectSourcesOptions::default()
                            .set_cursor_mode(CursorMode::HIDDEN)
                            .set_sources(SourceType::MONITOR)
                            .set_multiple(true),
                    )
                    .await?
                    .response()?;
                let start = tokio::time::timeout(AUTHORIZATION_TIMEOUT, async {
                    remote
                        .start(&session, None, Default::default())
                        .await?
                        .response()
                })
                .await
                .context("waiting for Wayland portal authorization timed out")
                .and_then(|result| result.context("the Wayland portal rejected authorization"));
                let response = match start {
                    Ok(response) => response,
                    Err(error) => {
                        let _ = tokio::time::timeout(SYSTEM_QUERY_TIMEOUT, session.close()).await;
                        return Err(error);
                    }
                };
                let next_token = response.restore_token();
                if (restore_token.is_some() || next_token.is_some())
                    && let Err(error) = config::save_wayland_restore_token(next_token)
                {
                    warn!("saving the Wayland portal authorization failed: {error:#}");
                }
                tracing::debug!(
                    requested_restore = restore_token.is_some(),
                    can_restore_again = next_token.is_some(),
                    "Wayland portal authorization completed"
                );
                Ok((remote, screencast, session, response.streams().to_vec()))
            })
            .context("the Wayland screen/control permission was not granted")?;
        if streams.is_empty() {
            bail!("the Wayland portal returned no selected display");
        }
        info!(displays = streams.len(), "Wayland portal session opened");
        Ok(Self {
            runtime,
            remote,
            screencast,
            session,
            streams,
        })
    }

    pub(crate) fn displays(&self) -> Vec<DisplayInfo> {
        self.streams
            .iter()
            .enumerate()
            .filter_map(|(index, stream)| {
                let (width, height) = stream.size()?;
                let (x, y) = stream.position().unwrap_or_default();
                Some(DisplayInfo {
                    index: u8::try_from(index).ok()?,
                    name: stream
                        .id()
                        .map_or_else(|| format!("Wayland {}", index + 1), ToOwned::to_owned),
                    x,
                    y,
                    width: u32::try_from(width).ok()?,
                    height: u32::try_from(height).ok()?,
                    primary: index == 0,
                })
            })
            .collect()
    }

    pub(crate) fn pipewire(&self, index: u8) -> Result<(u32, OwnedFd)> {
        let stream = self
            .streams
            .get(usize::from(index))
            .ok_or_else(|| anyhow!("Wayland display {index} is no longer available"))?;
        let fd = self
            .runtime
            .block_on(
                self.screencast
                    .open_pipe_wire_remote(&self.session, Default::default()),
            )
            .context("opening the Wayland PipeWire remote")?;
        Ok((stream.pipe_wire_node_id(), fd))
    }

    fn apply(&self, events: &[InputEvent], display: &DisplayInfo) -> Result<()> {
        self.runtime.block_on(async {
            for event in events {
                match event {
                    InputEvent::MouseMove { x, y, .. } => {
                        let stream = self.stream(display.index)?;
                        let px = f64::from(x.clamp(0.0, 1.0))
                            * f64::from(display.width.saturating_sub(1));
                        let py = f64::from(y.clamp(0.0, 1.0))
                            * f64::from(display.height.saturating_sub(1));
                        self.remote
                            .notify_pointer_motion_absolute(
                                &self.session,
                                stream.pipe_wire_node_id(),
                                px,
                                py,
                                Default::default(),
                            )
                            .await?;
                    }
                    InputEvent::MouseDelta { dx, dy } => {
                        self.remote
                            .notify_pointer_motion(
                                &self.session,
                                f64::from(*dx),
                                f64::from(*dy),
                                Default::default(),
                            )
                            .await?;
                    }
                    InputEvent::MouseButton { button, down } if button.is_known() => {
                        self.remote
                            .notify_pointer_button(
                                &self.session,
                                button_code(*button),
                                key_state(*down),
                                Default::default(),
                            )
                            .await?;
                    }
                    InputEvent::Wheel { dx, dy } => {
                        if *dx != 0 || *dy != 0 {
                            // Airhand 的正 y 是向上；portal 的连续轴正 y 是向下。
                            self.remote
                                .notify_pointer_axis(
                                    &self.session,
                                    f64::from(*dx),
                                    -f64::from(*dy),
                                    NotifyPointerAxisOptions::default().set_finish(true),
                                )
                                .await?;
                        }
                    }
                    InputEvent::Key { code, down } => {
                        if let Some(code) = evdev::lookup(code) {
                            self.remote
                                .notify_keyboard_keycode(
                                    &self.session,
                                    i32::from(code),
                                    key_state(*down),
                                    Default::default(),
                                )
                                .await?;
                        }
                    }
                    InputEvent::Text { text } => {
                        for ch in text.chars().filter_map(keysym) {
                            for state in [KeyState::Pressed, KeyState::Released] {
                                self.remote
                                    .notify_keyboard_keysym(
                                        &self.session,
                                        ch as i32,
                                        state,
                                        Default::default(),
                                    )
                                    .await?;
                            }
                        }
                    }
                    // release_all 由 WaylandInjector 根据自己记录的按键和按钮展开。
                    InputEvent::ReleaseAll
                    | InputEvent::Touch { .. }
                    | InputEvent::System { .. }
                    | InputEvent::Gamepad { .. }
                    | InputEvent::GamepadRemoved { .. }
                    | InputEvent::MouseButton { .. } => {}
                }
            }
            Ok::<_, anyhow::Error>(())
        })
    }

    fn stream(&self, index: u8) -> Result<&Stream> {
        self.streams
            .get(usize::from(index))
            .ok_or_else(|| anyhow!("Wayland display {index} is no longer available"))
    }

    fn close(&self) {
        if let Err(error) = self.runtime.block_on(self.session.close()) {
            tracing::debug!("closing the Wayland portal session failed: {error}");
        }
    }
}

pub(crate) fn session() -> Result<Arc<PortalSession>> {
    let mut portal = PORTAL.lock().unwrap();
    if let Some(session) = portal.session.as_ref() {
        return Ok(session.clone());
    }
    if let Some(failure) = portal.failure.as_ref() {
        bail!("{}", failure.detail);
    }
    match PortalSession::open() {
        Ok(session) => {
            let session = Arc::new(session);
            portal.session = Some(session.clone());
            Ok(session)
        }
        Err(error) => {
            let detail = format!("{error:#}");
            portal.failure = Some(PortalFailure {
                detail: detail.clone(),
                permission: true,
            });
            bail!("{detail}")
        }
    }
}

pub(crate) fn displays() -> Result<Vec<DisplayInfo>> {
    Ok(session()?.displays())
}

/// 新的控制会话可以重新触发一次授权；同一会话里的显示器轮询不会反复弹系统对话框。
pub(crate) fn begin_session() {
    let mut portal = PORTAL.lock().unwrap();
    if portal.leases == 0 && portal.session.is_none() {
        portal.failure = None;
    }
    portal.leases = portal.leases.saturating_add(1);
}

pub(crate) fn end_session() {
    let retired = {
        let mut portal = PORTAL.lock().unwrap();
        portal.leases = portal.leases.saturating_sub(1);
        if portal.leases != 0 {
            return;
        }
        portal.failure = None;
        portal.session.take()
    };
    if let Some(session) = retired {
        // PortalSession owns a Tokio runtime. Dropping it from the host's Tokio task would panic;
        // closing and dropping on a plain thread also releases the desktop's sharing indicator.
        let _ = std::thread::Builder::new()
            .name("airhand-portal-close".into())
            .spawn(move || {
                session.close();
                drop(session);
            });
    }
}

pub(crate) fn permission_missing() -> bool {
    PORTAL
        .lock()
        .unwrap()
        .failure
        .as_ref()
        .is_some_and(|failure| failure.permission)
}

pub(crate) fn invalidate(session: &Arc<PortalSession>, detail: impl Into<String>) {
    let mut portal = PORTAL.lock().unwrap();
    if portal
        .session
        .as_ref()
        .is_some_and(|current| Arc::ptr_eq(current, session))
    {
        portal.session = None;
        portal.failure = Some(PortalFailure {
            detail: detail.into(),
            permission: false,
        });
    }
}

pub(crate) struct WaylandInjector {
    session: Option<Arc<PortalSession>>,
    keys: std::collections::HashSet<String>,
    buttons: std::collections::HashSet<MouseButton>,
}

impl WaylandInjector {
    pub(crate) fn new() -> Self {
        Self {
            session: None,
            keys: Default::default(),
            buttons: Default::default(),
        }
    }

    pub(crate) fn handle(&mut self, events: &[InputEvent], display: &DisplayInfo) {
        let mut send = Vec::with_capacity(events.len());
        for event in events {
            match event {
                InputEvent::Key { code, down } => {
                    if evdev::lookup(code).is_none() {
                        continue;
                    }
                    if (*down && self.keys.insert(code.clone()))
                        || (!*down && self.keys.remove(code))
                    {
                        send.push(event.clone());
                    }
                }
                InputEvent::MouseButton { button, down } if button.is_known() => {
                    if (*down && self.buttons.insert(*button))
                        || (!*down && self.buttons.remove(button))
                    {
                        send.push(event.clone());
                    }
                }
                InputEvent::ReleaseAll => {
                    send.extend(self.release_events());
                }
                _ => send.push(event.clone()),
            }
        }
        if send.is_empty() {
            return;
        }
        let result = self
            .ensure()
            .and_then(|session| session.apply(&send, display));
        if let Err(error) = result {
            tracing::warn!("Wayland portal input injection failed: {error:#}");
            self.session = None;
        }
    }

    pub(crate) fn release_all(&mut self) {
        let events = self.release_events();
        if events.is_empty() {
            return;
        }
        if let Some(session) = self.session.as_ref()
            && let Some(display) = session.displays().first()
            && let Err(error) = session.apply(&events, display)
        {
            tracing::warn!("releasing Wayland portal input failed: {error:#}");
        }
    }

    fn release_events(&mut self) -> Vec<InputEvent> {
        let mut events = Vec::with_capacity(self.keys.len() + self.buttons.len());
        for code in self.keys.drain() {
            events.push(InputEvent::Key { code, down: false });
        }
        events.extend(self.buttons.drain().map(|button| InputEvent::MouseButton {
            button,
            down: false,
        }));
        events
    }

    fn ensure(&mut self) -> Result<&Arc<PortalSession>> {
        if self.session.is_none() {
            self.session = Some(session()?);
        }
        Ok(self.session.as_ref().unwrap())
    }
}

fn key_state(down: bool) -> KeyState {
    if down {
        KeyState::Pressed
    } else {
        KeyState::Released
    }
}

fn button_code(button: MouseButton) -> i32 {
    match button {
        MouseButton::Left => 0x110,
        MouseButton::Right => 0x111,
        MouseButton::Middle => 0x112,
        MouseButton::Back => 0x113,
        MouseButton::Forward => 0x114,
        MouseButton::Unknown(_) => 0,
    }
}

fn keysym(ch: char) -> Option<u32> {
    Some(match ch {
        '\r' | '\n' => 0xff0d,
        '\t' => 0xff09,
        '\u{8}' => 0xff08,
        ch if ch.is_control() => return None,
        ch if matches!(ch as u32, 0x20..=0x7e | 0xa0..=0xff) => ch as u32,
        ch => 0x0100_0000 | ch as u32,
    })
}
