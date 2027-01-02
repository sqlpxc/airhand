//! 被控端状态，托盘菜单和主窗口的"本机"据此刷新（主窗口看的是 [`HostView`]）。
//!
//! 被控端和控制端不互斥：被控端一直运行（本进程里，或者 Windows 安装版的系统服务里），打开主窗口时本机照样能被控制。

use std::{net::SocketAddr, sync::Arc};

use airhand_link::ServerState;
use airhand_link::host::terminal::LocalTerm;
use airhand_link::lan::NAMESPACE;
use airhand_proto::signal::Peer;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::config::{HostRelay, LanSettings, ServerChoice};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppStatus {
    /// 被控端
    pub host: HostStatus,
    /// Windows 安装版：被控端运行在系统服务里（见 `crate::winsvc`）；被控端在本进程里运行时为 `None`
    pub service: Option<ServiceStatus>,
    /// Windows 仅为当前用户安装（见 `winsvc::user`）：登录时自动启动打开了没有。
    /// 为所有用户安装、调试构建直接运行时为 `None`
    #[cfg(windows)]
    pub user_autostart: Option<bool>,
    #[cfg(target_os = "linux")]
    pub linux_autostart: Option<AutostartView>,
    #[cfg(target_os = "linux")]
    pub wayland_diagnostic: Option<crate::runtime::wayland::Diagnostic>,
    /// macOS：登录时自动启动（见 [`crate::login_item`]）。不是从 App 运行（开发时直接运行可执行文件）、
    /// 或者还没查到时为 `None`
    #[cfg(target_os = "macos")]
    pub login_item: Option<crate::login_item::State>,
    /// macOS：还没授予的权限。托盘和主页只读监视任务的结果，启动时不要抢在录屏请求前查询辅助功能。
    pub missing_permissions: Option<Permissions>,
}

/// A service disconnect may leave the previous agent's snapshot in the hub.
/// Gate local actions and display of credentials on the current runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostRuntime {
    Running,
    Stopped,
    Starting,
    Elsewhere,
}

impl AppStatus {
    pub fn runtime(&self) -> HostRuntime {
        match self.service {
            None => HostRuntime::Running,
            Some(s) if s.connected => HostRuntime::Running,
            Some(s) if !s.running => HostRuntime::Stopped,
            Some(s) if s.elsewhere => HostRuntime::Elsewhere,
            Some(_) => HostRuntime::Starting,
        }
    }

    /// Disabled entries belong in Settings, not the sharing UI. A previous
    /// service session's snapshot must never supply actions or credentials.
    pub fn shared_relays(&self) -> impl Iterator<Item = &RelayStatus> {
        let running = self.runtime() == HostRuntime::Running;
        self.host
            .relays
            .iter()
            .filter(move |r| running && r.relay.enabled && r.relay.choice.server != NAMESPACE)
    }

    pub fn online(&self) -> bool {
        self.ready(NAMESPACE)
            || self
                .shared_relays()
                .any(|r| r.server == ServerState::Connected)
    }

    pub fn shared_lan(&self) -> Option<&LanStatus> {
        (self.runtime() == HostRuntime::Running && self.host.lan.settings.enabled)
            .then_some(&self.host.lan)
    }

    pub(crate) fn ready(&self, server: &str) -> bool {
        if server == NAMESPACE {
            return self
                .shared_lan()
                .is_some_and(|lan| lan.server == ServerState::Connected);
        }
        self.control_code(server).is_some()
    }

    pub fn shared_relay(&self, server: &str) -> Option<&RelayStatus> {
        self.shared_relays()
            .find(|r| r.relay.choice.server == server)
    }

    pub fn control_code(&self, server: &str) -> Option<u32> {
        self.shared_relay(server)?.control_code()
    }

    pub fn pairing_code(&self, server: &str) -> Option<&str> {
        if server == NAMESPACE {
            return self.shared_lan()?.pairing_code();
        }
        self.shared_relay(server)?.pairing_code()
    }

