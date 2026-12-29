//! Desktop host runtime. The embedding application owns its Tokio runtime and event loop.
#[macro_use]
pub mod i18n;
#[cfg(target_os = "macos")]
pub mod awdl;
use airhand_clipboard::clipboard;
#[cfg(windows)]
use airhand_clipboard::clipfiles;
pub mod config;
#[cfg(not(target_os = "macos"))]
pub mod console;
#[cfg(test)]
mod e2e;
pub mod local;
#[cfg(target_os = "macos")]
pub mod login_item;
pub mod management;
pub mod runtime;
pub mod single_instance;
pub mod status;
pub mod sysinfo;
pub mod theme;
#[cfg(windows)]
pub mod windows_components;
#[cfg(windows)]
pub mod winsvc;
pub const BACKGROUND_ARG: &str = "--background";
pub static EXITING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn enable_dpi_awareness() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::UI::HiDpi::{
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
        };
        // 清单中已声明；这里再设置一次以防万一（已设置时会返回错误，忽略即可）
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

/// Called by the installed executable before initializing a GUI. The SCM,
/// agent, terminal and window helpers run entirely in this library.
pub fn platform_command() -> Option<i32> {
    // Register before CLI dispatch: --agent starts the host without a GUI.
    #[cfg(windows)]
    clipfiles::set_agent_hooks(clipfiles::AgentHooks {
        active: winsvc::is_agent,
        copied_files: winsvc::clip::copied_files,
        place: winsvc::clip::place,
        withdraw: winsvc::clip::withdraw,
    });
    // Windows：安装包和服务管理器用的命令行（--install、--service、--agent……）
    #[cfg(windows)]
    let code = winsvc::cli();
    // macOS：被控端起来看、换补屏的虚拟显示器的模式的子进程（见 runtime::virtual_display）
    #[cfg(target_os = "macos")]
    let code = runtime::virtual_display::cli();
    #[cfg(not(any(windows, target_os = "macos")))]
    let code = None;
    code
}
