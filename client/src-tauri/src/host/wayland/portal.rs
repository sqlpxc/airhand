//! Wayland `xdg-desktop-portal` 会话管理（GNOME / KDE Plasma / Cosmic 等合成器）：
//! 屏幕共享（`ScreenCast`）、远程键鼠注入（`RemoteDesktop`）、恢复凭证（`restore_token`）持久化，以及空闲熄屏抑制。
//!
//! # 设计要点
//!
//! * **不阻塞握手**：门户首次授权需要本机用户在桌面弹窗里点"共享"，可能耗时数秒到数十秒。所有门户协商都在独立后台线程
//!   进行，会话启动时立即用 `wl_output` 发出 `HostHello` 并通过 `Notice::MissingPermissions` 提示控制端等待本机授权；
//!   本机点"共享"后画面和输入立即接通，提示自动撤下；
//! * **凭证持久化**：`RemoteDesktop` v2+（或仅 `ScreenCast` v4+）传入 `persist_mode = 2` 并把每次 `Start` 换发的新
//!   `restore_token` 存入 `config.toml` 的 `[host]` 表，后续会话与重启后无需再次弹窗确认；若旧凭证失效（显示器更换或用户撤销）
//!   则自动清除并无凭证重试一次；
//! * **防弹窗轰炸**：本机用户点"取消"或中途点系统顶栏的"停止共享"后，本轮连接保持 `MissingPermissions` 状态，不会每 250 ms
//!   重新弹窗打扰本机用户；所有控制端断开后下一次新连接再重新请求；
//! * **会话生命周期与顶栏指示**：只要有远程控制会话在（断线时保留 30 秒等重连，与 `host::ending::RECONNECT` 一致），共用同一个
//!   门户会话（多屏切换、调画质均直接复用）；所有控制端断开后立即关闭门户会话，使 GNOME / KDE 顶栏的橙色共享指示同步消失。

use std::collections::{HashMap, HashSet};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use airhand_proto::session::{DisplayInfo, MouseButton};
use anyhow::{Context, Result, anyhow, bail};
use tracing::{debug, info, warn};
use zbus::MatchRule;
use zbus::blocking::{Connection, MessageIterator};
use zbus::zvariant::{ObjectPath, OwnedFd as ZOwnedFd, OwnedObjectPath, OwnedValue, Str, Value};

use super::PermissionDenied;
use super::wlr::{self, OutputInfo};

const PORTAL_DEST: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const IFACE_PROPS: &str = "org.freedesktop.DBus.Properties";
const IFACE_REQUEST: &str = "org.freedesktop.portal.Request";
const IFACE_SESSION: &str = "org.freedesktop.portal.Session";
const IFACE_SCREENCAST: &str = "org.freedesktop.portal.ScreenCast";
const IFACE_REMOTEDESKTOP: &str = "org.freedesktop.portal.RemoteDesktop";
const IFACE_INHIBIT: &str = "org.freedesktop.portal.Inhibit";

/// `ScreenCast` SourceType 位掩码
const SOURCE_MONITOR: u32 = 1;
const SOURCE_VIRTUAL: u32 = 4;

/// `ScreenCast` CursorMode 位掩码
pub const CURSOR_HIDDEN: u32 = 1;
pub const CURSOR_EMBEDDED: u32 = 2;
pub const CURSOR_METADATA: u32 = 4;

/// `RemoteDesktop` DeviceType 位掩码
const DEVICE_KEYBOARD: u32 = 1;
const DEVICE_POINTER: u32 = 2;

/// 断线后保留门户会话等待重连的时间（与 `host::ending::RECONNECT` 一致）
const RECONNECT_KEEP: Duration = Duration::from_secs(30);

static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);
static NEXT_GEN: AtomicU64 = AtomicU64::new(1);

fn next_token(prefix: &str) -> String {
    let n = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
    format!("airhand_{prefix}_{}_{n}", std::process::id())
}

#[derive(Debug, Clone, Copy, Default)]
pub struct PortalCapabilities {
    pub screencast_version: u32,
    pub remote_desktop_version: u32,
    pub source_types: u32,
    pub cursor_modes: u32,
    pub device_types: u32,
}

impl PortalCapabilities {
    pub fn has_screencast(self) -> bool {
        self.screencast_version > 0
    }

    pub fn has_remote_desktop(self) -> bool {
        self.remote_desktop_version > 0
    }
}

fn get_u32_prop(conn: &Connection, iface: &str, prop: &str) -> Option<u32> {
    let reply = conn
        .call_method(
            Some(PORTAL_DEST),
            PORTAL_PATH,
            Some(IFACE_PROPS),
            "Get",
            &(iface, prop),
        )
        .ok()?;
    let val: OwnedValue = reply.body().deserialize().ok()?;
    u32::try_from(&val).ok()
}

