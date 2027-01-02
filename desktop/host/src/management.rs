//! 本机窗口和托盘共用的管理操作。只供本机用户调用，不走控制端连接。

#[cfg(target_os = "linux")]
mod autostart;

#[cfg(target_os = "linux")]
pub fn linux_startup(hub: &StatusHub) {
    autostart::update(hub, None);
}

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
mod uninstall;

#[cfg(target_os = "macos")]
pub use macos::mac_startup;
#[cfg(target_os = "macos")]
pub use uninstall::{confirm_uninstall, uninstall};

#[cfg(windows)]
use anyhow::Context;
use anyhow::Result;
#[cfg(windows)]
use tracing::info;
#[cfg(any(windows, target_os = "linux"))]
use tracing::warn;

#[cfg(any(windows, target_os = "linux"))]
use crate::config;
use crate::runtime::{self, Command, RelayAction, terminal::TerminalChunk};
use crate::status::StatusHub;
#[cfg(windows)]
use crate::winsvc::{self, ipc::ToAgent};

/// One active target: the signed-in process or its authenticated service link.
pub enum Hosting {
    InProcess(runtime::HostService),
    #[cfg(windows)]
    Service(winsvc::ipc::AgentLink),
}

/// GPUI 和托盘直接传递类型化操作；服务 IPC 只接受 `winsvc::ipc::ToAgent`。
#[derive(Debug, Clone)]
pub enum Action {
    /// 断开所有正在控制本机的控制端
    KickAll,
    /// 以下操作只影响指定的中转，不接受隐式默认值。
    KickRelay {
        server: String,
    },
    NewCode {
        server: String,
    },
    /// 换一个配对码（暂停了的配对随之恢复）
    NewPairing {
        server: String,
    },
    ForgetPaired {
        server: String,
    },
    SetLockOnEnd {
        on: bool,
    },
    SetViewOnly {
        on: bool,
    },
    SetRemoteTerminal {
        on: bool,
    },
    #[cfg(any(windows, target_os = "macos"))]
    SetRemoteFiles {
        on: bool,
    },
    #[cfg(target_os = "linux")]
    SetWaylandMode {
        mode: config::wayland::Mode,
    },
    EndTerminal {
        number: u32,
    },
    #[cfg(windows)]
    SetUsbKeyboardMouse {
        on: bool,
    },
    #[cfg(windows)]
    SetVirtualDisplayGpu {
        gpu: String,
    },
    #[cfg(any(windows, target_os = "macos"))]
    SetPrivacySettings {
        change: runtime::virtual_display::settings::Change,
    },
    /// macOS：不自动睡眠
    SetPreventSleep {
        on: bool,
    },
    /// 开机 / 登录时自动启动
    SetAutostart {
        on: bool,
    },
    /// 打开“设置 → 通用”时重新读取登录项
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    RefreshAutostart,
    /// Windows 安装版：启动被控端服务
    StartService,
    /// macOS：远程控制时暂停隔空投送
    SetPauseAwdl {
        on: bool,
    },
    /// macOS：重新安装暂停隔空投送的组件
    RepairAwdl,
    /// macOS：打开系统设置里对应的隐私页面
    OpenPermission {
        pane: PermissionPane,
    },
    /// macOS：卸载 Airhand（先确认）
    Uninstall,
    /// 退出 Airhand：被控端也停下，本机不能再被控制
    Quit,
}

#[derive(Debug, Clone, Copy)]
pub enum PermissionPane {
    /// 屏幕与系统录音
    Screen,
    /// 辅助功能
    Input,
}