    pub fn relay_view(&self, server: &str) -> Option<RelayView> {
        if server == NAMESPACE {
            return self.shared_lan().map(RelayView::lan);
        }
        self.shared_relay(server).map(RelayView::of)
    }
}

/// One independent host registration. Neither its index nor its control code
/// identifies a relay: different servers can allocate the same code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayStatus {
    pub relay: HostRelay,
    pub server: ServerState,
    /// 控制码（已连接时有效）
    pub code: Option<u32>,
    /// 配对码（6 位数字，见 `airhand_proto::handshake` 的"配对"）。`None`：还不知道（被控端还没启动、托盘还没连上服务里的被控端）
    pub pairing: Option<String>,
    /// 有人多次输错配对码，配对暂停了：本机用户换一个配对码才恢复
    pub pairing_locked: bool,
    /// 配对过的控制端有几个
    pub paired: usize,
    pub pairing_unsaved: bool,
}

impl RelayStatus {
    pub fn new(relay: HostRelay) -> Self {
        Self {
            relay,
            server: ServerState::Connecting,
            code: None,
            pairing: None,
            pairing_locked: false,
            paired: 0,
            pairing_unsaved: false,
        }
    }

    // Only called on entries selected by AppStatus::shared_relays.
    fn control_code(&self) -> Option<u32> {
        self.code.filter(|code| {
            self.server == ServerState::Connected
                && (airhand_proto::CODE_MIN..=airhand_proto::CODE_MAX).contains(code)
        })
    }

    fn pairing_code(&self) -> Option<&str> {
        // A registration may lose its code before its connection state
        // changes. Never pair against a missing or outgoing registration.
        self.control_code()?;
        valid_pairing(self.pairing.as_deref(), self.pairing_locked)
    }
}

fn valid_pairing(pairing: Option<&str>, locked: bool) -> Option<&str> {
    pairing.filter(|code| {
        !locked
            && code.len() == airhand_proto::PAIRING_DIGITS
            && code.bytes().all(|b| b.is_ascii_digit())
    })
}

/// LAN never occupies a relay slot and never has a registration code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LanStatus {
    pub settings: LanSettings,
    pub server: ServerState,
    pub addresses: Vec<SocketAddr>,
    pub pairing: Option<String>,
    pub pairing_locked: bool,
    pub paired: usize,
    pub pairing_unsaved: bool,
}

impl Default for LanStatus {
    fn default() -> Self {
        Self::new(LanSettings::default())
    }
}

impl LanStatus {
    pub(crate) fn new(settings: LanSettings) -> Self {
        Self {
            settings,
            server: ServerState::Connecting,
            addresses: Vec::new(),
            pairing: None,
            pairing_locked: false,
            paired: 0,
            pairing_unsaved: false,
        }
    }

    fn pairing_code(&self) -> Option<&str> {
        if self.server != ServerState::Connected {
            return None;
        }
        valid_pairing(self.pairing.as_deref(), self.pairing_locked)
    }
}