/// 探测本机桌面门户支持的能力
pub fn probe() -> PortalCapabilities {
    let Ok(conn) = Connection::session() else {
        return PortalCapabilities::default();
    };
    let screencast_version = get_u32_prop(&conn, IFACE_SCREENCAST, "version").unwrap_or(0);
    let remote_desktop_version = get_u32_prop(&conn, IFACE_REMOTEDESKTOP, "version").unwrap_or(0);
    let source_types =
        get_u32_prop(&conn, IFACE_SCREENCAST, "AvailableSourceTypes").unwrap_or(SOURCE_MONITOR);
    let cursor_modes =
        get_u32_prop(&conn, IFACE_SCREENCAST, "AvailableCursorModes").unwrap_or(CURSOR_EMBEDDED);
    let device_types = get_u32_prop(&conn, IFACE_REMOTEDESKTOP, "AvailableDeviceTypes")
        .unwrap_or(DEVICE_KEYBOARD | DEVICE_POINTER);
    PortalCapabilities {
        screencast_version,
        remote_desktop_version,
        source_types,
        cursor_modes,
        device_types,
    }
}

/// 门户返回的一路显示器 PipeWire 流信息
#[derive(Debug, Clone)]
pub struct PortalStream {
    pub node_id: u32,
    pub name: String,
    pub x: i32,
    pub y: i32,
    /// 物理像素宽高（匹配到 `wl_output` 时取物理分辨率，否则取门户报告的 `size`）
    pub width: u32,
    pub height: u32,
    /// 门户报告的流逻辑尺寸（`NotifyPointerMotionAbsolute` 坐标空间为 `0..logical_width` × `0..logical_height`）
    pub logical_width: u32,
    pub logical_height: u32,
    pub primary: bool,
}

/// 一个已授权并打开的门户会话
pub struct PortalSession {
    pub generation: u64,
    conn: Connection,
    session_handle: OwnedObjectPath,
    pw_fd: OwnedFd,
    pub streams: Vec<PortalStream>,
    pub cursor_mode: u32,
    pub has_pointer: bool,
    pub has_keyboard: bool,
    restore_token: Option<String>,
}

impl PortalSession {
    /// 复制一份 PipeWire 远端套接字文件描述符（`pw_context_connect_fd` 会接管传入的 fd 所有权）
    pub fn dup_pipewire_fd(&self) -> Result<OwnedFd> {
        let raw = unsafe { libc::dup(self.pw_fd.as_raw_fd()) };
        if raw < 0 {
            bail!(
                "dup PipeWire remote fd: {}",
                std::io::Error::last_os_error()
            );
        }
        unsafe { libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC) };
        Ok(unsafe { OwnedFd::from_raw_fd(raw) })
    }

    pub fn displays(&self) -> Vec<DisplayInfo> {
        self.streams
            .iter()
            .enumerate()
            .map(|(i, s)| DisplayInfo {
                index: i as u8,
                name: s.name.clone(),
                x: s.x,
                y: s.y,
                width: s.width,
                height: s.height,
                primary: s.primary,
            })
            .collect()
    }

    fn stream_for(&self, display: &DisplayInfo) -> Option<&PortalStream> {
        self.streams
            .iter()
            .find(|s| !display.name.is_empty() && s.name == display.name)
    }

    pub fn move_abs(&self, display: &DisplayInfo, x: f32, y: f32) -> Result<()> {
        if !self.has_pointer {
            return Ok(());
        }
        let Some(s) = self.stream_for(display) else {
            return Ok(());
        };
        let lw = s.logical_width.max(1) as f64;
        let lh = s.logical_height.max(1) as f64;
        let px = (x.clamp(0.0, 1.0) as f64 * lw).clamp(0.0, (lw - 0.001).max(0.0));
        let py = (y.clamp(0.0, 1.0) as f64 * lh).clamp(0.0, (lh - 0.001).max(0.0));
        let empty: HashMap<&str, Value<'_>> = HashMap::new();
        self.conn
            .call_method(
                Some(PORTAL_DEST),
                PORTAL_PATH,
                Some(IFACE_REMOTEDESKTOP),
                "NotifyPointerMotionAbsolute",
                &(self.session_handle.as_ref(), empty, s.node_id, px, py),
            )
            .context("Portal NotifyPointerMotionAbsolute")?;
        Ok(())
    }

    pub fn move_rel(&self, dx: i32, dy: i32) -> Result<()> {
        if !self.has_pointer {
            return Ok(());
        }
        let empty: HashMap<&str, Value<'_>> = HashMap::new();
        self.conn
            .call_method(
                Some(PORTAL_DEST),
                PORTAL_PATH,
                Some(IFACE_REMOTEDESKTOP),
                "NotifyPointerMotion",
                &(self.session_handle.as_ref(), empty, dx as f64, dy as f64),
            )
            .context("Portal NotifyPointerMotion")?;
        Ok(())
    }

    pub fn button(&self, button: MouseButton, down: bool) -> Result<()> {
        if !self.has_pointer {
            return Ok(());
        }
        let Some(code) = wlr::mouse_button_code(button) else {
            return Ok(());
        };
        let state: u32 = u32::from(down);
        let empty: HashMap<&str, Value<'_>> = HashMap::new();
        self.conn
            .call_method(
                Some(PORTAL_DEST),
                PORTAL_PATH,
                Some(IFACE_REMOTEDESKTOP),
                "NotifyPointerButton",
                &(self.session_handle.as_ref(), empty, code as i32, state),
            )
            .context("Portal NotifyPointerButton")?;
        Ok(())
    }

    /// 离散滚轮：`vertical_steps > 0` 为向上滚（门户垂直轴负值为向上），`horizontal_steps > 0` 为向右滚
    pub fn scroll_steps(&self, horizontal_steps: i32, vertical_steps: i32) -> Result<()> {
        if !self.has_pointer {
            return Ok(());
        }
        if vertical_steps != 0 {
            let empty: HashMap<&str, Value<'_>> = HashMap::new();
            self.conn
                .call_method(
                    Some(PORTAL_DEST),
                    PORTAL_PATH,
                    Some(IFACE_REMOTEDESKTOP),
                    "NotifyPointerAxisDiscrete",
                    &(self.session_handle.as_ref(), empty, 0u32, -vertical_steps),
                )
                .context("Portal NotifyPointerAxisDiscrete (vertical)")?;
        }
        if horizontal_steps != 0 {
            let empty: HashMap<&str, Value<'_>> = HashMap::new();
            self.conn
                .call_method(
                    Some(PORTAL_DEST),
                    PORTAL_PATH,
                    Some(IFACE_REMOTEDESKTOP),
                    "NotifyPointerAxisDiscrete",
                    &(self.session_handle.as_ref(), empty, 1u32, horizontal_steps),
                )
                .context("Portal NotifyPointerAxisDiscrete (horizontal)")?;
        }
        Ok(())
    }

    pub fn key_evdev(&self, evdev_code: u16, down: bool) -> Result<()> {
        if !self.has_keyboard {
            return Ok(());
        }
        let empty: HashMap<&str, Value<'_>> = HashMap::new();
        self.conn
            .call_method(
                Some(PORTAL_DEST),
                PORTAL_PATH,
                Some(IFACE_REMOTEDESKTOP),
                "NotifyKeyboardKeycode",
                &(
                    self.session_handle.as_ref(),
                    empty,
                    evdev_code as i32,
                    u32::from(down),
                ),
            )
            .context("Portal NotifyKeyboardKeycode")?;
        Ok(())
    }

    pub fn type_keysym(&self, keysym: u32) -> Result<()> {
        if !self.has_keyboard {
            return Ok(());
        }
        for state in [1u32, 0u32] {
            let empty: HashMap<&str, Value<'_>> = HashMap::new();
            self.conn
                .call_method(
                    Some(PORTAL_DEST),
                    PORTAL_PATH,
                    Some(IFACE_REMOTEDESKTOP),
                    "NotifyKeyboardKeysym",
                    &(self.session_handle.as_ref(), empty, keysym as i32, state),
                )
                .context("Portal NotifyKeyboardKeysym")?;
        }
        Ok(())
    }
}

