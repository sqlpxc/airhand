//! One menu for the native status item and the Linux StatusNotifierItem.
//! Only the GPUI shell acts on clicks. No host locks, window handles or
//! clipboard operations cross the boundary into a menu callback.

use crate::hub::Destination;
use airhand_host::config::ServerChoice;
use airhand_host::management::{Action, PermissionPane};
use airhand_host::status::{self, AppStatus, AwdlView, HostRuntime};
use airhand_host::tr;
use airhand_link::ServerState;
use airhand_updater::{Release, UpdateState, UpdateStatus};
use anyhow::Result;
use async_channel::Sender;
use image::RgbaImage;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux::Backend;
#[cfg(any(windows, target_os = "macos"))]
mod native;
#[cfg(any(windows, target_os = "macos"))]
use native::Backend;

#[derive(Debug, Clone)]
pub enum Event {
    Open,
    Navigate(Destination),
    Action(Action),
    CopyCode(CopyCode),
    Install {
        expected: Release,
        manual: bool,
    },
    #[cfg(target_os = "macos")]
    ReceiveFiles,
    #[cfg(target_os = "macos")]
    CancelReceive,
    /// There is no way back to the console through a tray icon.
    Unavailable,
    Quit,
}

/// A queued click must still refer to the registration and code shown in
/// that menu, even if the host replaced the pin at the same address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyCode {
    choice: ServerChoice,
    expected: u32,
}

impl CopyCode {
    pub fn current(&self, st: &AppStatus) -> Option<String> {
        let server = &self.choice.server;
        if st.shared_relay(server)?.relay.choice != self.choice {
            return None;
        }
        let code = st.control_code(server)?;
        (code == self.expected).then(|| format!("{code:06}"))
    }
}

pub struct Tray(Backend);

/// Call after the GPUI event loop starts, and keep the handle on that thread.
pub fn create(tx: Sender<Event>, state: &AppStatus, update: &UpdateStatus) -> Result<Tray> {
    Ok(Tray(Backend::new(tx, Model::new(state, update))?))
}

impl Tray {
    pub fn refresh(&mut self, state: &AppStatus, update: &UpdateStatus) {
        self.0.refresh(Model::new(state, update));
    }
}

struct Icons<T> {
    online: T,
    offline: T,
}

impl<T: Clone> Icons<T> {
    fn load(convert: impl Fn(RgbaImage) -> Result<T>) -> Result<Self> {
        let online =
            image::load_from_memory(include_bytes!("../../assets/icons/32x32.png"))?.into_rgba8();
        let mut offline = online.clone();
        for image::Rgba([r, g, b, a]) in offline.pixels_mut() {
            let luma = (u32::from(*r) * 30 + u32::from(*g) * 59 + u32::from(*b) * 11) / 100;
            let grey = (luma * 3 / 4 + 40) as u8;
            *r = grey;
            *g = grey;
            *b = grey;
            *a = (u32::from(*a) * 85 / 100) as u8;
        }
        Ok(Self {
            online: convert(online)?,
            offline: convert(offline)?,
        })
    }

    fn get(&self, online: bool) -> T {
        if online { &self.online } else { &self.offline }.clone()
    }
}

struct Model {
    online: bool,
    tooltip: String,
    rows: Vec<Row>,
}

enum Row {
    Label(String),
    Separator,
    Button(String, Event),
    /// Applied value, and the request to make if the switch is enabled.
    Check(String, bool, Option<Action>),
}

use Row::{Button, Check, Label, Separator};

#[derive(Debug, PartialEq)]
enum Target<'a> {
    Install(&'a Release, bool),
    Copy(&'a CopyCode),
}

impl Row {
    // The same label can describe different assets or relay identities.
    fn target(&self) -> Option<Target<'_>> {
        match self {
            Button(_, Event::Install { expected, manual }) => {
                Some(Target::Install(expected, *manual))
            }
            Button(_, Event::CopyCode(code)) => Some(Target::Copy(code)),
            _ => None,
        }
    }

    fn event(&self) -> Option<Event> {
        match self {
            Button(_, event) => Some(event.clone()),
            Check(_, _, Some(action)) => Some(Event::Action(action.clone())),
            _ => None,
        }
    }
}