/// 设置保存后由被控端更新 `hub`，不要在持有状态读锁时调用。
/// `Quit` 和 `Uninstall` 由应用先拦截，只有它能按顺序停止服务、关闭窗口和移除托盘。
pub fn dispatch(h: &Hosting, hub: &StatusHub, action: Action) {
    match action {
        Action::KickAll => match h {
            Hosting::InProcess(host) => host.send(Command::KickAll),
            #[cfg(windows)]
            Hosting::Service(link) => link.send(ToAgent::KickAll),
        },
        Action::KickRelay { server } => relay_action(h, server, RelayAction::Disconnect),
        Action::NewCode { server } => relay_action(h, server, RelayAction::NewCode),
        Action::NewPairing { server } => relay_action(h, server, RelayAction::NewPairing),
        Action::ForgetPaired { server } => relay_action(h, server, RelayAction::ForgetPaired),
        Action::SetLockOnEnd { on } => match h {
            Hosting::InProcess(_) => configure(hub, move |hub| runtime::set_lock_on_end(hub, on)),
            #[cfg(windows)]
            Hosting::Service(link) => link.send(ToAgent::SetLockOnEnd { on }),
        },
        Action::SetViewOnly { on } => match h {
            Hosting::InProcess(_) => configure(hub, move |hub| {
                runtime::gate::DesktopGate::set_view_only(hub, on)
            }),
            #[cfg(windows)]
            Hosting::Service(link) => link.send(ToAgent::SetViewOnly { on }),
        },
        Action::SetRemoteTerminal { on } => match h {
            Hosting::InProcess(_) => {
                configure(hub, move |hub| runtime::terminal::save_allowed(hub, on))
            }
            #[cfg(windows)]
            Hosting::Service(link) => link.send(ToAgent::SetRemoteTerminal { on }),
        },
        #[cfg(any(windows, target_os = "macos"))]
        Action::SetRemoteFiles { on } => match h {
            Hosting::InProcess(_) => {
                configure(hub, move |hub| runtime::file_access::save_allowed(hub, on))
            }
            #[cfg(windows)]
            Hosting::Service(link) => link.send(ToAgent::SetRemoteFiles { on }),
        },
        Action::EndTerminal { number } => match h {
            Hosting::InProcess(_) => runtime::terminal::host().terminate(number),
            #[cfg(windows)]
            Hosting::Service(link) => link.send(ToAgent::EndTerminal { number }),
        },
        #[cfg(target_os = "linux")]
        Action::SetWaylandMode { mode } => {
            if runtime::wayland::active() {
                configure(hub, move |hub| {
                    if config::wayland::set(mode).is_ok() {
                        hub.send_modify(|s| s.wayland_diagnostic = None);
                    } else {
                        warn!("can't save the Wayland sharing mode");
                    }
                });
            }
        }
        #[cfg(windows)]
        Action::SetUsbKeyboardMouse { on } => match h {
            Hosting::Service(link) => link.send(ToAgent::SetUsbKeyboardMouse { on }),
            Hosting::InProcess(_) => {
                configure(hub, move |hub| runtime::set_usb_keyboard_mouse(hub, on))
            }
        },
        #[cfg(windows)]
        Action::SetVirtualDisplayGpu { gpu } => match h {
            Hosting::Service(link) => link.send(ToAgent::SetVirtualDisplayGpu { gpu }),
            Hosting::InProcess(_) => {
                configure(hub, move |hub| runtime::virtual_display::gpu::set(hub, gpu))
            }
        },
        #[cfg(any(windows, target_os = "macos"))]
        Action::SetPrivacySettings { change } => match h {
            #[cfg(windows)]
            Hosting::Service(link) => link.send(ToAgent::SetPrivacySettings { change }),
            Hosting::InProcess(_) => configure(hub, move |hub| {
                runtime::virtual_display::settings::set(hub, change)
            }),
        },
        Action::SetPreventSleep { on } => match h {
            Hosting::InProcess(_) => configure(hub, move |hub| runtime::set_prevent_sleep(hub, on)),
            #[cfg(windows)]
            Hosting::Service(_) => {}
        },
        #[cfg(windows)]
        Action::SetAutostart { on } => set_autostart(h, hub, on),
        #[cfg(target_os = "macos")]
        Action::SetAutostart { on } => macos::set_autostart(hub.clone(), on),
        #[cfg(target_os = "linux")]
        Action::SetAutostart { on } => {
            if hub.borrow().linux_autostart.is_some_and(|v| v.enabled) {
                autostart::update(hub, Some(on));
            }
        }
        #[cfg(target_os = "linux")]
        Action::RefreshAutostart => {
            if hub.borrow().linux_autostart.is_some() {
                autostart::update(hub, None);
            }
        }
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        Action::SetAutostart { .. } => {}
        #[cfg(windows)]
        Action::StartService => {
            std::thread::spawn(|| {
                if let Err(e) = winsvc::start() {
                    warn!("can't start the Airhand service: {e:#}");
                }
            });
        }
        #[cfg(not(windows))]
        Action::StartService => {}
        #[cfg(target_os = "macos")]
        Action::RefreshAutostart => macos::refresh_login_item(hub.clone()),
        #[cfg(target_os = "macos")]
        Action::SetPauseAwdl { on } => {
            if crate::awdl::enabled() != on {
                crate::awdl::toggle();
            }
        }
        #[cfg(target_os = "macos")]
        Action::RepairAwdl => crate::awdl::repair(),
        #[cfg(target_os = "macos")]
        Action::OpenPermission { pane } => runtime::macos::open_privacy_settings(match pane {
            PermissionPane::Screen => runtime::macos::PrivacyPane::ScreenRecording,
            PermissionPane::Input => runtime::macos::PrivacyPane::Accessibility,
        }),
        #[cfg(not(target_os = "macos"))]
        Action::SetPauseAwdl { .. } | Action::RepairAwdl | Action::OpenPermission { .. } => {}
        Action::Quit | Action::Uninstall => {}
    }
}

