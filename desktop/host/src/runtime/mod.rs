//! 整机只有一份桌面运行时。每个允许共享的中转地址分别注册、重连和授权。

mod annotation;
#[cfg(windows)]
mod application;
pub(crate) mod audio;
mod camera;
pub mod capture;
pub(crate) mod clock;
mod cursor;
#[cfg(windows)]
pub mod desktop;
mod device_action;
#[cfg(any(windows, target_os = "linux"))]
pub(crate) mod dock;
pub mod encoder;
pub mod ending;
#[cfg(any(windows, target_os = "macos"))]
pub(crate) mod file_access;
#[cfg(any(windows, target_os = "macos"))]
mod file_manager;
pub(crate) mod gamepad;
pub mod gate;
mod input;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod mic;
mod pace;
mod pipeline;
mod power;
mod relays;
#[cfg(target_os = "macos")]
pub(crate) mod sck;
pub mod screen;
mod session;
pub mod terminal;
#[cfg(windows)]
mod user_process;
pub mod virtual_display;
#[cfg(target_os = "linux")]
pub mod wayland;
#[cfg(target_os = "linux")]
pub mod x11;

use std::sync::Arc;
#[cfg(windows)]
use std::sync::Mutex;

use airhand_link::files::LocalFs;
use tracing::{info, warn};

pub(crate) use relays::Command;
pub use relays::{HostService, RelayAction};

use crate::config;
use crate::status::StatusHub;

/// 在"每显示器 DPI 感知"上下文中执行（线程级）。
///
/// DXGI 返回的是物理像素坐标，而 DPI 未感知的线程调用 `GetSystemMetrics` 等 API 会得到
/// 缩放后的逻辑坐标，两者混用会导致鼠标位置错位。所有涉及坐标的调用都包在这里面。
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn dpi_aware<T>(f: impl FnOnce() -> T) -> T {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::UI::HiDpi::{
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
        };
        let old = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let r = f();
        if !old.is_invalid() {
            SetThreadDpiAwarenessContext(old);
        }
        r
    }
    #[cfg(not(windows))]
    f()
}

/// 整个被控端缺少的系统权限：`(屏幕与系统录音, 辅助功能)`，true = 缺少。Wayland 的授权是每会话独立的。
pub(crate) fn missing_permissions() -> (bool, bool) {
    #[cfg(target_os = "macos")]
    {
        let p = macos::permissions();
        (!p.screen, !p.input)
    }
    #[cfg(not(target_os = "macos"))]
    {
        (false, false)
    }
}