impl Model {
    fn new(st: &AppStatus, update: &UpdateStatus) -> Self {
        let mut model = Self::host(st);
        let rows = &mut model.rows;
        #[cfg(target_os = "macos")]
        if let (id, title, true) = airhand_clipboard::clipfiles::macos::menu_item() {
            match id {
                "receive_files" => rows.push(Button(title, Event::ReceiveFiles)),
                "cancel_receive" => rows.push(Button(title, Event::CancelReceive)),
                _ => {}
            }
        }
        if let Some(row) = update_row(update) {
            if let UpdateState::Available { release } = &update.state {
                let v = &release.version;
                model
                    .tooltip
                    .push_str(&tr!("\n有新版本 v{v}", "\nUpdate available: v{v}"));
            }
            rows.push(row);
        }
        rows.push(Separator);
        rows.push(Button(
            tr!("设置…", "Settings…"),
            Event::Navigate(Destination::Settings),
        ));
        preferences(rows, st, status::awdl());
        rows.push(Separator);
        #[cfg(target_os = "macos")]
        if status::can_uninstall() {
            rows.push(Button(
                tr!("卸载 Airhand…", "Uninstall Airhand…"),
                Event::Action(Action::Uninstall),
            ));
        }
        rows.push(Button(tr!("退出 Airhand", "Quit Airhand"), Event::Quit));
        model
    }

    fn host(st: &AppStatus) -> Self {
        let online = st.online();
        let running = st.runtime() == HostRuntime::Running;
        let controlled = running && !st.host.controllers.is_empty();
        let mut tooltip = headline(st);
        let mut rows = vec![Label(tooltip.clone())];
        if controlled {
            let summary = controlled_by(st);
            rows.push(Label(format!("● {summary}")));
            tooltip.push_str(&format!("\n{summary}"));
        }
        rows.push(Separator);
        rows.push(Button(tr!("打开 Airhand", "Open Airhand"), Event::Open));
        rows.push(Button(
            tr!("本机…", "This device…"),
            Event::Navigate(Destination::Local),
        ));
        if running && !st.host.terminals.is_empty() {
            let count = st.host.terminals.len();
            rows.push(Button(
                tr!("本机终端 · {count}…", "Local terminals · {count}…"),
                Event::Navigate(Destination::LocalTerminals),
            ));
        }
        if let Some(lan) = st.shared_lan() {
            let label = match lan.server {
                ServerState::Connected if lan.pairing_locked => {
                    tr!("⚠ 局域网配对已暂停", "⚠ LAN pairing paused")
                }
                ServerState::Connected => tr!("局域网地址与二维码…", "LAN addresses and QR codes…"),
                ServerState::Connecting => tr!("局域网启动中…", "Starting LAN…"),
                ServerState::Disconnected { .. } => tr!("⚠ 局域网不可用", "⚠ LAN unavailable"),
            };
            rows.push(Button(label, Event::Navigate(Destination::Local)));
        }
        let single = st.shared_lan().is_none() && st.shared_relays().count() == 1;
        for relay in st.shared_relays() {
            let choice = &relay.relay.choice;
            let server = &choice.server;
            let current = st.control_code(server);
            if let Some(expected) = current {
                let code = airhand_proto::format_code(expected);
                // Never surface private addresses or multiple domains' codes
                // together on hover. The explicit menu identifies each relay.
                if single {
                    tooltip.push_str(&format!("\n{code}"));
                }
                rows.push(Button(
                    tr!(
                        "{server}  ·  复制控制码 {code}",
                        "{server}  ·  Copy control code {code}"
                    ),
                    Event::CopyCode(CopyCode {
                        choice: choice.clone(),
                        expected,
                    }),
                ));
            } else {
                let status = match relay.server {
                    ServerState::Connected => tr!("正在获取控制码…", "Waiting for a control code…"),
                    ServerState::Connecting => tr!("正在连接…", "Connecting…"),
                    ServerState::Disconnected { .. } => tr!("未连接", "Offline"),
                };
                rows.push(Label(format!("{server}  ·  {status}")));
            }
            if current.is_some() && relay.pairing_locked {
                rows.push(Button(
                    tr!(
                        "⚠ {server} 配对已暂停，打开本机查看",
                        "⚠ {server}: Pairing paused — open This device"
                    ),
                    Event::Navigate(Destination::Local),
                ));
            }
        }
        if controlled || (running && !st.host.terminals.is_empty()) {
            rows.push(Button(
                tr!(
                    "断开所有控制端和终端",
                    "Disconnect all controllers and terminals"
                ),
                Event::Action(Action::KickAll),
            ));
        }
        if st.runtime() == HostRuntime::Stopped {
            rows.push(Button(
                tr!("⚠ 启动被控端服务", "⚠ Start host service"),
                Event::Action(Action::StartService),
            ));
        }
        // Use only the watcher result. Probing Accessibility here could race
        // the first Screen Recording permission request.
        if let Some(missing) = st.missing_permissions {
            if missing.screen {
                rows.push(Button(
                    tr!(
                        "⚠ 允许屏幕与系统录音…",
                        "⚠ Allow Screen & System Audio Recording…"
                    ),
                    Event::Action(Action::OpenPermission {
                        pane: PermissionPane::Screen,
                    }),
                ));
            }
            if missing.input && st.host.view_only != Some(true) {
                rows.push(Button(
                    tr!("⚠ 允许辅助功能…", "⚠ Allow Accessibility…"),
                    Event::Action(Action::OpenPermission {
                        pane: PermissionPane::Input,
                    }),
                ));
            }
        }
        Self {
            online,
            tooltip,
            rows,
        }
    }
}