impl Drop for PortalSession {
    fn drop(&mut self) {
        let _ = self.conn.call_method(
            Some(PORTAL_DEST),
            self.session_handle.as_ref(),
            Some(IFACE_SESSION),
            "Close",
            &(),
        );
    }
}

// ───────────────────────────── 全局门户会话协调器 ─────────────────────────────

#[derive(Default)]
struct ManagerState {
    session: Option<Arc<PortalSession>>,
    opening: bool,
    /// 当前这一波远程连接里本机用户取消了授权（或者点了"停止共享"）：不再反复弹窗
    denied: bool,
    last_error: Option<String>,
    active_sessions: HashSet<u64>,
    close_epoch: u64,
    // Invalidates prompts when the last controller leaves.
    request_epoch: u64,
}

impl ManagerState {
    fn finish_opening(&mut self, epoch: u64) -> bool {
        self.opening = false;
        self.request_epoch == epoch && !self.active_sessions.is_empty()
    }
}

static MANAGER: LazyLock<Mutex<ManagerState>> = LazyLock::new(Mutex::default);

/// 当前已打开的门户会话（不触发新的弹窗）
pub fn current_session() -> Option<Arc<PortalSession>> {
    MANAGER.lock().unwrap().session.clone()
}

/// 获取已打开的门户会话；若尚未打开则在后台发起门户授权，立即返回 `PermissionDenied`（等待期间不阻塞调用方）。
pub fn get_or_request(need_remote_desktop: bool) -> Result<Arc<PortalSession>> {
    let mut st = MANAGER.lock().unwrap();
    if let Some(s) = &st.session {
        return Ok(s.clone());
    }
    if st.denied {
        return Err(anyhow!(PermissionDenied(
            "screen sharing was declined on the remote Wayland desktop"
        )));
    }
    if !st.opening {
        st.opening = true;
        let epoch = st.request_epoch;
        std::thread::Builder::new()
            .name("airhand-wayland-portal".into())
            .spawn(move || open_worker(need_remote_desktop, epoch))
            .expect("spawn portal worker");
    }
    if let Some(err) = &st.last_error {
        bail!("Wayland desktop portal failed: {err}");
    }
    Err(anyhow!(PermissionDenied(
        "waiting for screen sharing permission on the remote Wayland desktop"
    )))
}