/// 被控端的状态。Windows 安装版由系统服务里的被控端经命名管道发给托盘（见 `winsvc::ipc`）
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostStatus {
    pub relays: Vec<RelayStatus>,
    pub lan: LanStatus,
    #[cfg(windows)]
    #[serde(default)]
    pub lan_firewall: Option<crate::winsvc::firewall::Status>,
    /// 正在控制本机的控制端
    pub controllers: Vec<Controller>,
    /// 远程控制结束后锁屏（见 `runtime::ending`）。`None`：还没收到被控端的设置。
    pub lock_on_end: Option<bool>,
    /// 不自动睡眠（macOS，菜单栏图标的菜单里切换，见 `runtime::power`）。`None`：这个平台没有这一项（Windows、Linux）、
    /// 被控端还没启动，菜单里不显示这一项
    pub prevent_sleep: Option<bool>,
    /// 允许远程终端（见 `runtime::terminal`）。`None`：还没收到被控端的设置。
    pub remote_terminal: Option<bool>,
    #[serde(default)]
    pub remote_files: Option<bool>,
    pub view_only: Option<bool>,
    /// 本机仍在运行的终端（包含没有控制端连着的）。不包含输出和接回凭证。
    pub terminals: Vec<LocalTerm>,
    /// Windows 被控端的 USB 键鼠偏好。
    pub usb_keyboard_mouse: Option<bool>,
    /// Windows 虚拟显示器选卡。None：不可用；空字符串：自动选择。
    pub virtual_display_gpu: Option<String>,
    /// Windows、macOS：被控端的防窥策略，Windows 还可选择防窥方式。
    pub privacy_settings: Option<PrivacySettings>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrivacySettings {
    pub policy: crate::config::PrivacyPolicy,
    /// `None`：这个系统不能选择隐私屏保。
    pub saver: Option<bool>,
    /// 仅支持隐私屏保的系统能设置。
    #[serde(rename = "saverUsb")]
    pub saver_usb: Option<bool>,
    pub image: bool,
    /// 更换图片后 `image` 仍为 true，设置页也要知道保存的结果。图片本身不放进状态。
    pub revision: u32,
    pub failed: bool,
}

/// Windows 安装版：系统服务里的被控端
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServiceStatus {
    /// 托盘连上了服务里的被控端（没连上时 [`AppStatus::host`] 没有意义）
    pub connected: bool,
    /// 服务在运行（没连上的话：被控端正在启动，或者在另一个用户的会话里）
    pub running: bool,
    /// 本会话不是控制台会话：被控端在屏幕前的另一个用户那里运行（快速切换用户、远程桌面）
    pub elsewhere: bool,
    /// 开机自动启动
    pub autostart: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Controller {
    pub relay: String,
    pub session_id: u64,
    pub peer: Peer,
    /// 端到端握手之后才有：安全码（控制端显示的是同一个，见 `airhand_proto::handshake`）
    pub safety: Option<String>,
    /// 开的是远程终端（不看画面，见 `runtime::terminal`）
    pub terminal: bool,
    #[serde(default)]
    pub files: bool,
    pub application: bool,
    pub extension: bool,
    pub view_only: bool,
}

pub type StatusHub = Arc<watch::Sender<AppStatus>>;

pub fn new_hub() -> StatusHub {
    Arc::new(watch::Sender::new(AppStatus::default()))
}

// ───────────────────────────── 主窗口的"本机" ─────────────────────────────

/// Include the port or relay pin to invalidate pending interactions on change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostChoice {
    Relay(ServerChoice),
    Lan(u16),
}

impl HostChoice {
    pub fn namespace(&self) -> &str {
        match self {
            Self::Relay(choice) => &choice.server,
            Self::Lan(_) => NAMESPACE,
        }
    }

    pub fn current(&self, status: &AppStatus) -> bool {
        match self {
            Self::Relay(choice) => status
                .shared_relay(&choice.server)
                .is_some_and(|r| r.relay.choice == *choice),
            Self::Lan(port) => status
                .shared_lan()
                .is_some_and(|lan| lan.settings.port == *port),
        }
    }
}

/// Shared access controls for a live relay registration or LAN listener.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayView {
    pub choice: HostChoice,
    pub server: ServerState,
    /// 控制码（6 位数字，连上服务器时才有）
    pub code: Option<String>,
    pub pairing: Option<String>,
    pub pairing_locked: bool,
    pub paired: usize,
    pub pairing_unsaved: bool,
}

impl RelayView {
    fn of(r: &RelayStatus) -> Self {
        Self {
            choice: HostChoice::Relay(r.relay.choice.clone()),
            server: r.server.clone(),
            code: r.control_code().map(|c| format!("{c:06}")),
            pairing: r.pairing_code().map(str::to_owned),
            pairing_locked: r.pairing_locked,
            paired: r.paired,
            pairing_unsaved: r.pairing_unsaved,
        }
    }

    fn lan(lan: &LanStatus) -> Self {
        Self {
            choice: HostChoice::Lan(lan.settings.port),
            server: lan.server.clone(),
            code: None,
            pairing: lan.pairing_code().map(str::to_owned),
            pairing_locked: lan.pairing_locked,
            paired: lan.paired,
            pairing_unsaved: lan.pairing_unsaved,
        }
    }

