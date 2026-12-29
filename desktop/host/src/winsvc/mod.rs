//! Windows 安装版：被控端作为系统服务运行。
//!
//! 安装包（见 `packaging/windows`）可以为所有用户安装，或者仅为当前用户安装（见 [`user`]：没有系统服务，
//! 被控端在托盘进程里运行）。为所有用户安装时把 airhand.exe 装进 Program Files，然后运行 `airhand.exe --install`
//! 注册系统服务 `Airhand`。同一个 airhand.exe 按命令行参数扮演不同的角色：
//!
//! | 参数 | 角色 | 身份 / 会话 |
//! |---|---|---|
//! | （无） | 托盘和控制台 | 登录的用户，用户自己的会话 |
//! | `--service` | 系统服务：在控制台会话里启动被控端并看护它（`service`） | SYSTEM，会话 0 |
//! | `--agent` | 被控端：连接服务器、采集画面和声音、注入键鼠、同步剪贴板（`agent`） | SYSTEM，控制台会话 |
//! | `--check-host` / `--check-host-user` | 安装前只读检查已有的机器 / 当前用户被控配置，不解密 | 安装时的身份 |
//! | `--install` | 为所有用户安装：复制完文件后注册服务，开机自动启动打开时启动服务 | 管理员 |
//! | `--install-user` | 仅为当前用户安装：复制完文件后记下安装位置（见 [`user`]） | 用户自己 |
//! | `--stop` | 升级：覆盖文件之前停下已安装的这一份 Airhand（服务、托盘） | 安装时的身份 |
//! | `--uninstall` | 卸载：删除这一份注册的东西，停下它；文件由卸载程序删除 | 安装时的身份 |
//! | `--uninstall-vdd` | 删除 Airhand 装的虚拟显示器驱动（卸载时用户勾选了的话） | 管理员 |
//! | `--terminal` | 远程终端的助手：开伪终端、跑用户的 shell，经标准输入输出和被控端说话（见 `runtime::terminal::helper`） | 控制台会话里登录的用户 |
//! | `--capture-window` | 远程应用的助手：检测 WGC 或只采集选定的窗口 | 控制台会话里登录的用户 |
//!
//! `--stop` 和 `--uninstall` 两种安装方式通用，只动属于这个 airhand.exe 的东西（服务运行的是它、记下的安装位置是它）：
//! 另一份安装的服务和托盘不受影响。托盘在一个命名事件上等着被叫退出（[`watch_quit`]），安装包也靠它判断
//! 升级前托盘开着没有、装好后要不要重新打开。
//!
//! * 被控端以 SYSTEM 身份运行在用户的会话里，才能采集和操作 UAC 确认框、锁屏和登录界面（它们在安全桌面上，
//!   见 `runtime::desktop`）。服务跟着"控制台会话"走：切换用户、注销时把被控端挪到新的控制台会话里；
//! * 托盘经命名管道（[`ipc`]）显示被控端的状态、发送命令（断开控制端、更换控制码、开机自动启动）；
//! * 托盘和服务同进同退：打开 Airhand 时启动服务，托盘"退出"时停止服务；服务停止（或者被卸载）时托盘也退出；
//! * 开机自动启动（`config.toml` 的 `autostart`，托盘里可以切换）= 服务的启动类型为"自动" + 登录时启动托盘
//!   （`HKLM\...\Run` 里的 `Airhand`）。在任务管理器的"启动应用"里禁用过它的话，托盘里打开时一并恢复
//!   （见 `STARTUP_APPROVED_KEY`）。关闭后只在当前控制台会话的托盘连着时运行被控端（见 `ipc::Listener`）；
//! * 卸载（`--uninstall`）删除服务和这个启动项，安装包负责清理程序及选定的被控数据；
//! * 服务以 SYSTEM 身份运行安装目录里的程序，所以为所有用户安装时安装包只允许装在 Program Files 里（普通用户改不了）。
//!
//! 服务和被控端没有控制台，日志写到 Windows 调试输出（`OutputDebugString`），用 Sysinternals 的 DebugView
//! （勾选 Capture Global Win32）查看；日志级别同样由 `AIRHAND_LOG` 控制。

mod agent;
mod agent_stop;
pub mod clip;
pub mod firewall;
pub mod ipc;
mod service;
pub mod user;