/// 门户模式下当前缺少的权限：`(缺少屏幕共享, 缺少键鼠控制)`。
/// `local_input_available`：本机已有其它不依赖门户的输入方式（如 `wlr` 虚拟输入或 `/dev/uinput`）。
pub fn missing_permissions(local_input_available: bool) -> (bool, bool) {
    let st = MANAGER.lock().unwrap();
    if let Some(s) = &st.session {
        let missing_input = !local_input_available && !(s.has_pointer && s.has_keyboard);
        return (false, missing_input);
    }
    // 已有保存的 restore_token 且还没试过（也没有被拒绝或正在弹窗）时，不急着先报缺少权限，免得静默恢复期间闪一下横幅
    if !st.denied && !st.opening && crate::config::wayland_restore_token().is_some() {
        return (false, false);
    }
    if st.denied || st.opening {
        return (true, !local_input_available);
    }
    (false, false)
}

/// PipeWire 流被本机用户从系统顶栏关掉（或门户会话失效）时由采集器通知
pub fn invalidate_session(generation: u64, user_stopped: bool) {
    let mut st = MANAGER.lock().unwrap();
    if st
        .session
        .as_ref()
        .is_some_and(|s| s.generation == generation)
    {
        info!(
            generation,
            user_stopped, "closing invalidated Wayland portal session"
        );
        st.session = None;
        if user_stopped && !st.active_sessions.is_empty() {
            st.denied = true;
        }
    }
}

/// 远程桌面会话开始：取消待执行的延迟关闭；若是全新一波连接，清除上一波的"已拒绝"标记
pub fn session_started(session_id: u64) {
    let mut st = MANAGER.lock().unwrap();
    let was_empty = st.active_sessions.is_empty();
    st.active_sessions.insert(session_id);
    st.close_epoch += 1;
    if was_empty {
        st.denied = false;
        st.last_error = None;
    }
}

/// 远程桌面会话结束：所有控制端都离开时关闭门户会话（异常断线保留 30 秒等重连）
pub fn session_ended(session_id: u64, clean: bool) {
    let mut st = MANAGER.lock().unwrap();
    st.active_sessions.remove(&session_id);
    if !st.active_sessions.is_empty() {
        return;
    }
    st.close_epoch += 1;
    st.request_epoch += 1;
    let epoch = st.close_epoch;
    if clean {
        st.session = None;
        st.denied = false;
        st.last_error = None;
    } else if st.session.is_some() {
        let _ = std::thread::Builder::new()
            .name("airhand-portal-keep".into())
            .spawn(move || {
                std::thread::sleep(RECONNECT_KEEP);
                let mut st = MANAGER.lock().unwrap();
                if st.close_epoch == epoch && st.active_sessions.is_empty() {
                    st.session = None;
                    st.denied = false;
                    st.last_error = None;
                }
            });
    }
}

enum OpenOutcome {
    Opened(PortalSession),
    Cancelled,
    Failed(anyhow::Error),
}

fn open_worker(need_remote_desktop: bool, start_epoch: u64) {
    let saved_token = crate::config::wayland_restore_token();
    let mut outcome = try_open_portal(need_remote_desktop, saved_token.as_deref());
    // 若带旧 restore_token 打开失败（非用户在弹窗里点取消，而是旧凭证失效或门户报错），清掉旧凭证再正常请求一次
    if saved_token.is_some() && matches!(outcome, OpenOutcome::Failed(_)) {
        if MANAGER.lock().unwrap().request_epoch != start_epoch {
            MANAGER.lock().unwrap().opening = false;
            return;
        }
        info!("saved Wayland restore_token was rejected, retrying without token");
        let _ = crate::config::save_wayland_restore_token(None);
        outcome = try_open_portal(need_remote_desktop, None);
    }

    let mut st = MANAGER.lock().unwrap();
    if !st.finish_opening(start_epoch) {
        // An old prompt must not grant or deny a later session.
        drop(st);
        drop(outcome);
        return;
    }
    match outcome {
        OpenOutcome::Opened(sess) => {
            if let Some(token) = sess.restore_token.as_deref()
                && let Err(e) = crate::config::save_wayland_restore_token(Some(token))
            {
                warn!("can't save Wayland restore_token: {e:#}");
            }
            st.denied = false;
            st.last_error = None;
            st.session = Some(Arc::new(sess));
        }
        OpenOutcome::Cancelled => {
            info!("Wayland desktop portal request was cancelled by the local user");
            st.denied = true;
            st.last_error = None;
        }
        OpenOutcome::Failed(e) => {
            warn!("can't open Wayland desktop portal session: {e:#}");
            st.last_error = Some(e.to_string());
        }
    }
}