fn relay_action(h: &Hosting, server: String, action: RelayAction) {
    match h {
        Hosting::InProcess(host) => host.send(Command::Relay { server, action }),
        #[cfg(windows)]
        Hosting::Service(link) => link.send(ToAgent::Relay { server, action }),
    }
}

// 配置写入和驱动查询都可能阻塞；菜单回调不需要处在 Tokio 运行时里。
fn configure(hub: &StatusHub, save: impl FnOnce(&StatusHub) + Send + 'static) {
    let hub = hub.clone();
    std::thread::spawn(move || save(&hub));
}

#[cfg(windows)]
fn set_autostart(h: &Hosting, hub: &StatusHub, on: bool) {
    match h {
        Hosting::Service(link) => link.send(ToAgent::SetAutostart { on }),
        // 仅为当前用户安装：先写配置文件（它为准），再改本用户的启动项。
        Hosting::InProcess(_) if hub.borrow().user_autostart.is_some() => {
            configure(hub, move |hub| {
                match config::save_autostart(on).and_then(|()| winsvc::user::choose_autostart(on)) {
                    Ok(()) => {
                        info!(on, "autostart changed");
                        hub.send_modify(|s| s.user_autostart = Some(on));
                    }
                    Err(e) => warn!("can't change autostart: {e:#}"),
                }
            });
        }
        Hosting::InProcess(_) => {}
    }
}

/// 打开“设置 → 组件”时按需枚举。调用方应在后台线程上执行，避免显卡驱动阻塞界面。
#[cfg(windows)]
pub fn virtual_display_gpus() -> Vec<String> {
    runtime::virtual_display::gpu::names().unwrap_or_else(|e| {
        warn!("can't list virtual display GPUs: {e:#}");
        Vec::new()
    })
}

/// 本机窗口按字节位置只读查看终端。输出不进入全局状态；终端已经关闭时返回 `None`。
pub async fn read_terminal_chunk(
    h: &Hosting,
    number: u32,
    offset: u64,
) -> Result<Option<TerminalChunk>> {
    match h {
        Hosting::InProcess(_) => Ok(runtime::terminal::read(number, offset)),
        #[cfg(windows)]
        Hosting::Service(link) => {
            let reply = link.read_terminal(number, offset);
            tokio::time::timeout(std::time::Duration::from_secs(3), reply)
                .await
                .context("timed out reading the terminal")?
                .context("the Airhand service didn't answer the terminal request")
        }
    }
}

#[cfg(windows)]
#[test]
fn privacy_image_is_not_logged() {
    let action = Action::SetPrivacySettings {
        change: runtime::virtual_display::settings::Change::Image(Some("private-image".into())),
    };
    assert!(!format!("{action:?}").contains("private-image"));
}