/// 本进程是服务里的被控端（`--agent`，SYSTEM）
static AGENT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 本进程是服务里的被控端（`--agent`）：以 SYSTEM 身份运行，剪贴板里的文件交给托盘（见 [`clip`]）
pub fn is_agent() -> bool {
    AGENT.load(std::sync::atomic::Ordering::Relaxed)
}

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tracing::{info, warn};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_INSUFFICIENT_BUFFER, ERROR_SERVICE_ALREADY_RUNNING,
    ERROR_SERVICE_CANNOT_ACCEPT_CTRL, ERROR_SERVICE_DOES_NOT_EXIST,
    ERROR_SERVICE_MARKED_FOR_DELETE, ERROR_SERVICE_NOT_ACTIVE, GetLastError, HANDLE, HLOCAL,
    LocalFree, WAIT_OBJECT_0,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, REG_SZ, RegDeleteKeyValueW, RegSetKeyValueW,
};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Services::{
    ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService,
    CreateServiceW, DeleteService, ENUM_SERVICE_TYPE, OpenSCManagerW, OpenServiceW,
    QUERY_SERVICE_CONFIGW, QueryServiceConfigW, QueryServiceStatus, SC_ACTION, SC_ACTION_RESTART,
    SC_HANDLE, SC_MANAGER_ALL_ACCESS, SC_MANAGER_CONNECT, SERVICE_ALL_ACCESS, SERVICE_AUTO_START,
    SERVICE_CHANGE_CONFIG, SERVICE_CONFIG_DESCRIPTION, SERVICE_CONFIG_FAILURE_ACTIONS,
    SERVICE_CONTROL_STOP, SERVICE_DEMAND_START, SERVICE_DESCRIPTIONW, SERVICE_ERROR,
    SERVICE_ERROR_NORMAL, SERVICE_FAILURE_ACTIONSW, SERVICE_NO_CHANGE, SERVICE_QUERY_CONFIG,
    SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START, SERVICE_START_PENDING,
    SERVICE_START_TYPE, SERVICE_STATUS, SERVICE_STOP, SERVICE_STOP_PENDING, SERVICE_STOPPED,
    SERVICE_WIN32_OWN_PROCESS, SetServiceObjectSecurity, StartServiceW,
};
use windows::Win32::System::Threading::{
    CreateEventW, EVENT_MODIFY_STATE, GetCurrentProcessId, INFINITE, OpenEventW, OpenProcess,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW, ResetEvent,
    SetEvent, WaitForMultipleObjects,
};
use windows::core::{HSTRING, PCWSTR, PWSTR, w};

/// Owned kernel object, not a pseudo-handle or a window handle.
struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

// Process, token and event handles are valid across threads in this process.
unsafe impl Send for Owned {}
unsafe impl Sync for Owned {}

/// 系统服务的名称
pub const SERVICE_NAME: &str = "Airhand";
/// 开机启动托盘的注册表位置（为所有用户安装时在 HKLM 下，仅为当前用户安装时在 HKCU 下）
const RUN_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run";
/// 任务管理器的"启动应用"（还有"设置 → 应用 → 启动"）里启用 / 禁用过的启动项记在这里：一项一个值，值名和 [`RUN_KEY`]
/// 里的一样（`Airhand`），没有这个值就是启用。HKLM 的 Run 项记在 HKLM 下，HKCU 的记在 HKCU 下。
/// 删掉 Run 项时系统不会删它：卸载后重新安装，Run 项还被"已禁用"挡着，托盘里勾着自动启动，其实不启动。
/// 所以用户在托盘里打开自动启动时删掉它（[`choose_autostart`]、[`user::choose_autostart`]），安装包在卸载、
/// 第一次安装时也删掉它；按 config.toml 同步时、升级时不动：那是用户在任务管理器里的选择
const STARTUP_APPROVED_KEY: &str =
    r"SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
/// 让托盘退出的命名事件（见 [`watch_quit`]）。每个会话一个，和单实例的互斥体一样（见 `crate::single_instance`）。
/// 安装包看它在不在，判断升级前托盘开着没有
const QUIT_EVENT: &str = r"Local\Airhand.Quit";
/// 服务的访问权限：在系统默认的基础上，允许交互登录的用户（IU）启动（RP）和停止（WP）服务——
/// 打开 Airhand 时启动被控端、在托盘里"退出"时停止它，都不需要管理员权限
const SERVICE_SDDL: &str = "D:(A;;CCLCSWRPWPDTLOCRRC;;;SY)(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;BA)(A;;CCLCSWRPWPLOCRRC;;;IU)(A;;CCLCSWLOCRRC;;;SU)";
/// `DELETE` 访问权限（删除服务）
const DELETE: u32 = 0x0001_0000;

/// 处理安装包和服务管理器使用的命令行参数。返回 `Some(退出码)` 表示已经处理完，进程应该退出；
/// `None` 表示普通启动（托盘）。
pub fn cli() -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let first = args.first()?.as_str();
    let result = match first {
        "--check-host" | "--check-host-user" if args.len() != 1 => {
            Err(anyhow::anyhow!("unexpected arguments"))
        }
        "--check-host" => machine_storage(false),
        "--check-host-user" => user_storage().and_then(|()| install_autostart().map(drop)),
        "--service" => match machine_storage(false) {
            Ok(()) => return Some(service::run()),
            Err(e) => Err(e),
        },
        "--agent" => {
            AGENT.store(true, std::sync::atomic::Ordering::Relaxed);
            match machine_storage(false) {
                Ok(()) => return Some(agent::run(&args[1..])),
                Err(e) => Err(e),
            }
        }
        "--install" => {
            init_console_logging();
            machine_storage(true).and_then(|_| install())
        }
        "--install-user" => {
            init_console_logging();
            user_storage().and_then(|_| user::install())
        }
        "--stop" => {
            init_console_logging();
            stop_for_upgrade()
        }
        "--uninstall" => {
            init_console_logging();
            uninstall()
        }
        "--uninstall-vdd" => {
            init_console_logging();
            crate::runtime::virtual_display::device::uninstall()
        }
        // 标准输出是终端的输出：日志只写到 Windows 调试输出
        "--terminal" => {
            init_debug_logging();
            return Some(crate::runtime::terminal::helper::helper_main(&args[1..]));
        }
        "--capture-window" => {
            init_debug_logging();
            crate::enable_dpi_awareness();
            return Some(crate::runtime::capture::window::helper_main(&args[1..]));
        }
        _ => return None,
    };
    Some(match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{first} failed: {e:#}");
            1
        }
    })
}