fn sender_token(conn: &Connection) -> Result<String> {
    let unique = conn
        .unique_name()
        .ok_or_else(|| anyhow!("D-Bus connection has no unique name"))?;
    Ok(unique.as_str().trim_start_matches(':').replace('.', "_"))
}

fn expected_request_path(conn: &Connection, handle_token: &str) -> Result<OwnedObjectPath> {
    let sender = sender_token(conn)?;
    let raw = format!("/org/freedesktop/portal/desktop/request/{sender}/{handle_token}");
    Ok(ObjectPath::try_from(raw)
        .context("invalid portal request path")?
        .into())
}

/// 调用返回 `Request` 句柄的门户方法，并在调用前订阅 `Response(u, a{sv})` 信号消除竞态。
fn portal_request<B>(
    conn: &Connection,
    iface: &str,
    method: &str,
    handle_token: &str,
    body: &B,
) -> Result<(u32, HashMap<String, OwnedValue>)>
where
    B: serde::ser::Serialize + zbus::zvariant::DynamicType,
{
    let expected = expected_request_path(conn, handle_token)?;
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(IFACE_REQUEST)
        .context("portal request interface")?
        .member("Response")
        .context("portal Response member")?
        .build();
    let mut signals = MessageIterator::for_match_rule(rule, conn, Some(64))
        .context("subscribe portal Response")?;

    let reply = conn
        .call_method(Some(PORTAL_DEST), PORTAL_PATH, Some(iface), method, body)
        .with_context(|| format!("{iface}.{method}"))?;
    let actual: OwnedObjectPath = reply
        .body()
        .deserialize()
        .with_context(|| format!("{iface}.{method} handle"))?;

    for msg in &mut signals {
        let msg = msg.context("reading portal Response signal")?;
        let hdr = msg.header();
        let Some(path) = hdr.path() else {
            continue;
        };
        if path.as_str() == actual.as_str() || path.as_str() == expected.as_str() {
            let (code, results): (u32, HashMap<String, OwnedValue>) = msg
                .body()
                .deserialize()
                .context("deserialize portal Response")?;
            return Ok((code, results));
        }
    }
    bail!("D-Bus signal stream ended before portal Response for {iface}.{method}")
}

fn try_open_portal(need_remote_desktop: bool, restore_token: Option<&str>) -> OpenOutcome {
    let caps = probe();
    if !caps.has_screencast() {
        return OpenOutcome::Failed(anyhow!("org.freedesktop.portal.ScreenCast is unavailable"));
    }
    let use_rd = need_remote_desktop && caps.has_remote_desktop();
    match open_portal_inner(&caps, use_rd, restore_token) {
        Ok(res) => res,
        Err(e) => OpenOutcome::Failed(e),
    }
}