fn headline(st: &AppStatus) -> String {
    match st.runtime() {
        HostRuntime::Stopped => return tr!("被控端服务未运行", "Host service isn't running"),
        HostRuntime::Elsewhere => {
            return tr!(
                "被控端在屏幕前的另一个用户那里运行",
                "The host runs for the other user at the screen"
            );
        }
        HostRuntime::Starting => return tr!("被控端服务正在启动…", "Host service is starting…"),
        HostRuntime::Running => {}
    }
    let total = st.shared_relays().count();
    let lan = st.shared_lan().map(|lan| match lan.server {
        ServerState::Connected => tr!("局域网监听中", "Listening on LAN"),
        ServerState::Connecting => tr!("局域网启动中…", "Starting LAN…"),
        ServerState::Disconnected { .. } => tr!("局域网不可用", "LAN unavailable"),
    });
    if total == 0 {
        return lan.unwrap_or_else(|| {
            tr!(
                "未共享本机 · 本机 → 共享与配对",
                "Not sharing · This device → Sharing & pairing"
            )
        });
    }
    let connected = st
        .shared_relays()
        .filter(|r| r.server == ServerState::Connected)
        .count();
    let mut title = tr!(
        "在线服务器：{connected}/{total}",
        "Relays online: {connected}/{total}"
    );
    if let Some(lan) = lan {
        title.push_str(" · ");
        title.push_str(&lan);
    }
    title
}

fn controlled_by(st: &AppStatus) -> String {
    let n = st.host.controllers.len();
    let files = st.host.controllers.iter().filter(|c| c.files).count();
    if files > 0 {
        return match (files, n - files) {
            (1, 0) => tr!("1 个文件传输会话", "1 file transfer session"),
            (_, 0) => tr!("{files} 个文件传输会话", "{files} file transfer sessions"),
            _ => tr!(
                "已连接 {n} 个会话，含 {files} 个文件传输",
                "{n} connected sessions · File transfers: {files}"
            ),
        };
    }
    if st.host.controllers.iter().all(|c| c.view_only) {
        return match n {
            1 => tr!("1 个设备正在观看", "1 device is viewing this screen"),
            _ => tr!("{n} 个设备正在观看", "{n} devices are viewing this screen"),
        };
    }
    match n {
        1 => tr!("正在被 1 个控制端控制", "Being controlled by 1 controller"),
        _ => tr!(
            "正在被 {n} 个控制端控制",
            "Being controlled by {n} controllers"
        ),
    }
}