// ───────────────────────────── 日志 ─────────────────────────────

fn init_console_logging() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("info")
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .try_init();
}

/// 服务和被控端没有控制台：日志写到 Windows 调试输出，一条日志一次 `OutputDebugString`
fn init_debug_logging() {
    struct DebugOut(Vec<u8>);
    impl std::io::Write for DebugOut {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl Drop for DebugOut {
        fn drop(&mut self) {
            if self.0.is_empty() {
                return;
            }
            let text = format!("Airhand: {}", String::from_utf8_lossy(&self.0));
            unsafe {
                windows::Win32::System::Diagnostics::Debug::OutputDebugStringW(&HSTRING::from(text))
            };
        }
    }
    let filter = tracing_subscriber::EnvFilter::try_from_env("AIRHAND_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,quinn=warn,quinn_proto=warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(|| DebugOut(Vec::new()))
        .with_ansi(false)
        .without_time()
        .try_init();
}

// ───────────────────────────── 服务管理器 ─────────────────────────────

/// 服务管理器的句柄，Drop 时关闭
struct Sc(SC_HANDLE);

impl Drop for Sc {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseServiceHandle(self.0);
        }
    }
}

fn open_scm(access: u32) -> Result<Sc> {
    Ok(Sc(unsafe {
        OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), access)
    }
    .context("OpenSCManager")?))
}

/// 打开 Airhand 服务；不存在时返回 `Ok(None)`
fn open_service(access: u32) -> Result<Option<Sc>> {
    let scm = open_scm(SC_MANAGER_CONNECT)?;
    match unsafe { OpenServiceW(scm.0, &HSTRING::from(SERVICE_NAME), access) } {
        Ok(h) => Ok(Some(Sc(h))),
        Err(e)
            if e.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult()
                || e.code() == ERROR_SERVICE_MARKED_FOR_DELETE.to_hresult() =>
        {
            Ok(None)
        }
        Err(e) => Err(e).context("OpenService"),
    }
}

/// 服务的状态
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// 没有安装（或者已经被卸载）
    Missing,
    /// 查询失败不能当作服务已停止，让托盘自行退出
    Unknown,
    Stopped,
    Starting,
    Running,
    Stopping,
}

pub fn state() -> State {
    let svc = match open_service(SERVICE_QUERY_STATUS) {
        Ok(Some(svc)) => svc,
        Ok(None) => return State::Missing,
        Err(_) => return State::Unknown,
    };
    let mut st = SERVICE_STATUS::default();
    if unsafe { QueryServiceStatus(svc.0, &mut st) }.is_err() {
        return State::Unknown;
    }
    match st.dwCurrentState {
        SERVICE_RUNNING => State::Running,
        SERVICE_START_PENDING => State::Starting,
        SERVICE_STOP_PENDING => State::Stopping,
        SERVICE_STOPPED => State::Stopped,
        // 暂停（不支持）等
        _ => State::Running,
    }
}

/// 服务登记的程序路径（去掉引号和参数）
fn service_exe(svc: &Sc) -> Result<PathBuf> {
    unsafe {
        let mut needed = 0u32;
        match QueryServiceConfigW(svc.0, None, 0, &mut needed) {
            Err(e) if e.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() => {}
            Err(e) => return Err(e).context("QueryServiceConfig"),
            Ok(()) => {}
        }
        // 按 8 字节对齐分配
        let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
        let cfg = buf.as_mut_ptr() as *mut QUERY_SERVICE_CONFIGW;
        QueryServiceConfigW(svc.0, Some(cfg), (buf.len() * 8) as u32, &mut needed)
            .context("QueryServiceConfig")?;
        let cmd = (*cfg).lpBinaryPathName.to_string()?;
        Ok(PathBuf::from(command_exe(&cmd)))
    }
}

/// 从命令行里取出程序路径：`"C:\Program Files\Airhand\airhand.exe" --service` → `C:\Program Files\Airhand\airhand.exe`
fn command_exe(cmd: &str) -> &str {
    let cmd = cmd.trim();
    match cmd.strip_prefix('"') {
        Some(rest) => rest.split('"').next().unwrap_or(rest),
        None => cmd.split(" --").next().unwrap_or(cmd).trim(),
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a.as_os_str().eq_ignore_ascii_case(b.as_os_str()),
        _ => false,
    }
}

/// 这个 airhand.exe 是不是为所有用户安装好了（Airhand 服务运行的就是它）。
/// 是的话被控端在服务里运行；不是的话（仅为当前用户安装、开发时直接运行的调试构建）被控端在本进程里运行。
pub fn installed_here() -> bool {
    let check = || -> Result<bool> {
        let Some(svc) = open_service(SERVICE_QUERY_CONFIG)? else {
            return Ok(false);
        };
        Ok(same_file(&service_exe(&svc)?, &std::env::current_exe()?))
    };
    check().unwrap_or_else(|e| {
        warn!("can't check the Airhand service: {e:#}");
        false
    })
}