fn open_portal_inner(
    caps: &PortalCapabilities,
    use_rd: bool,
    restore_token: Option<&str>,
) -> Result<OpenOutcome> {
    let conn = Connection::session().context("connect to session D-Bus")?;
    let main_iface = if use_rd {
        IFACE_REMOTEDESKTOP
    } else {
        IFACE_SCREENCAST
    };

    // 1. CreateSession
    let create_tok = next_token("create");
    let sess_tok = next_token("sess");
    let mut create_opts: HashMap<&str, Value<'_>> = HashMap::new();
    create_opts.insert("handle_token", Value::from(create_tok.as_str()));
    create_opts.insert("session_handle_token", Value::from(sess_tok.as_str()));
    let (code, create_res) = portal_request(
        &conn,
        main_iface,
        "CreateSession",
        &create_tok,
        &(create_opts,),
    )?;
    if code != 0 {
        bail!("{main_iface}.CreateSession failed with response code {code}");
    }
    let sess_str = create_res
        .get("session_handle")
        .and_then(|v| <&str>::try_from(v).ok())
        .ok_or_else(|| anyhow!("portal CreateSession returned no session_handle"))?;
    let session_handle: OwnedObjectPath = ObjectPath::try_from(sess_str)
        .context("invalid portal session_handle path")?
        .into();

    // 后续任一步失败或取消时确保关闭刚才创建的门户会话
    let close_on_err = |conn: &Connection, sh: &OwnedObjectPath| {
        let _ = conn.call_method(
            Some(PORTAL_DEST),
            sh.as_ref(),
            Some(IFACE_SESSION),
            "Close",
            &(),
        );
    };

    // 2. RemoteDesktop.SelectDevices（联合会话的 persist_mode 与 restore_token 只能放在这里）
    if use_rd {
        let dev_tok = next_token("devices");
        let mut dev_opts: HashMap<&str, Value<'_>> = HashMap::new();
        dev_opts.insert("handle_token", Value::from(dev_tok.as_str()));
        let want_devs = (caps.device_types & (DEVICE_KEYBOARD | DEVICE_POINTER)).max(1);
        dev_opts.insert("types", Value::U32(want_devs));
        if caps.remote_desktop_version >= 2 {
            dev_opts.insert("persist_mode", Value::U32(2));
            if let Some(tok) = restore_token {
                dev_opts.insert("restore_token", Value::from(tok));
            }
        }
        let (code, _) = match portal_request(
            &conn,
            IFACE_REMOTEDESKTOP,
            "SelectDevices",
            &dev_tok,
            &(session_handle.as_ref(), dev_opts),
        ) {
            Ok(r) => r,
            Err(e) => {
                close_on_err(&conn, &session_handle);
                return Err(e);
            }
        };
        if code != 0 {
            close_on_err(&conn, &session_handle);
            bail!("RemoteDesktop.SelectDevices failed with code {code}");
        }
    }

    // 3. ScreenCast.SelectSources
    let src_tok = next_token("sources");
    let mut src_opts: HashMap<&str, Value<'_>> = HashMap::new();
    src_opts.insert("handle_token", Value::from(src_tok.as_str()));
    let types = if caps.source_types & SOURCE_MONITOR != 0 {
        SOURCE_MONITOR
    } else if caps.source_types & SOURCE_VIRTUAL != 0 {
        SOURCE_VIRTUAL
    } else {
        SOURCE_MONITOR
    };
    let cursor_mode = if caps.cursor_modes & CURSOR_METADATA != 0 {
        CURSOR_METADATA
    } else if caps.cursor_modes & CURSOR_EMBEDDED != 0 {
        CURSOR_EMBEDDED
    } else {
        CURSOR_HIDDEN
    };
    src_opts.insert("types", Value::U32(types));
    src_opts.insert("multiple", Value::Bool(true));
    src_opts.insert("cursor_mode", Value::U32(cursor_mode));
    if !use_rd && caps.screencast_version >= 4 {
        src_opts.insert("persist_mode", Value::U32(2));
        if let Some(tok) = restore_token {
            src_opts.insert("restore_token", Value::from(tok));
        }
    }
    let (code, _) = match portal_request(
        &conn,
        IFACE_SCREENCAST,
        "SelectSources",
        &src_tok,
        &(session_handle.as_ref(), src_opts),
    ) {
        Ok(r) => r,
        Err(e) => {
            close_on_err(&conn, &session_handle);
            return Err(e);
        }
    };
    if code != 0 {
        close_on_err(&conn, &session_handle);
        bail!("ScreenCast.SelectSources failed with code {code}");
    }

    // 4. Start
    let start_tok = next_token("start");
    let mut start_opts: HashMap<&str, Value<'_>> = HashMap::new();
    start_opts.insert("handle_token", Value::from(start_tok.as_str()));
    let (code, start_res) = match portal_request(
        &conn,
        main_iface,
        "Start",
        &start_tok,
        &(session_handle.as_ref(), "", start_opts),
    ) {
        Ok(r) => r,
        Err(e) => {
            close_on_err(&conn, &session_handle);
            return Err(e);
        }
    };
    if code == 1 {
        close_on_err(&conn, &session_handle);
        return Ok(OpenOutcome::Cancelled);
    }
    if code != 0 {
        close_on_err(&conn, &session_handle);
        bail!("{main_iface}.Start failed with response code {code}");
    }

    // Persist only after the request is confirmed to belong to the current
    // controller group; a stale prompt must not authorize a later connection.
    let restore_token = start_res
        .get("restore_token")
        .and_then(|v| <&str>::try_from(v).ok())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned);

    let granted_devices = if use_rd {
        start_res
            .get("devices")
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(DEVICE_KEYBOARD | DEVICE_POINTER)
    } else {
        0
    };

    let wl_outputs = wlr::outputs().unwrap_or_default();
    let streams = parse_portal_streams(&start_res, &wl_outputs)?;
    if streams.is_empty() {
        close_on_err(&conn, &session_handle);
        bail!("portal Start returned no PipeWire video streams");
    }

    // 5. ScreenCast.OpenPipeWireRemote
    let empty_opts: HashMap<&str, Value<'_>> = HashMap::new();
    let pw_reply = match conn.call_method(
        Some(PORTAL_DEST),
        PORTAL_PATH,
        Some(IFACE_SCREENCAST),
        "OpenPipeWireRemote",
        &(session_handle.as_ref(), empty_opts),
    ) {
        Ok(r) => r,
        Err(e) => {
            close_on_err(&conn, &session_handle);
            return Err(e).context("ScreenCast.OpenPipeWireRemote");
        }
    };
    let zfd: ZOwnedFd = match pw_reply.body().deserialize() {
        Ok(fd) => fd,
        Err(e) => {
            close_on_err(&conn, &session_handle);
            return Err(e).context("deserialize PipeWire remote fd");
        }
    };
    let pw_fd: OwnedFd = zfd.into();
    let generation = NEXT_GEN.fetch_add(1, Ordering::Relaxed);
    info!(
        generation,
        streams = streams.len(),
        remote_desktop = use_rd,
        devices = granted_devices,
        cursor_mode,
        "Wayland desktop portal session opened"
    );

    Ok(OpenOutcome::Opened(PortalSession {
        generation,
        conn,
        session_handle,
        pw_fd,
        streams,
        cursor_mode,
        has_pointer: (granted_devices & DEVICE_POINTER) != 0,
        has_keyboard: (granted_devices & DEVICE_KEYBOARD) != 0,
        restore_token,
    }))
}