    pub fn ready(&self) -> bool {
        self.server == ServerState::Connected
            && (matches!(self.choice, HostChoice::Lan(_)) || self.code.is_some())
    }
}

/// 主窗口里"本机"那一块（主页的控制码、配对码、谁在控制本机，设置里本机的选项）显示的。
/// 由 GPUI 订阅 [`StatusHub`] 后在本进程生成，不参与服务 IPC。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostView {
    pub runtime: HostRuntime,
    pub relays: Vec<RelayView>,
    pub lan: LanSettings,
    pub lan_access: Option<RelayView>,
    pub lan_addresses: Vec<SocketAddr>,
    #[cfg(windows)]
    pub lan_firewall: Option<crate::winsvc::firewall::Status>,
    pub controllers: Vec<ControllerView>,
    /// 开机 / 登录时自动启动。`None`：这里没有这一项（例如便携版）
    pub autostart: Option<AutostartView>,
    pub lock_on_end: Option<bool>,
    pub remote_terminal: Option<bool>,
    pub remote_files: Option<bool>,
    pub view_only: Option<bool>,
    #[cfg(target_os = "linux")]
    pub wayland_mode: Option<crate::config::wayland::Mode>,
    #[cfg(target_os = "linux")]
    pub wayland_diagnostic: Option<crate::runtime::wayland::Diagnostic>,
    pub terminals: Vec<LocalTerm>,
    pub usb_keyboard_mouse: Option<bool>,
    pub virtual_display_gpu: Option<String>,
    pub privacy_settings: Option<PrivacySettings>,
    pub prevent_sleep: Option<bool>,
    /// macOS：远程控制时暂停隔空投送
    pub pause_awdl: Option<AwdlView>,
    /// macOS：还没授予的权限（都授予了、不是 macOS 时为 `None`）
    pub permissions: Option<Permissions>,
    /// Windows：被标记成了 Windows To Go，用不了硬件编码
    pub windows_to_go: bool,
    /// Windows：仅为当前用户安装（不能控制锁屏和 UAC）
    pub user_install: bool,
    /// macOS：可以在设置或托盘菜单里卸载（是从 App 运行的）
    pub can_uninstall: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControllerView {
    pub relay: String,
    pub id: u64,
    pub name: String,
    pub ip: String,
    pub safety: Option<String>,
    pub terminal: bool,
    pub files: bool,
    pub application: bool,
    pub extension: bool,
    pub view_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutostartView {
    pub on: bool,
    /// 能不能切换（Windows 安装版没连上服务里的被控端时不能；macOS 不在"应用程序"文件夹里时不能）
    pub enabled: bool,
    /// macOS：`notInstalled`（先拖进"应用程序"文件夹）、`needsApproval`（要在系统设置里允许）
    pub note: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AwdlView {
    pub on: bool,
    /// 正在安装组件（等用户输入管理员密码）
    pub busy: bool,
    /// 正暂停着
    pub paused: bool,
    /// 打开着却没做成：`missing`（组件不见了）、`outdated`（要更新）、`failed`（没能暂停），点一下重新安装
    pub problem: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Permissions {
    /// 缺"屏幕与系统录音"
    pub screen: bool,
    /// 缺"辅助功能"
    pub input: bool,
}

impl HostView {
    pub fn relay(&self, server: &str) -> Option<&RelayView> {
        if server == NAMESPACE {
            return self.lan_access.as_ref();
        }
        self.relays.iter().find(|r| r.choice.namespace() == server)
    }

    pub fn of(st: &AppStatus) -> Self {
        let h = &st.host;
        let runtime = st.runtime();
        Self {
            runtime,
            relays: st.shared_relays().map(RelayView::of).collect(),
            lan: if runtime == HostRuntime::Running {
                h.lan.settings
            } else {
                LanSettings::default()
            },
            lan_access: st.relay_view(NAMESPACE),
            lan_addresses: if st.ready(NAMESPACE) {
                h.lan.addresses.clone()
            } else {
                Vec::new()
            },
            #[cfg(windows)]
            lan_firewall: h
                .lan_firewall
                .clone()
                .filter(|_| runtime == HostRuntime::Running),
            controllers: h
                .controllers
                .iter()
                .filter(|_| runtime == HostRuntime::Running)
                .map(|c| ControllerView {
                    relay: c.relay.clone(),
                    id: c.session_id,
                    name: c.peer.name.clone(),
                    ip: c.peer.ip.to_string(),
                    safety: c.safety.as_ref().filter(|_| st.ready(&c.relay)).cloned(),
                    terminal: c.terminal,
                    files: c.files,
                    application: c.application,
                    extension: c.extension,
                    view_only: c.view_only,
                })
                .collect(),
            autostart: autostart(st),
            lock_on_end: h.lock_on_end,
            remote_terminal: h.remote_terminal,
            remote_files: h.remote_files,
            view_only: h.view_only,
            #[cfg(target_os = "linux")]
            wayland_mode: crate::runtime::wayland::active().then(crate::config::wayland::current),
            #[cfg(target_os = "linux")]
            wayland_diagnostic: st.wayland_diagnostic,
            terminals: if runtime == HostRuntime::Running {
                h.terminals.clone()
            } else {
                Vec::new()
            },
            usb_keyboard_mouse: h.usb_keyboard_mouse,
            virtual_display_gpu: h.virtual_display_gpu.clone(),
            privacy_settings: h.privacy_settings,
            prevent_sleep: h.prevent_sleep,
            pause_awdl: awdl(),
            permissions: st.missing_permissions,
            windows_to_go: windows_to_go(),
            user_install: user_install(st),
            can_uninstall: can_uninstall(),
        }
    }
}

#[cfg(windows)]
fn autostart(st: &AppStatus) -> Option<AutostartView> {
    if let Some(on) = st.user_autostart {
        return Some(AutostartView {
            on,
            enabled: true,
            note: None,
        });
    }
    st.service.map(|s| AutostartView {
        on: s.autostart,
        enabled: s.connected,
        note: None,
    })
}

#[cfg(target_os = "macos")]
fn autostart(st: &AppStatus) -> Option<AutostartView> {
    use crate::login_item::State;
    st.login_item.map(|s| AutostartView {
        on: s == State::On,
        enabled: s != State::NotInstalled,
        note: match s {
            State::NotInstalled => Some("notInstalled"),
            State::NeedsApproval => Some("needsApproval"),
            State::On | State::Off => None,
        },
    })
}

#[cfg(target_os = "linux")]
fn autostart(st: &AppStatus) -> Option<AutostartView> {
    st.linux_autostart
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn autostart(_: &AppStatus) -> Option<AutostartView> {
    None
}

#[cfg(target_os = "macos")]
pub fn awdl() -> Option<AwdlView> {
    use crate::awdl::Installed;
    let v = crate::awdl::view();
    let problem = match (v.installed, &v.error) {
        _ if !v.enabled || v.busy => None,
        (Installed::No, _) => Some("missing"),
        (Installed::Outdated, _) => Some("outdated"),
        (Installed::Yes, Some(_)) => Some("failed"),
        (Installed::Yes, None) => None,
    };
    Some(AwdlView {
        on: v.enabled,
        busy: v.busy,
        paused: v.paused,
        problem,
    })
}

#[cfg(not(target_os = "macos"))]
pub fn awdl() -> Option<AwdlView> {
    None
}

#[cfg(target_os = "macos")]
impl Permissions {
    pub fn missing(p: crate::runtime::macos::Permissions) -> Option<Self> {
        (!p.screen || !p.input).then_some(Self {
            screen: !p.screen,
            input: !p.input,
        })
    }
}

#[cfg(windows)]
fn windows_to_go() -> bool {
    crate::runtime::encoder::windows_to_go()
}

#[cfg(not(windows))]
fn windows_to_go() -> bool {
    false
}

#[cfg(windows)]
fn user_install(st: &AppStatus) -> bool {
    st.user_autostart.is_some()
}

#[cfg(not(windows))]
fn user_install(_: &AppStatus) -> bool {
    false
}

#[cfg(target_os = "macos")]
pub fn can_uninstall() -> bool {
    crate::login_item::bundle().is_some()
}

#[cfg(not(target_os = "macos"))]
fn can_uninstall() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "a.example:443";
    const B: &str = "b.example:443";

    fn relay(server: &str) -> RelayStatus {
        let mut r = RelayStatus::new(HostRelay {
            choice: ServerChoice::new(server, "").unwrap(),
            enabled: true,
        });
        assert_eq!(r.server, ServerState::Connecting);
        assert!(r.code.is_none() && r.pairing.is_none() && !r.pairing_locked && r.paired == 0);
        r.code = Some(123456);
        r.pairing = Some("001122".into());
        r
    }

    #[test]
    fn lan_only_view_needs_a_live_listener_not_a_control_code() {
        let mut st = AppStatus::default();
        st.host.lan = LanStatus {
            settings: LanSettings {
                enabled: true,
                port: 4534,
            },
            server: ServerState::Connected,
            addresses: vec![
                "192.168.1.2:4534".parse().unwrap(),
                "[fd00::1]:4534".parse().unwrap(),
            ],
            pairing: Some("001122".into()),
            ..Default::default()
        };
        st.host.controllers.push(Controller {
            relay: NAMESPACE.to_owned(),
            session_id: 42,
            peer: Peer {
                name: "guest".into(),
                ip: [192, 168, 1, 3].into(),
            },
            safety: Some("123 456".into()),
            terminal: false,
            files: false,
            application: false,
            extension: false,
            view_only: true,
        });
        assert!(st.online());
        assert_eq!(st.shared_relays().count(), 0);
        assert_eq!(st.control_code(NAMESPACE), None);
        assert_eq!(st.pairing_code(NAMESPACE), Some("001122"));
        let view = HostView::of(&st);
        assert_eq!(view.lan_addresses, st.host.lan.addresses);
        assert_eq!(view.controllers[0].safety.as_deref(), Some("123 456"));
        assert!(view.relay(NAMESPACE).unwrap().ready());
        assert!(view.relay(NAMESPACE).unwrap().code.is_none());
        let roundtrip = serde_json::to_vec(&st.host).unwrap();
        assert_eq!(
            serde_json::from_slice::<HostStatus>(&roundtrip).unwrap(),
            st.host
        );
        st.host.lan.pairing_locked = true;
        assert!(st.pairing_code(NAMESPACE).is_none());
        st.host.lan.pairing_locked = false;
        st.host.lan.server = ServerState::Connecting;
        assert!(st.pairing_code(NAMESPACE).is_none());
        assert!(HostView::of(&st).lan_addresses.is_empty());
        st.host.lan.server = ServerState::Connected;
        st.service = Some(ServiceStatus {
            connected: false,
            running: true,
            elsewhere: true,
            autostart: true,
        });
        assert!(!st.online());
        let view = HostView::of(&st);
        assert!(view.lan_access.is_none() && view.lan_addresses.is_empty());
        assert!(view.controllers.is_empty());
    }

    #[test]
    fn only_the_requested_live_registration_exposes_credentials() {
        let mut app = AppStatus::default();
        assert!(!app.online());
        let a = relay(A);
        let mut b = relay(B);
        b.server = ServerState::Connected;
        b.relay.enabled = false;
        app.host.relays = vec![a, b];
        assert!(!app.online());
        for address in [A, B, "absent"] {
            assert_eq!(app.control_code(address), None);
            assert_eq!(app.pairing_code(address), None);
        }
        let view = HostView::of(&app);
        assert_eq!(view.relays.len(), 1);
        assert!(view.relay(B).is_none());
        assert!(view.relay(A).unwrap().pairing.is_none());

        app.host.relays[1].relay.enabled = true;
        assert!(app.online());
        assert_eq!(app.control_code(B), Some(123456));
        assert_eq!(app.pairing_code(B), Some("001122"));
        assert_eq!(app.control_code(A), None);
        assert_eq!(app.pairing_code(A), None);
        app.host.relays[0].server = ServerState::Connected;
        app.host.relays[0].pairing_locked = true;
        app.host.relays.reverse();
        let view = HostView::of(&app);
        assert!(view.relay(A).unwrap().pairing.is_none());
        assert_eq!(view.relay(B).unwrap().pairing.as_deref(), Some("001122"));
        assert_eq!(app.control_code(A), Some(123456));
        assert_eq!(app.pairing_code(A), None);
        app.host.relays[0].server = ServerState::Disconnected {
            reason: airhand_link::Problem::ServerTimeout,
        };
        assert!(app.online());
        assert_eq!(app.control_code(B), None);
        assert_eq!(app.pairing_code(B), None);
    }

    #[test]
    fn malformed_credentials_are_not_projected() {
        let mut app = AppStatus::default();
        let mut r = relay(A);
        r.server = ServerState::Connected;
        app.host.relays.push(r);
        for code in [None, Some(99999), Some(1000000)] {
            app.host.relays[0].code = code;
            assert!(app.online());
            let view = app.relay_view(A).unwrap();
            assert!(view.code.is_none() && view.pairing.is_none());
        }
        app.host.relays[0].code = Some(123456);
        for pairing in ["12345", "12x456"] {
            app.host.relays[0].pairing = Some(pairing.into());
            assert!(app.pairing_code(A).is_none());
        }
    }

    #[test]
    fn disconnected_service_never_exposes_stale_codes() {
        let mut app = AppStatus::default();
        let mut r = relay(A);
        r.server = ServerState::Connected;
        app.host.relays.push(r);
        app.service = Some(ServiceStatus {
            connected: true,
            running: true,
            elsewhere: false,
            autostart: true,
        });
        assert_eq!(app.control_code(A), Some(123456));
        assert_eq!(app.pairing_code(A), Some("001122"));
        for (running, elsewhere, runtime) in [
            (false, false, HostRuntime::Stopped),
            (true, false, HostRuntime::Starting),
            (true, true, HostRuntime::Elsewhere),
        ] {
            app.service = Some(ServiceStatus {
                connected: false,
                running,
                elsewhere,
                autostart: true,
            });
            assert_eq!(app.runtime(), runtime);
            assert!(!app.online());
            assert_eq!(app.control_code(A), None);
            assert_eq!(app.pairing_code(A), None);
            assert!(HostView::of(&app).relays.is_empty());
        }
    }

    #[test]
    fn ipc_requires_the_relay_list_and_keeps_sessions_flat() {
        let mut host = HostStatus {
            relays: vec![relay(A), relay(B)],
            remote_files: Some(false),
            controllers: vec![Controller {
                relay: B.to_owned(),
                session_id: 7,
                peer: Peer {
                    name: "guest".into(),
                    ip: [127, 0, 0, 1].into(),
                },
                safety: Some("123 456".into()),
                terminal: false,
                files: true,
                application: false,
                extension: false,
                view_only: true,
            }],
            ..Default::default()
        };
        let mut wire = serde_json::to_value(&host).unwrap();
        assert_eq!(wire["controllers"][0]["relay"], B);
        assert_eq!(
            serde_json::from_value::<HostStatus>(wire.clone()).unwrap(),
            host
        );
        wire.as_object_mut().unwrap().remove("relays");
        assert!(serde_json::from_value::<HostStatus>(wire).is_err());

        host.relays[0].server = ServerState::Connected;
        let mut app = AppStatus {
            host,
            ..Default::default()
        };
        let view = HostView::of(&app);
        assert_eq!(view.controllers[0].relay, B);
        assert_eq!(view.remote_files, Some(false));
        assert!(view.controllers[0].files);
        assert!(view.controllers[0].safety.is_none());
        app.host.relays[1].server = ServerState::Connected;
        assert_eq!(
            HostView::of(&app).controllers[0].safety.as_deref(),
            Some("123 456")
        );
    }
}