/// 这台电脑为所有用户安装了 Airhand：服务在，而且它登记的程序还在（不是卸载失败留下的服务）。
/// 仅为当前用户安装的那一份看到它就不再运行（见 [`user::step_aside`]）
pub fn service_present() -> bool {
    let check = || -> Result<bool> {
        let Some(svc) = open_service(SERVICE_QUERY_CONFIG)? else {
            return Ok(false);
        };
        Ok(service_exe(&svc)?.exists())
    };
    check().unwrap_or_else(|e| {
        warn!("can't check the Airhand service: {e:#}");
        false
    })
}

/// A newly installed machine service takes precedence even when stopped.
/// The caller owns shutdown; a portable host must not change any login item.
pub async fn wait_for_service() {
    wait_for_service_with(Duration::from_secs(2), service_present).await;
}

async fn wait_for_service_with(
    delay: Duration,
    present: impl Fn() -> bool + Send + Clone + 'static,
) {
    loop {
        if matches!(tokio::task::spawn_blocking(present.clone()).await, Ok(true)) {
            return;
        }
        tokio::time::sleep(delay).await;
    }
}

/// 只有服务登记的程序和当前程序相同才属于本次安装。找不到文件不证明归属。
/// `--stop`、`--uninstall` 只动这样的服务：仅为当前用户安装的那一份不会停掉、删掉为所有用户安装的服务
fn service_is_mine() -> Result<bool> {
    let Some(svc) = open_service(SERVICE_QUERY_CONFIG)? else {
        return Ok(false);
    };
    let exe = service_exe(&svc)?;
    Ok(same_file(&exe, &std::env::current_exe()?))
}

// 托盘在后台线程上启停服务。刚打开就退出时，要等正在进行的启动完成，再停；
// 还没轮到的启动请求也不能在退出之后把服务重新打开。
static SERVICE_OP: Mutex<()> = Mutex::new(());
static QUITTING: AtomicBool = AtomicBool::new(false);

/// 启动服务（已经在运行时什么也不做）
pub fn start() -> Result<()> {
    let _op = SERVICE_OP.lock().unwrap();
    if QUITTING.load(Ordering::Acquire) {
        return Ok(());
    }
    let svc = open_service(SERVICE_START)?.context("the Airhand service isn't installed")?;
    match unsafe { StartServiceW(svc.0, None) } {
        Err(e) if e.code() == ERROR_SERVICE_ALREADY_RUNNING.to_hresult() => Ok(()),
        r => r.context("StartService"),
    }
}

/// 托盘退出：不能把“已经请求停止”当成“已经停止”。失败时保留托盘和管道，用户还能断开连接、重试。
pub fn quit(on_stopped: impl FnOnce() + Send + 'static, on_failed: impl FnOnce() + Send + 'static) {
    if QUITTING.swap(true, Ordering::AcqRel) {
        return;
    }
    std::thread::spawn(move || {
        let stop = || -> Result<()> {
            let _op = SERVICE_OP.lock().unwrap();
            if let Some(svc) = open_service(SERVICE_STOP | SERVICE_QUERY_STATUS)? {
                stop_and_wait(&svc, Duration::from_secs(15))?;
            }
            Ok(())
        };
        if let Err(e) = complete_quit(stop(), on_stopped, on_failed) {
            use windows::Win32::UI::WindowsAndMessaging::{
                MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MessageBoxW,
            };
            warn!("can't stop the Airhand service: {e:#}");
            let text = HSTRING::from(tr!(
                "无法确认 Airhand 服务已停止，本机仍可能被远程控制。请重试退出，或在 Windows 的“服务”中停止 Airhand。\n\n{e:#}",
                "Couldn't confirm that the Airhand service stopped. This computer may still be controlled remotely. Try quitting again or stop Airhand in Windows Services.\n\n{e:#}"
            ));
            unsafe {
                MessageBoxW(
                    None,
                    &text,
                    w!("Airhand"),
                    MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
                );
            }
        }
    });
}

fn complete_quit(
    result: Result<()>,
    on_stopped: impl FnOnce(),
    on_failed: impl FnOnce(),
) -> Result<()> {
    if result.is_err() {
        QUITTING.store(false, Ordering::Release);
        on_failed();
    } else {
        on_stopped();
    }
    result
}