#[derive(Debug, Clone)]
struct RawStreamProp {
    node_id: u32,
    id: Option<String>,
    position: Option<(i32, i32)>,
    size: Option<(u32, u32)>,
}

fn parse_portal_streams(
    results: &HashMap<String, OwnedValue>,
    wl_outputs: &[OutputInfo],
) -> Result<Vec<PortalStream>> {
    let Some(streams_val) = results.get("streams") else {
        return Ok(Vec::new());
    };
    let raw_list: Vec<(u32, HashMap<String, OwnedValue>)> = streams_val
        .try_clone()
        .context("clone streams value")?
        .try_into()
        .context("deserialize portal streams array")?;

    let parsed: Vec<RawStreamProp> = raw_list
        .into_iter()
        .map(|(node_id, props)| {
            let id = props
                .get("id")
                .and_then(|v| <&str>::try_from(v).ok())
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    props
                        .get("mapping_id")
                        .and_then(|v| <&str>::try_from(v).ok())
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                });
            let position = props.get("position").and_then(|v| {
                v.try_clone()
                    .ok()
                    .and_then(|c| <(i32, i32)>::try_from(c).ok())
            });
            let size = props
                .get("size")
                .and_then(|v| {
                    v.try_clone()
                        .ok()
                        .and_then(|c| <(i32, i32)>::try_from(c).ok())
                })
                .filter(|&(w, h)| w > 0 && h > 0)
                .map(|(w, h)| (w as u32, h as u32));
            RawStreamProp {
                node_id,
                id,
                position,
                size,
            }
        })
        .collect();

    Ok(match_streams_to_outputs(&parsed, wl_outputs))
}

fn match_streams_to_outputs(
    streams: &[RawStreamProp],
    wl_outputs: &[OutputInfo],
) -> Vec<PortalStream> {
    let mut used_outputs = HashSet::new();
    let mut list = Vec::with_capacity(streams.len());

    for (idx, s) in streams.iter().enumerate() {
        let matched = wl_outputs
            .iter()
            .enumerate()
            .find(|(oi, o)| {
                !used_outputs.contains(oi) && s.id.as_deref().is_some_and(|id| id == o.name)
            })
            .or_else(|| {
                wl_outputs
                    .iter()
                    .enumerate()
                    .find(|(oi, o)| !used_outputs.contains(oi) && s.position == Some((o.x, o.y)))
            })
            .or_else(|| {
                (streams.len() == 1 && wl_outputs.len() == 1)
                    .then(|| wl_outputs.first().map(|o| (0, o)))
                    .flatten()
                    .filter(|(oi, _)| !used_outputs.contains(oi))
            });

        if let Some((oi, out)) = matched {
            used_outputs.insert(oi);
            let (lw, lh) = s.size.unwrap_or((out.logical_width, out.logical_height));
            let (x, y) = s.position.unwrap_or((out.x, out.y));
            list.push(PortalStream {
                node_id: s.node_id,
                name: out.name.clone(),
                x,
                y,
                width: out.width,
                height: out.height,
                logical_width: lw.max(1),
                logical_height: lh.max(1),
                primary: out.primary,
            });
        } else {
            let (lw, lh) = s.size.unwrap_or((1920, 1080));
            let (x, y) = s.position.unwrap_or(((idx as i32) * lw as i32, 0));
            let name =
                s.id.clone()
                    .unwrap_or_else(|| format!("Display-{}", idx + 1));
            list.push(PortalStream {
                node_id: s.node_id,
                name,
                x,
                y,
                width: lw.max(1),
                height: lh.max(1),
                logical_width: lw.max(1),
                logical_height: lh.max(1),
                primary: x == 0 && y == 0,
            });
        }
    }

    list.sort_by(|a, b| (!a.primary, a.x, a.y, &a.name).cmp(&(!b.primary, b.x, b.y, &b.name)));
    if !list.is_empty() && !list.iter().any(|s| s.primary) {
        list[0].primary = true;
    }
    list
}

// ───────────────────────────── 空闲熄屏 / 睡眠抑制（Linux） ─────────────────────────────

pub enum IdleInhibit {
    ScreenSaver {
        conn: Connection,
        cookie: u32,
    },
    Portal {
        conn: Connection,
        request: OwnedObjectPath,
    },
}

impl Drop for IdleInhibit {
    fn drop(&mut self) {
        match self {
            Self::ScreenSaver { conn, cookie } => {
                let _ = conn.call_method(
                    Some("org.freedesktop.ScreenSaver"),
                    "/org/freedesktop/ScreenSaver",
                    Some("org.freedesktop.ScreenSaver"),
                    "UnInhibit",
                    &(*cookie,),
                );
            }
            Self::Portal { conn, request } => {
                let _ = conn.call_method(
                    Some(PORTAL_DEST),
                    request.as_ref(),
                    Some(IFACE_REQUEST),
                    "Close",
                    &(),
                );
            }
        }
    }
}