fn preferences(rows: &mut Vec<Row>, st: &AppStatus, awdl: Option<AwdlView>) {
    if st.runtime() == HostRuntime::Running {
        if let Some(on) = st.host.lock_on_end {
            rows.push(Check(
                tr!("结束远程后锁屏", "Lock the screen when remote control ends"),
                on,
                Some(Action::SetLockOnEnd { on: !on }),
            ));
        }
        #[cfg(target_os = "macos")]
        if let Some(on) = st.host.prevent_sleep {
            rows.push(Check(
                tr!("不自动睡眠", "Prevent automatic sleeping"),
                on,
                Some(Action::SetPreventSleep { on: !on }),
            ));
        }
    }
    #[cfg(windows)]
    if let Some(on) = st.user_autostart {
        rows.push(Check(
            tr!("登录时自动启动", "Start when you sign in"),
            on,
            Some(Action::SetAutostart { on: !on }),
        ));
    } else if let Some(service) = st.service {
        rows.push(Check(
            tr!("开机自动启动", "Start with Windows"),
            service.autostart,
            service.connected.then_some(Action::SetAutostart {
                on: !service.autostart,
            }),
        ));
    }
    #[cfg(target_os = "linux")]
    if let Some(item) = st.linux_autostart {
        rows.push(Check(
            tr!("登录时自动启动", "Start at login"),
            item.on,
            item.enabled
                .then_some(Action::SetAutostart { on: !item.on }),
        ));
        if item.note.is_some() {
            rows.push(Button(
                tr!("⚠ 检查登录启动项…", "⚠ Check login item…"),
                Event::Navigate(Destination::Settings),
            ));
        }
    }
    #[cfg(target_os = "macos")]
    if let Some(item) = st.login_item {
        use airhand_host::login_item::State;
        let on = item == State::On;
        let title = match item {
            State::NeedsApproval => tr!("允许登录时自动启动…", "Allow Open at Login…"),
            State::NotInstalled => tr!(
                "登录时自动启动（先移入应用程序文件夹）",
                "Open at Login (move Airhand to Applications first)"
            ),
            _ => tr!("登录时自动启动", "Open at Login"),
        };
        rows.push(Check(
            title,
            on,
            (item != State::NotInstalled).then_some(Action::SetAutostart { on: !on }),
        ));
    }
    // AirDrop also applies when this computer is the controller.
    if let Some(v) = awdl {
        rows.push(Check(
            tr!(
                "远程控制时暂停隔空投送",
                "Pause AirDrop during remote control"
            ),
            v.on,
            (!v.busy).then_some(Action::SetPauseAwdl { on: !v.on }),
        ));
        if v.busy {
            rows.push(Label(tr!("正在安装组件…", "Installing the helper…")));
        } else if v.problem.is_some() {
            rows.push(Button(
                tr!(
                    "⚠ 重新安装暂停隔空投送的组件…",
                    "⚠ Reinstall the helper that pauses AirDrop…"
                ),
                Event::Action(Action::RepairAwdl),
            ));
        } else if v.paused {
            rows.push(Label(tr!("隔空投送已暂停", "AirDrop is paused")));
        }
    }
}

fn update_row(update: &UpdateStatus) -> Option<Row> {
    if !update.enabled {
        return None;
    }
    let release = update.state.release()?;
    let v = &release.version;
    let manual = update.installable().is_none();
    let button = |title| {
        Button(
            title,
            Event::Install {
                expected: release.clone(),
                manual,
            },
        )
    };
    Some(match &update.state {
        UpdateState::Available { .. } => {
            let title = if !manual {
                tr!("⬆ 更新到 v{v}", "⬆ Update to v{v}")
            } else {
                tr!(
                    "⬆ 有新版本 v{v}（打开下载页面）",
                    "⬆ v{v} is available (open the download page)"
                )
            };
            button(title)
        }
        UpdateState::Downloading {
            received, total, ..
        } => {
            let pct = (u128::from(*received) * 100)
                .checked_div(u128::from(*total))
                .unwrap_or(0)
                .min(100);
            Label(tr!("正在下载 v{v}… {pct}%", "Downloading v{v}… {pct}%"))
        }
        UpdateState::Installing { .. } => Label(tr!("正在安装 v{v}…", "Installing v{v}…")),
        UpdateState::Failed { .. } => {
            let title = if manual {
                tr!(
                    "⚠ 没能更新到 v{v}（打开下载页面）",
                    "⚠ Couldn't update to v{v} (open the download page)"
                )
            } else {
                tr!(
                    "⚠ 没能更新到 v{v}（重试）",
                    "⚠ Couldn't update to v{v} (retry)"
                )
            };
            button(title)
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests;