/// 停止服务并等它停下来。启动中还不能接受 STOP；已经在停止时只等，不重复发。
fn stop_and_wait(svc: &Sc, timeout: Duration) -> Result<()> {
    let mut st = SERVICE_STATUS::default();
    let mut requested = false;
    let deadline = Instant::now() + timeout;
    loop {
        unsafe { QueryServiceStatus(svc.0, &mut st) }.context("QueryServiceStatus")?;
        match st.dwCurrentState {
            SERVICE_STOPPED => return Ok(()),
            SERVICE_START_PENDING | SERVICE_STOP_PENDING => {}
            _ if !requested => {
                match unsafe { ControlService(svc.0, SERVICE_CONTROL_STOP, &mut st) } {
                    Ok(()) => requested = true,
                    // 查询与发命令之间状态可能又变了，再查一次确认。
                    Err(e)
                        if e.code() == ERROR_SERVICE_NOT_ACTIVE.to_hresult()
                            || e.code() == ERROR_SERVICE_CANNOT_ACCEPT_CTRL.to_hresult() => {}
                    Err(e) => return Err(e).context("ControlService(STOP)"),
                }
            }
            _ => {}
        }
        anyhow::ensure!(Instant::now() < deadline, "the service didn't stop in time");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// 开机自动启动：服务的启动类型（自动 / 手动）+ 登录时启动托盘。需要管理员或 SYSTEM 权限
pub fn apply_autostart(on: bool) -> Result<()> {
    let svc =
        open_service(SERVICE_CHANGE_CONFIG)?.context("the Airhand service isn't installed")?;
    let start_type = if on {
        SERVICE_AUTO_START
    } else {
        SERVICE_DEMAND_START
    };
    unsafe {
        ChangeServiceConfigW(
            svc.0,
            ENUM_SERVICE_TYPE(SERVICE_NO_CHANGE),
            start_type,
            SERVICE_ERROR(SERVICE_NO_CHANGE),
            PCWSTR::null(),
            PCWSTR::null(),
            None,
            PCWSTR::null(),
            PCWSTR::null(),
            PCWSTR::null(),
            PCWSTR::null(),
        )
    }
    .context("ChangeServiceConfig")?;
    set_run_key(on)
}

/// 用户在托盘菜单里切换开机自动启动（经命名管道交给服务里的被控端）：同 [`apply_autostart`]，打开时还删掉任务管理器里
/// "已禁用"的记录（见 `STARTUP_APPROVED_KEY`）：用户明确要打开，登录时启动托盘的 Run 项不能还被它挡着
pub fn choose_autostart(on: bool) -> Result<()> {
    apply_autostart(on)?;
    if on && let Err(e) = forget_startup_disabled(HKEY_LOCAL_MACHINE) {
        // 服务照样开机启动，只是登录后不打开托盘：不算切换失败
        warn!("{e:#}");
    }
    Ok(())
}

/// 删掉 `root`（HKLM / HKCU）下任务管理器对 Airhand 启动项的记录（见 [`STARTUP_APPROVED_KEY`]），启动项又算启用了。
/// 没有这条记录时什么也不做
fn forget_startup_disabled(root: HKEY) -> Result<()> {
    let r = unsafe {
        RegDeleteKeyValueW(
            root,
            &HSTRING::from(STARTUP_APPROVED_KEY),
            &HSTRING::from(SERVICE_NAME),
        )
    };
    if r.is_err() && r != windows::Win32::Foundation::ERROR_FILE_NOT_FOUND {
        r.ok()
            .context("can't delete the Task Manager startup record")?;
    }
    Ok(())
}

/// 登录时启动托盘（所有用户）：只在托盘里，不打开主窗口（[`crate::BACKGROUND_ARG`]）
fn set_run_key(on: bool) -> Result<()> {
    let key = HSTRING::from(RUN_KEY);
    let name = HSTRING::from(SERVICE_NAME);
    unsafe {
        if on {
            let exe = std::env::current_exe()?;
            let value: Vec<u16> = format!("\"{}\" {}", exe.display(), crate::BACKGROUND_ARG)
                .encode_utf16()
                .chain([0])
                .collect();
            RegSetKeyValueW(
                HKEY_LOCAL_MACHINE,
                &key,
                &name,
                REG_SZ.0,
                Some(value.as_ptr().cast()),
                (value.len() * 2) as u32,
            )
            .ok()
            .context("can't write the Run key")?;
        } else {
            let r = RegDeleteKeyValueW(HKEY_LOCAL_MACHINE, &key, &name);
            if r.is_err() && r != windows::Win32::Foundation::ERROR_FILE_NOT_FOUND {
                r.ok().context("can't delete the Run key")?;
            }
        }
    }
    Ok(())
}

// ───────────────────────────── 安装 / 卸载 ─────────────────────────────

/// Setup and the tray cannot open SYSTEM's DPAPI records. Only inspect
/// the selected, existing file: no template, directory lock or write.
pub fn install_autostart() -> Result<bool> {
    checked_autostart(&crate::config::read_text().context("cannot read config.toml")?)
}

fn machine_storage(installing: bool) -> Result<()> {
    use airhand_paths::machine;
    if installing {
        machine::ensure_host_dir()?;
    } else {
        machine::check_host_dir()?;
    }
    crate::config::select_machine()?;
    if !installing {
        // A missing service configuration must not silently reset identity.
        install_autostart()?;
    }
    Ok(())
}

fn user_storage() -> Result<()> {
    let dir = airhand_paths::user_host_dir()?;
    // Neither the app directory nor host itself can redirect an installer
    // to an unrelated profile. The leaf is checked by read_regular.
    for entry in [dir.parent().context("missing application directory")?, &dir] {
        match entry.symlink_metadata() {
            Ok(meta) => anyhow::ensure!(
                meta.is_dir() && !airhand_paths::is_link(&meta),
                "unsafe user host directory"
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    crate::config::select_directory(&dir)
}

fn checked_autostart(text: &str) -> Result<bool> {
    crate::config::checked_document(text)?
        .get("autostart")
        .and_then(toml_edit::Item::as_bool)
        .context("missing autostart in config.toml")
}

/// `--install`：注册（或更新）服务。不开机自动启动时，升级前开着的话由安装包重新打开托盘，再由托盘启动服务。
fn install() -> Result<()> {
    let exe = std::env::current_exe()?;
    let bin = HSTRING::from(format!("\"{}\" --service", exe.display()));
    let display = HSTRING::from("Airhand");
    crate::config::ensure_file().context("can't prepare config.toml")?;
    let autostart = install_autostart()?;
    let start_type: SERVICE_START_TYPE = if autostart {
        SERVICE_AUTO_START
    } else {
        SERVICE_DEMAND_START
    };

    let scm = open_scm(SC_MANAGER_ALL_ACCESS)?;
    let name = HSTRING::from(SERVICE_NAME);
    let svc = unsafe {
        match OpenServiceW(scm.0, &name, SERVICE_ALL_ACCESS) {
            Ok(h) => {
                let svc = Sc(h);
                anyhow::ensure!(
                    same_file(&service_exe(&svc)?, &exe),
                    "the Airhand service belongs to another installation"
                );
                // 升级：服务已经存在，更新程序路径等配置
                ChangeServiceConfigW(
                    svc.0,
                    SERVICE_WIN32_OWN_PROCESS,
                    start_type,
                    SERVICE_ERROR_NORMAL,
                    &bin,
                    PCWSTR::null(),
                    None,
                    PCWSTR::null(),
                    w!("LocalSystem"),
                    PCWSTR::null(),
                    &display,
                )
                .context("ChangeServiceConfig")?;
                svc
            }
            Err(_) => Sc(CreateServiceW(
                scm.0,
                &name,
                &display,
                SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS,
                start_type,
                SERVICE_ERROR_NORMAL,
                &bin,
                PCWSTR::null(),
                None,
                PCWSTR::null(),
                // 不指定账户 = LocalSystem
                PCWSTR::null(),
                PCWSTR::null(),
            )
            .context("CreateService")?),
        }
    };

    unsafe {
        let mut desc: Vec<u16> = "Airhand remote desktop host: lets this computer be controlled remotely, including the sign-in screen and UAC prompts."
            .encode_utf16()
            .chain([0])
            .collect();
        let d = SERVICE_DESCRIPTIONW {
            lpDescription: PWSTR(desc.as_mut_ptr()),
        };
        ChangeServiceConfig2W(svc.0, SERVICE_CONFIG_DESCRIPTION, Some(&d as *const _ as _))
            .context("ChangeServiceConfig2(DESCRIPTION)")?;

        // 服务进程意外退出时 5 秒后重启（一天之内的失败计数）
        let mut actions = [SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: 5000,
        }; 3];
        let fa = SERVICE_FAILURE_ACTIONSW {
            dwResetPeriod: 24 * 3600,
            lpRebootMsg: PWSTR::null(),
            lpCommand: PWSTR::null(),
            cActions: actions.len() as u32,
            lpsaActions: actions.as_mut_ptr(),
        };
        ChangeServiceConfig2W(
            svc.0,
            SERVICE_CONFIG_FAILURE_ACTIONS,
            Some(&fa as *const _ as _),
        )
        .context("ChangeServiceConfig2(FAILURE_ACTIONS)")?;

        let mut sd = PSECURITY_DESCRIPTOR::default();
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &HSTRING::from(SERVICE_SDDL),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
        .context("ConvertStringSecurityDescriptorToSecurityDescriptor")?;
        let r = SetServiceObjectSecurity(svc.0, DACL_SECURITY_INFORMATION, sd);
        LocalFree(Some(HLOCAL(sd.0)));
        r.context("SetServiceObjectSecurity")?;
    }

    set_run_key(autostart)?;
    if autostart {
        match unsafe { StartServiceW(svc.0, None) } {
            Err(e) if e.code() == ERROR_SERVICE_ALREADY_RUNNING.to_hresult() => {}
            r => r.context("StartService")?,
        }
    }
    info!(
        "the Airhand service is installed ({}, autostart {})",
        exe.display(),
        if autostart { "on" } else { "off" }
    );
    Ok(())
}

/// `--uninstall`：删除这一份 Airhand 注册的东西——服务运行的是它的话删除服务和开机启动项（需要管理员权限），
/// 记下的仅为当前用户安装的位置是它的话删除记录和登录时启动项——然后让它的托盘退出、等它的进程都退出。
/// 别的安装的东西不动。安装目录里的文件由卸载程序删除
fn uninstall() -> Result<()> {
    let service = service_is_mine()?;
    if service {
        if let Some(svc) = open_service(SERVICE_STOP | SERVICE_QUERY_STATUS | DELETE)? {
            if let Err(e) = stop_and_wait(&svc, Duration::from_secs(20)) {
                warn!("{e:#}");
            }
            match unsafe { DeleteService(svc.0) } {
                Err(e) if e.code() == ERROR_SERVICE_MARKED_FOR_DELETE.to_hresult() => {}
                r => r.context("DeleteService")?,
            }
            info!("the Airhand service is removed");
        }
        set_run_key(false)?;
        firewall::cleanup();
        // 被控端停下来了：它没来得及恢复的（虚拟显示器启用着、防窥撤下了本机的显示器）这里恢复，之后没人再管了
        crate::runtime::virtual_display::recover();
    }
    user::unregister()?;
    quit_other_instances(Duration::from_secs(8), service);
    Ok(())
}

/// `--stop`：升级时覆盖文件之前停下这一份 Airhand——服务运行的是它的话停止服务（各个会话里的托盘随之退出），
/// 本会话里它的托盘退出——等它的进程都退出，否则 airhand.exe 正在使用，无法覆盖。别的安装不受影响。
/// 安装包运行的是已安装的 airhand.exe；升级完了再由安装包重新打开托盘
fn stop_for_upgrade() -> Result<()> {
    let service = service_is_mine()?;
    if service && let Some(svc) = open_service(SERVICE_STOP | SERVICE_QUERY_STATUS)? {
        stop_and_wait(&svc, Duration::from_secs(20))?;
        // 升级期间本机的显示器不能一直黑着（防窥），也不能多出一块虚拟显示器
        crate::runtime::virtual_display::recover();
    }
    quit_other_instances(Duration::from_secs(8), service);
    Ok(())
}

fn process_quit_event(pid: u32) -> String {
    // A machine upgrade may need to close controllers in other sessions.
    // Keep the creator's default ACL; never grant access to Everyone.
    format!(r"Global\Airhand.Quit.{pid}")
}

fn quit_events(hosting: bool, pid: u32) -> impl Iterator<Item = String> {
    std::iter::once(process_quit_event(pid)).chain(hosting.then(|| QUIT_EVENT.to_owned()))
}

/// Every installed GUI has a private shutdown event. Only a hosting GUI
/// also advertises the tray event: NSIS uses its presence to decide
/// whether launching a host after the upgrade is appropriate.
pub fn watch_quit(hosting: bool, on_quit: impl FnOnce() + Send + 'static) {
    let mut raw = Vec::new();
    for name in quit_events(hosting, std::process::id()) {
        let wide = HSTRING::from(name.as_str());
        unsafe {
            let event = match CreateEventW(None, false, false, &wide) {
                Ok(h) => h,
                Err(e) => {
                    warn!("can't create the quit event: {e}");
                    continue;
                }
            };
            if GetLastError() == ERROR_ALREADY_EXISTS {
                if name != QUIT_EVENT {
                    // Never trust a pre-existing global object for this PID.
                    let _ = CloseHandle(event);
                    warn!("the process quit event is already in use");
                    continue;
                }
                let _ = ResetEvent(event);
            }
            raw.push(event.0 as usize);
        }
    }
    if raw.is_empty() {
        return;
    }
    std::thread::spawn(move || {
        let events: Vec<_> = raw.into_iter().map(|h| HANDLE(h as _)).collect();
        let result = unsafe { WaitForMultipleObjects(&events, false, INFINITE) };
        for event in &events {
            let _ = unsafe { CloseHandle(*event) };
        }
        if result.0.wrapping_sub(WAIT_OBJECT_0.0) < events.len() as u32 {
            info!("the installer asked Airhand to quit");
            on_quit();
        }
    });
}

fn ask_to_quit(pid: u32) {
    unsafe {
        let name = HSTRING::from(process_quit_event(pid));
        if let Ok(event) = OpenEventW(EVENT_MODIFY_STATE, false, &name) {
            let _ = SetEvent(event);
            let _ = CloseHandle(event);
        }
    }
}

fn session_of(pid: u32) -> Option<u32> {
    let mut session = 0;
    unsafe { ProcessIdToSessionId(pid, &mut session) }.ok()?;
    Some(session)
}

/// 等这个 airhand.exe 的其它进程（各个会话里的托盘、服务里的被控端）退出。
/// `unknown_too`：看不到路径的 airhand.exe（别的用户、SYSTEM 的进程）也算上，宁可多等一会儿——服务是这一份的时候。
/// 不是的话（仅为当前用户安装）不算：要等的只是用户自己的托盘，看不到的是另一份安装的服务
fn quit_other_instances(timeout: Duration, unknown_too: bool) {
    let deadline = Instant::now() + timeout;
    let session = session_of(unsafe { GetCurrentProcessId() });
    loop {
        let n = other_instances(|pid, mine| {
            // Only signal verified copies. Repeat during startup, when a
            // process may not yet have registered its event on the first pass.
            if mine == Some(true)
                && (unknown_too || session.is_some_and(|s| session_of(pid) == Some(s)))
            {
                ask_to_quit(pid);
            }
            mine.unwrap_or(unknown_too)
        });
        if n == 0 {
            return;
        }
        if Instant::now() >= deadline {
            warn!("{n} other Airhand process(es) are still running");
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// 同名（airhand.exe）的其它进程里，`count(进程号, 是不是这个 airhand.exe)` 为真的有几个。
/// 第二个参数为 `None`：看不到它的路径（别的用户、SYSTEM 的进程）
fn other_instances(count: impl Fn(u32, Option<bool>) -> bool) -> usize {
    let Ok(me) = std::env::current_exe() else {
        return 0;
    };
    let file_name = me
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let my_pid = unsafe { GetCurrentProcessId() };
    let mut n = 0;
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return 0;
        };
        let mut e = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut ok = Process32FirstW(snap, &mut e).is_ok();
        while ok {
            let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(0);
            let name = String::from_utf16_lossy(&e.szExeFile[..len]).to_lowercase();
            if e.th32ProcessID != my_pid && name == file_name {
                let mine = process_path(e.th32ProcessID).map(|p| same_file(&p, &me));
                if count(e.th32ProcessID, mine) {
                    n += 1;
                }
            }
            ok = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    n
}

fn process_path(pid: u32) -> Option<PathBuf> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let r =
            QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(h);
        r.ok()?;
        Some(PathBuf::from(String::from_utf16_lossy(
            &buf[..len as usize],
        )))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_hosting_gui_advertises_tray_presence_for_updates() {
        let host: Vec<_> = super::quit_events(true, 1).collect();
        let first: Vec<_> = super::quit_events(false, 2).collect();
        let second: Vec<_> = super::quit_events(false, 3).collect();
        assert_eq!(
            host,
            [super::process_quit_event(1), r"Local\Airhand.Quit".into()]
        );
        assert_eq!(first, [super::process_quit_event(2)]);
        assert_eq!(second, [super::process_quit_event(3)]);
        assert_ne!(first, second);
    }

    #[test]
    fn registration_checks_plain_settings_without_opening_system_keys() {
        assert!(super::checked_autostart("autostart = true\nrelays = []\n").unwrap());
        assert!(
            !super::checked_autostart(
                "autostart = false\n[[relays]]\nserver = 'relay:4433'\nfingerprint = ''\nenabled = true\n\
                 [relays.host]\nkey = 'opaque'\npairing = 'opaque'\n[relays.code]\ncode = 123456\nsecret = 'opaque'"
            )
            .unwrap()
        );
        for text in [
            "",
            " \t\r\n",
            "# autostart = true",
            "relays = []",
            "autostart = true",
            "autostart = false\n[broken DO_NOT_LOG",
            "autostart = 'false'\nrelays = []",
            "autostart = 0\nrelays = []",
            "autostart = false\nrelays = []\nserver = 'relay:4433'",
            "autostart = false\nrelays = []\nhost_view_only = 'false'",
        ] {
            let error = super::checked_autostart(text).unwrap_err();
            assert!(!format!("{error:#}").contains("DO_NOT_LOG"));
        }
        for bad in [
            "tofu = 'DO_NOT_LOG'",
            "host = 1",
            "[relays.host]\nkey = ''",
            "[relays.host]\npairing = false",
            "code = 1",
            "[relays.code]\ncode = 123456",
            "[relays.code]\ncode = -1\nsecret = 'DO_NOT_LOG'",
            "[relays.code]\ncode = 123456\nsecret = 1",
            "paired = []",
        ] {
            let text = format!(
                "autostart = false\n[[relays]]\nserver = 'relay:4433'\nfingerprint = ''\nenabled = false\n{bad}"
            );
            let error = super::checked_autostart(&text).unwrap_err();
            assert!(!format!("{error:#}").contains("DO_NOT_LOG"));
        }
    }

    #[test]
    fn preflight_reads_only_the_selected_existing_host_file() {
        use crate::config::{FILE_NAME, TEST_PATH};
        use std::fs;

        let root = tempfile::tempdir().unwrap();
        let host = root.path().join("host");
        let file = host.join(FILE_NAME);
        TEST_PATH.with(|p| *p.borrow_mut() = Some(file.clone()));
        fs::write(root.path().join(FILE_NAME), "autostart = true\nrelays = []").unwrap();
        assert!(super::install_autostart().is_err());
        assert!(!host.exists());
        fs::create_dir(&host).unwrap();
        assert!(super::install_autostart().is_err());
        assert_eq!(fs::read_dir(&host).unwrap().count(), 0);
        for (text, expected) in [
            (&b""[..], None),
            (&b"\xff"[..], None),
            (&b"autostart = true\n[broken"[..], None),
            (
                &b"autostart = false\n[[relays]]\nserver = 'relay:4433'\nfingerprint = ''\nenabled = true\n[relays.host]\nkey = 'opaque'"[..],
                Some(false),
            ),
        ] {
            fs::write(&file, text).unwrap();
            assert_eq!(super::install_autostart().ok(), expected);
            assert_eq!(fs::read(&file).unwrap(), text);
            assert_eq!(fs::read_dir(&host).unwrap().count(), 1);
        }
        TEST_PATH.with(|p| *p.borrow_mut() = None);
    }

    #[tokio::test]
    async fn portable_host_yields_when_a_service_appears() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use std::time::Duration;

        let attempts = Arc::new(AtomicUsize::new(0));
        let probe = attempts.clone();
        tokio::time::timeout(
            Duration::from_secs(3),
            super::wait_for_service_with(Duration::from_millis(1), move || {
                probe.fetch_add(1, Ordering::Relaxed) == 1
            }),
        )
        .await
        .unwrap();
        assert_eq!(attempts.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn failed_quit_notifies_once_and_allows_retry() {
        use super::{Ordering, QUITTING, complete_quit};
        QUITTING.store(true, Ordering::Release);
        let mut failed = false;
        let result = complete_quit(
            Err(anyhow::anyhow!("stop failed")),
            || panic!("not stopped"),
            || {
                assert!(!QUITTING.load(Ordering::Acquire));
                failed = true;
            },
        );
        assert!(result.is_err() && failed);
        let mut stopped = false;
        complete_quit(Ok(()), || stopped = true, || panic!("no failure")).unwrap();
        assert!(stopped);
    }

    #[test]
    fn command_exe() {
        assert_eq!(
            super::command_exe(r#""C:\Program Files\Airhand\airhand.exe" --service"#),
            r"C:\Program Files\Airhand\airhand.exe"
        );
        assert_eq!(
            super::command_exe(r"C:\Airhand\airhand.exe --service"),
            r"C:\Airhand\airhand.exe"
        );
        assert_eq!(
            super::command_exe(r"C:\Airhand\airhand.exe"),
            r"C:\Airhand\airhand.exe"
        );
    }
}