/// 远程会话期间抑制 Linux 桌面自动熄屏与空闲睡眠（优先 `org.freedesktop.ScreenSaver`，回退 `org.freedesktop.portal.Inhibit`）
pub fn inhibit_idle(reason: &str) -> Option<IdleInhibit> {
    let conn = Connection::session().ok()?;
    if let Ok(reply) = conn.call_method(
        Some("org.freedesktop.ScreenSaver"),
        "/org/freedesktop/ScreenSaver",
        Some("org.freedesktop.ScreenSaver"),
        "Inhibit",
        &("Airhand", reason),
    ) && let Ok(cookie) = reply.body().deserialize::<u32>()
    {
        debug!(
            cookie,
            "inhibited Linux screensaver via org.freedesktop.ScreenSaver"
        );
        return Some(IdleInhibit::ScreenSaver { conn, cookie });
    }

    let tok = next_token("inhibit");
    let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
    opts.insert("handle_token", Value::from(Str::from(tok.as_str())));
    opts.insert("reason", Value::from(Str::from(reason)));
    // flags: 4 = Suspend, 8 = Idle
    if let Ok(reply) = conn.call_method(
        Some(PORTAL_DEST),
        PORTAL_PATH,
        Some(IFACE_INHIBIT),
        "Inhibit",
        &("", 12u32, opts),
    ) && let Ok(request) = reply.body().deserialize::<OwnedObjectPath>()
    {
        debug!(path = %request, "inhibited Linux idle/suspend via xdg-desktop-portal");
        return Some(IdleInhibit::Portal { conn, request });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_prompt_does_not_apply_to_reconnected_controller() {
        let mut state = ManagerState::default();
        state.active_sessions.insert(1);
        state.opening = true;
        let old_epoch = state.request_epoch;
        state.active_sessions.clear();
        state.request_epoch += 1;
        state.active_sessions.insert(2);
        assert!(!state.finish_opening(old_epoch));
        assert!(!state.opening);
        assert!(!state.denied);
        assert!(state.finish_opening(state.request_epoch));
    }

    #[test]
    fn does_not_guess_which_monitor_was_shared() {
        let outputs = vec![
            OutputInfo {
                global_name: 1,
                name: "A".into(),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                logical_width: 1920,
                logical_height: 1080,
                primary: true,
            },
            OutputInfo {
                global_name: 2,
                name: "B".into(),
                x: 1920,
                y: 0,
                width: 1920,
                height: 1080,
                logical_width: 1920,
                logical_height: 1080,
                primary: false,
            },
        ];
        let raw = vec![RawStreamProp {
            node_id: 10,
            id: None,
            position: None,
            size: Some((1920, 1080)),
        }];
        let matched = match_streams_to_outputs(&raw, &outputs);
        assert_ne!(matched[0].name, "A");
        assert_ne!(matched[0].name, "B");
    }

    #[test]
    fn matches_portal_streams_with_hidpi_wl_outputs() {
        let wl = vec![
            OutputInfo {
                global_name: 1,
                name: "eDP-1".into(),
                x: 0,
                y: 0,
                width: 2880,
                height: 1800,
                logical_width: 1440,
                logical_height: 900,
                primary: true,
            },
            OutputInfo {
                global_name: 2,
                name: "DP-1".into(),
                x: 1440,
                y: 0,
                width: 3840,
                height: 2160,
                logical_width: 2560,
                logical_height: 1440,
                primary: false,
            },
        ];
        // Mutter / KWin 的 streams 只给逻辑 position 和逻辑 size，没有 connector id
        let raw = vec![
            RawStreamProp {
                node_id: 52,
                id: None,
                position: Some((1440, 0)),
                size: Some((2560, 1440)),
            },
            RawStreamProp {
                node_id: 49,
                id: None,
                position: Some((0, 0)),
                size: Some((1440, 900)),
            },
        ];
        let matched = match_streams_to_outputs(&raw, &wl);
        assert_eq!(matched.len(), 2);
        // 主显示器排第一，物理像素取自 wl_output，逻辑尺寸保留给门户绝对坐标注入
        assert_eq!(matched[0].name, "eDP-1");
        assert_eq!(matched[0].node_id, 49);
        assert_eq!((matched[0].width, matched[0].height), (2880, 1800));
        assert_eq!(
            (matched[0].logical_width, matched[0].logical_height),
            (1440, 900)
        );
        assert!(matched[0].primary);

        assert_eq!(matched[1].name, "DP-1");
        assert_eq!(matched[1].node_id, 52);
        assert_eq!((matched[1].width, matched[1].height), (3840, 2160));
        assert_eq!(
            (matched[1].logical_width, matched[1].logical_height),
            (2560, 1440)
        );
    }
}