/// 走 Wi-Fi、AWDL 开着（只有 macOS 看，见 `crate::awdl::hint`）：告诉控制端画面可能周期性地卡顿
pub(crate) fn awdl_hint() -> bool {
    #[cfg(target_os = "macos")]
    {
        crate::awdl::hint()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// 本机复制的文件交给谁读（公告给控制端，它粘贴时来取）：一般是本进程直接读（[`LocalFs`]）；
/// Windows 服务里的被控端是 SYSTEM，交给托盘以登录的用户的身份读（见 `winsvc::clip`），没有托盘就不公告。
/// 一个都不在了（剪贴板里的路径都没了）时也不公告
pub(crate) async fn clip_provider(
    paths: Vec<std::path::PathBuf>,
) -> Option<Arc<dyn airhand_link::files::Provider>> {
    #[cfg(windows)]
    if crate::winsvc::is_agent() {
        return crate::winsvc::clip::provider(paths).await;
    }
    let local = tokio::task::spawn_blocking(move || LocalFs::new(&paths))
        .await
        .ok()?;
    (!local.is_empty()).then(|| Arc::new(local) as Arc<dyn airhand_link::files::Provider>)
}

/// 托盘菜单里切换"结束远程后锁屏"（见 [`ending`]）：写进 config.toml，马上生效，托盘里跟着变。
/// 写不进去就不改（不然重新启动之后又变回去，和菜单里看到的不一样）。要写文件：不在主线程、异步任务里调用
pub fn set_lock_on_end(hub: &StatusHub, on: bool) {
    match config::save_lock_on_end(on) {
        Ok(()) => {
            ending::set_lock_on_end(on);
            info!(
                on,
                "locking the screen when the remote control ends: changed"
            );
        }
        Err(e) => warn!("can't change locking the screen when the remote control ends: {e:#}"),
    }
    // 勾选项被点击时系统已经翻转了勾选状态：没改成也要按现在的刷新一次
    let on = ending::lock_on_end();
    hub.send_modify(|s| s.host.lock_on_end = Some(on));
}

/// 同时控制桌面的会话共用键鼠。只在创建新的一套时读取，不在改设置时插拔设备。
#[cfg(windows)]
static USB_KEYBOARD_MOUSE: std::sync::LazyLock<Mutex<bool>> =
    std::sync::LazyLock::new(|| Mutex::new(config::settings().usb_keyboard_mouse));

#[cfg(windows)]
fn usb_keyboard_mouse() -> bool {
    *USB_KEYBOARD_MOUSE.lock().unwrap()
}

#[cfg(windows)]
pub fn set_usb_keyboard_mouse(hub: &StatusHub, on: bool) {
    // 多个托盘可以同时修改：按保存顺序更新偏好和界面。
    let mut preference = USB_KEYBOARD_MOUSE.lock().unwrap();
    if let Err(e) = config::save_usb_keyboard_mouse(on) {
        warn!("can't save the USB keyboard and mouse setting: {e:#}");
        return;
    }
    *preference = on;
    hub.send_modify(|s| s.host.usb_keyboard_mouse = Some(on));
}

/// 菜单栏图标的菜单里切换"不自动睡眠"（macOS，见 `power`）：写进 config.toml，马上生效，菜单里跟着变。
/// 写不进去就不改（理由同 [`set_lock_on_end`]）。要写文件：不在主线程、异步任务里调用
pub fn set_prevent_sleep(hub: &StatusHub, on: bool) {
    match config::save_prevent_sleep(on) {
        Ok(()) => {
            power::set_prevent_sleep(on);
            info!(on, "preventing automatic sleep: changed");
        }
        Err(e) => warn!("can't change preventing automatic sleep: {e:#}"),
    }
    let on = power::prevent_sleep();
    hub.send_modify(|s| s.host.prevent_sleep = Some(on));
}

/// 采集失败是不是因为缺少系统权限（这种情况由会话用 `Notice::MissingPermissions` 单独说明）。
pub(crate) fn missing_permission(e: &anyhow::Error) -> bool {
    #[cfg(target_os = "macos")]
    {
        e.chain().any(|c| c.is::<macos::PermissionDenied>())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = e;
        false
    }
}

fn init_host(hub: &StatusHub) {
    clock::init();
    let lock_on_end = Some(ending::lock_on_end());
    // 不自动睡眠只有 macOS 有（菜单里只在知道现在的设置时显示）
    let prevent_sleep = cfg!(target_os = "macos").then(power::prevent_sleep);
    let remote_terminal = Some(terminal::allowed());
    #[cfg(any(windows, target_os = "macos"))]
    let remote_files = Some(file_access::allowed());
    #[cfg(not(any(windows, target_os = "macos")))]
    let remote_files = None;
    #[cfg(windows)]
    let usb_keyboard_mouse = Some(usb_keyboard_mouse());
    #[cfg(not(windows))]
    let usb_keyboard_mouse = None;
    #[cfg(windows)]
    let virtual_display_gpu = virtual_display::available().then(virtual_display::gpu::preference);
    #[cfg(not(windows))]
    let virtual_display_gpu = None;
    #[cfg(any(windows, target_os = "macos"))]
    let privacy_settings = Some(virtual_display::settings::current());
    #[cfg(not(any(windows, target_os = "macos")))]
    let privacy_settings = None;
    hub.send_modify(|s| {
        s.host.view_only = Some(gate::DesktopGate::view_only_enabled());
        s.host.lock_on_end = lock_on_end;
        s.host.prevent_sleep = prevent_sleep;
        s.host.remote_terminal = remote_terminal;
        s.host.remote_files = remote_files;
        s.host.usb_keyboard_mouse = usb_keyboard_mouse;
        s.host.virtual_display_gpu = virtual_display_gpu;
        s.host.privacy_settings = privacy_settings;
    });
}
