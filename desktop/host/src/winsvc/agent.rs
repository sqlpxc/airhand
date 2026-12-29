//! `--agent`：系统服务在控制台会话里以 SYSTEM 身份启动的被控端（见 [`super::service`]）。
//!
//! 和直接运行时进程内的被控端是同一套代码（[`HostService`]），区别只是没有托盘：
//! 状态和命令经命名管道交给各个托盘（[`super::ipc`]）。服务通过本次启动的命名事件通知它退出；
//! 服务进程意外退出时它也退出。关掉开机自动启动时，托盘不在就不运行被控端（见 [`super::ipc::Listener`]）。

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use tracing::{info, warn};
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
use windows::Win32::System::Threading::CreateMutexW;
use windows::core::w;

use crate::runtime::HostService;
use crate::{config, status};

/// 没有托盘，不允许无人值守。服务也应正常停止，不当成被控端崩溃重启。
pub(super) const NO_TRAY: i32 = 2;

pub fn run(args: &[String]) -> i32 {
    super::init_debug_logging();
    crate::enable_dpi_awareness();
    // 双显卡电脑上桌面复制要找对显卡：在用到 DXGI 之前
    crate::runtime::capture::ignore_gpu_preference();

    // 同一时刻只能有一个被控端（服务保证这一点；这里防止手动运行的 --agent 和服务里的同时注册）
    let _single = unsafe {
        match CreateMutexW(None, true, w!("Global\\Airhand.Host")) {
            Ok(h) if GetLastError() != ERROR_ALREADY_EXISTS => h,
            _ => {
                warn!("another Airhand host is already running");
                return 1;
            }
        }
    };

    let handles = match super::agent_stop::open(args) {
        Ok(handles) => handles,
        Err(e) => {
            warn!("cannot monitor the service: {e:#}");
            return 1;
        }
    };

    // Firewall rules survive hard resets. Clear any previous grant before
    // starting a listener, even if the tray isn't configured to auto-start.
    super::firewall::cleanup();

    // Only setup creates the machine configuration. A missing or corrupt
    // profile is never consent to register a replacement host.
    if let Err(e) = config::check_host_profile() {
        warn!("cannot safely load the service profile: {e:#}");
        return 1;
    }
    config::keep_file();
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(e) => {
            warn!("could not start host runtime: {e}");
            return 1;
        }
    };
    let code = runtime.block_on(async {
        // 服务要求停止时，即使还在等托盘也马上退出。取消 hosting 会 drop HostService：
        // 断开所有会话、关闭到服务器的连接，再做下面的锁屏和显示器恢复。
        tokio::select! {
            biased;
            result = super::agent_stop::wait(handles) => match result {
                Ok(()) => 0,
                Err(e) => {
                    warn!("service wait failed: {e:#}");
                    1
                }
            },
            code = hosting() => code,
        }
    });
    info!(code, "stopping the host");
    // 还有远程控制（连着的、断线了在等的）就当它结束了：先锁屏，再恢复本机的显示器（见 runtime::ending）
    crate::runtime::ending::shutdown();
    // 虚拟显示器恢复原样：停用它，防窥撤下的本机显示器放回去（服务最多等 5 秒，这里最多等 5 秒）
    crate::runtime::virtual_display::shutdown();
    std::thread::sleep(Duration::from_millis(300));
    // A service-stop thread can still be waiting on the parent process.
    runtime.shutdown_timeout(Duration::from_secs(1));
    // The service normally performs the final sweep, but the parent itself
    // can have exited unexpectedly.
    super::firewall::cleanup();
    code
}

async fn hosting() -> i32 {
    let autostart = config::settings().autostart;
    let listener = match super::ipc::Listener::listen(autostart).await {
        Ok(listener) => listener,
        Err(e) => {
            warn!("the tray can't reach the host: {e:#}");
            return if autostart { 1 } else { NO_TRAY };
        }
    };
    info!(version = config::VERSION, "host started");
    let hub = status::new_hub();
    let host = HostService::start(hub.clone());
    let _monitor = airhand_link::tasks::OwnedTask(tokio::spawn(super::firewall::monitor(
        hub.clone(),
        host.commands(),
    )));
    let agent = super::ipc::Agent {
        cmds: host.commands(),
        autostart: Arc::new(watch::Sender::new(autostart)),
    };
    // 剪贴板里的文件交给托盘（见 super::clip）
    tokio::spawn(super::clip::serve());
    listener.serve(hub, agent).await;
    NO_TRAY
}
