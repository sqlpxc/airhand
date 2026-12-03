//! 全局运行状态（被控端、控制台开没开），托盘菜单据此刷新。
//!
//! 被控端和控制端不互斥：被控端一直运行（本进程里，或者 Windows 安装版的系统服务里），打开控制台时本机照样能被控制。

use std::sync::Arc;

use airhand_link::ServerState;
use airhand_proto::signal::Peer;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppStatus {
    /// 控制台开着：控制端服务（控制台的身份）在运行。和被控端无关，被控端一直运行
    pub console: bool,
    /// 被控端
    pub host: HostStatus,
    /// Windows 安装版：被控端运行在系统服务里（见 [`crate::winsvc`]）；被控端在本进程里运行时为 `None`
    pub service: Option<ServiceStatus>,
    /// Windows 仅为当前用户安装（见 `winsvc::user`）：登录时自动启动打开了没有。
    /// 为所有用户安装、调试构建直接运行时为 `None`
    #[cfg(windows)]
    pub user_autostart: Option<bool>,
    /// macOS：登录时自动启动（见 [`crate::login_item`]）。不是从 App 运行（开发时直接运行可执行文件）、
    /// 或者还没查到时为 `None`
    #[cfg(target_os = "macos")]
    pub(crate) login_item: Option<crate::login_item::State>,
    /// 自动更新（见 [`crate::update`]）：托盘菜单和控制台的设置里显示
    pub update: crate::update::UpdateStatus,
}

/// 被控端的状态。Windows 安装版由系统服务里的被控端经命名管道发给托盘（见 `winsvc::ipc`）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostStatus {
    pub server: ServerState,
    /// 控制码（已连接时有效）
    pub code: Option<u32>,
    /// 正在控制本机的控制端
    pub controllers: Vec<Controller>,
    /// 配对码（6 位数字，见 `airhand_proto::handshake` 的"配对"）。`None`：还不知道（被控端还没启动、托盘还没连上服务里的被控端）
    #[serde(default)]
    pub pairing: Option<String>,
    /// 有人多次输错配对码，配对暂停了：本机用户换一个配对码才恢复
    #[serde(default)]
    pub pairing_locked: bool,
    /// 配对过的控制端有几个
    #[serde(default)]
    pub paired: usize,
    /// 远程控制结束后锁屏（托盘菜单里切换，见 `host::ending`）。`None`：还不知道（被控端还没启动、
    /// 托盘还没连上服务里的被控端、服务里的被控端是旧版本），托盘里不显示这一项
    #[serde(default)]
    pub lock_on_end: Option<bool>,
    /// 不自动睡眠（macOS，菜单栏图标的菜单里切换，见 `host::power`）。`None`：这个平台没有这一项（Windows、Linux）、
    /// 被控端还没启动，菜单里不显示这一项
    #[serde(default)]
    pub prevent_sleep: Option<bool>,
    /// 允许远程终端（托盘菜单里切换，见 `host::terminal`）。`None`：还不知道（被控端还没启动、托盘还没连上服务里的
    /// 被控端、服务里的被控端是旧版本），托盘里不显示这一项
    #[serde(default)]
    pub remote_terminal: Option<bool>,
}

impl Default for HostStatus {
    fn default() -> Self {
        Self {
            server: ServerState::Connecting,
            code: None,
            controllers: Vec::new(),
            pairing: None,
            pairing_locked: false,
            paired: 0,
            lock_on_end: None,
            prevent_sleep: None,
            remote_terminal: None,
        }
    }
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
    pub session_id: u64,
    pub peer: Peer,
    /// 端到端握手之后才有：安全码（控制端显示的是同一个，见 `airhand_proto::handshake`）
    #[serde(default)]
    pub safety: Option<String>,
    /// 开的是远程终端（不看画面，见 `host::terminal`）
    #[serde(default)]
    pub terminal: bool,
}

pub type StatusHub = Arc<watch::Sender<AppStatus>>;

pub fn new_hub() -> StatusHub {
    Arc::new(watch::Sender::new(AppStatus::default()))
}
