//! 配置。
//!
//! * 中转服务器地址和证书指纹的**默认值编译进程序**：构建时用环境变量覆盖：
//!
//!   ```powershell
//!   $env:AIRHAND_SERVER="relay.example.com:4433"
//!   $env:AIRHAND_SERVER_FP="<服务器日志中打印的证书 SHA-256 指纹>"
//!   cargo build --release --locked --manifest-path desktop/Cargo.toml
//!   ```
//!
//! * **配置文件 `config.toml`**：每个 `[[relays]]` 各有自己的地址、指纹、控制码、身份和配对记录。
//!   首次创建时写入编译进程序的中转服务器；之后以文件为准，`relays = []` 表示没有中转服务器。
//!   `[lan]` 独立设置 `enabled`（默认关闭）和 `port`（默认 UDP 4434），有自己的身份和配对记录，没有控制码。
//!   整台机器共用的设置（见 [`Settings`]）包括
//!   Windows 上的开机自动启动（macOS 上是登录时自动启动的记录，见 `autostart_default_pending`），
//!   结束远程后锁屏（`lock_on_end`）、允许远程终端（`remote_terminal`）、允许文件管理器（`remote_files`）、不自动睡眠（`prevent_sleep`，macOS）、远程控制时暂停隔空投送（`pause_awdl`，macOS），
//!   更新通道、加速源和自动检查（`update_channel`、`update_proxy`、`check_updates`，见 [`airhand_updater`]）。主窗口大小和防窥图片另存。配置文件位置（见 [`path`]）：
//!   * Windows：系统服务使用 ProgramData 下的 `Airhand/host`，托盘只能通过管道修改。
//!     普通用户使用 LocalAppData 下的 `Airhand/host`，不写安装目录。
//!   * macOS：`~/Library/Application Support/Airhand/host/`；Linux：`~/.config/airhand/host/`。
//! * 文件由 Airhand 维护，手动修改的内容和注释都会保留；手动改了设置要重新启动 Airhand 才生效。
//! * 首次启动时创建配置文件。运行中每隔几秒检查一次（[`keep_file`]），
//!   文件被删掉时恢复最近一次有效的内容，保留各个中转的凭据和信任记录。
//! * 没有设置服务器证书指纹时，第一次连上服务器时记下它的指纹（`tofu`），
//!   之后证书变了就拒绝连接。
//! * 端到端加密（见 `airhand_proto::handshake`）：本机作为被控端的身份密钥和配对码（`[relays.host]`）、配对过的控制端
//!   （`[[relays.paired]]`）保存在这个文件里。控制端独立使用每用户
//!   `profile.dat`，不通过 SYSTEM 进程保存控制端身份、信任或设备。

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use toml_edit::{DocumentMut, Item};
use tracing::{error, info, warn};

mod credentials;
mod lan;
mod relays;
mod secret;
mod trust;
pub(crate) use credentials::{HostSecurity, SavedHosts, SavedRelay, save_code, save_security};
#[cfg(test)]
use credentials::{Paired, PairingState};
pub(crate) use lan::apply_lan_change;
pub use lan::{LanChange, LanSettings};
pub(crate) use relays::apply_relay_change;
pub use relays::{HostRelay, RelayChange, ServerChoice};
pub(crate) use trust::relay_link;

#[cfg(target_os = "linux")]
pub mod wayland;

// 共用编译时默认值，不共用磁盘身份或首次信任记录。
pub use airhand_profile::{DEFAULT_SERVER, DEFAULT_SERVER_FP};

// 指纹写错了在编译时就报错，而不是等到运行时连不上服务器（规则与 ServerChoice::new 相同）
const _: () = assert!(
    fingerprint_is_valid(DEFAULT_SERVER_FP),
    "AIRHAND_SERVER_FP must be the 64 hex digit fingerprint printed in the server log (`:` and spaces are allowed)"
);

const fn fingerprint_is_valid(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() > 512 {
        return false;
    }
    let (mut i, mut digits) = (0, 0);
    let mut blank = true;
    while i < b.len() {
        blank &= b[i].is_ascii_whitespace();
        if b[i].is_ascii_hexdigit() {
            digits += 1;
        } else if !(b[i] == b':' || b[i].is_ascii_whitespace()) {
            return false;
        }
        i += 1;
    }
    blank || digits == 64
}

/// 产品版本
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// 配置文件名
#[cfg_attr(test, allow(dead_code))]
pub const FILE_NAME: &str = "config.toml";

pub use airhand_paths::DESKTOP_ID as BUNDLE_ID;

mod location;
pub use location::select_directory;
#[cfg(windows)]
pub(crate) use location::{lock as lock_host, select_machine};
mod validate;
pub(crate) use validate::checked_document;

/// 卸载中（见 [`freeze`]）：不再写配置文件，删掉了也不再重新生成
static FROZEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 运行中多久检查一次配置文件还在不在
const KEEP_CHECK: Duration = if cfg!(test) {
    Duration::from_millis(50)
} else {
    Duration::from_secs(3)
};

/// Linux 硬件编码器选择（`hw_encoder`，`config.toml` 可选，也可用环境变量 `AIRHAND_HW_ENCODER` 覆盖）。
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum HwEncoderPref {
    /// 自动：优先选正在驱动已连接显示器的那一侧显卡（VA-API / NVENC），缺失时按策略回退
    #[default]
    Auto,
    /// 只使用 VA-API（Intel / AMD）
    Vaapi,
    /// 只使用 NVIDIA NVENC
    Nvenc,
    /// 禁用硬件编码，只使用 OpenH264 软件编码
    Software,
}

#[cfg(target_os = "linux")]
impl HwEncoderPref {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "vaapi" => Some(Self::Vaapi),
            "nvenc" => Some(Self::Nvenc),
            "software" | "cpu" | "off" => Some(Self::Software),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Vaapi => "vaapi",
            Self::Nvenc => "nvenc",
            Self::Software => "software",
        }
    }
}

/// 防窥策略。即使同时写了自动开启，禁止也优先。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PrivacyPolicy {
    Disabled,
    #[default]
    Manual,
    Automatic,
}

impl PrivacyPolicy {
    fn from_doc(doc: &DocumentMut) -> Self {
        if doc.get("privacy_mode").and_then(Item::as_bool) == Some(false) {
            Self::Disabled
        } else if doc.get("privacy_on_start").and_then(Item::as_bool) == Some(true) {
            Self::Automatic
        } else {
            Self::Manual
        }
    }
}

/// 进程启动时读到的配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// 开机自动启动（`autostart`，Windows 安装版）。macOS 上以系统设置为准，这一项只是记录（见 `autostart_default_pending`）
    pub autostart: bool,
    /// Windows 被控端是否接入虚拟 USB 键鼠。关闭时只用 SendInput，不影响手柄和麦克风。
    #[cfg(windows)]
    pub usb_keyboard_mouse: bool,
    /// 防窥权限和连接时的默认行为，运行中以 `runtime::virtual_display` 为准。
    pub privacy_policy: PrivacyPolicy,
    /// Windows：用屏保遮住原桌面，不切换到虚拟显示器。和是否允许防窥是两件事。
    #[cfg(windows)]
    pub privacy_saver: bool,
    /// 仅隐私屏保：允许 USB HID 就绪时放开本机键鼠。必须在被控端明确选择。
    #[cfg(windows)]
    pub privacy_saver_usb: bool,
    /// Windows 虚拟显示器的渲染显卡（DXGI 名称）。之后在设置 → 组件里改了以 `runtime::virtual_display::gpu` 为准
    #[cfg(windows)]
    pub virtual_display_gpu: Option<String>,
    /// 远程控制结束后锁屏（`lock_on_end`，被控端，见 `runtime::ending`）。模板里没有它：在共享本机 → 访问与隐私里切换时写入
    /// （[`save_lock_on_end`]，马上生效，不用重新启动）
    pub lock_on_end: bool,
    /// 允许远程终端（`remote_terminal`，被控端，见 `runtime::terminal`）。模板里没有它：在托盘菜单里切换时写入
    /// （[`save_remote_terminal`]，马上生效）
    pub remote_terminal: bool,
    /// 独立的文件管理会话，与桌面剪贴板同步分开管理。
    pub remote_files: bool,
    /// 本机仅允许观看。优先于远程终端等单项授权。
    pub host_view_only: bool,
    /// 远程终端里跑什么 shell（`terminal_shell`，模板里没有它）：Windows 是一整条命令行（例如
    /// `"C:\Program Files\Git\bin\bash.exe" --login -i`），macOS / Linux 是 shell 的路径。没写：用登录的用户平时用的
    pub terminal_shell: Option<String>,
    /// 不自动睡眠（`prevent_sleep`，macOS 被控端，见 `runtime::power`）。模板里没有它：在菜单栏图标的菜单里切换时写入
    /// （[`save_prevent_sleep`]，马上生效，不用重新启动）
    pub prevent_sleep: bool,
    /// 远程控制时暂停隔空投送（`pause_awdl`，macOS，见 `awdl`）。模板里没有它：在菜单栏图标的菜单里切换时写入
    /// （[`save_pause_awdl`]，马上生效，不用重新启动）
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub pause_awdl: bool,
    /// 更新通道（`update_channel`，见 [`airhand_updater`]）：正式版（默认）或者预发布版。模板里没有它：在托盘菜单、
    /// 控制台里切换时写入（[`save_update`]，马上生效）
    pub update_channel: airhand_updater::Channel,
    /// 更新加速 HTTPS 前缀；空串直连。只有编入了更新公钥才使用。
    pub update_proxy: String,
    /// 自动检查更新（`check_updates`）。同上
    pub check_updates: bool,
    #[cfg(target_os = "linux")]
    pub wayland_mode: wayland::Mode,
    /// Linux 硬件编码后端偏好（`hw_encoder`，模板里没有它：默认 `"auto"`）
    #[cfg(target_os = "linux")]
    pub hw_encoder: HwEncoderPref,
    /// Linux VA-API 指定渲染节点路径（`vaapi_device`，例如 `"/dev/dri/renderD128"`，模板里没有它）
    #[cfg(target_os = "linux")]
    pub vaapi_device: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            autostart: true,
            #[cfg(windows)]
            usb_keyboard_mouse: true,
            privacy_policy: PrivacyPolicy::Manual,
            #[cfg(windows)]
            privacy_saver: crate::runtime::virtual_display::saver::supported(),
            #[cfg(windows)]
            privacy_saver_usb: false,
            #[cfg(windows)]
            virtual_display_gpu: None,
            lock_on_end: false,
            remote_terminal: true,
            remote_files: true,
            host_view_only: false,
            terminal_shell: None,
            prevent_sleep: false,
            pause_awdl: false,
            update_channel: airhand_updater::Channel::Stable,
            update_proxy: String::new(),
            check_updates: true,
            #[cfg(target_os = "linux")]
            wayland_mode: wayland::Mode::default(),
            #[cfg(target_os = "linux")]
            hw_encoder: HwEncoderPref::Auto,
            #[cfg(target_os = "linux")]
            vaapi_device: None,
        }
    }
}

/// Only the role-specific entry point can choose the host store. In particular,
/// an SCM helper must not accidentally fall back to a user's profile.
pub fn path() -> Option<PathBuf> {
    #[cfg(not(test))]
    return location::directory().map(|dir| dir.join(FILE_NAME));
    // 测试默认不读写配置文件（每次都是新的控制码）；测试配置文件本身时在那个测试的线程里指定一个临时路径
    #[cfg(test)]
    TEST_PATH.with(|p| p.borrow().clone())
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_PATH: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}
/// 测试结束时让 [`keep_file`] 的线程退出
#[cfg(test)]
static STOP_KEEPING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 配置文件现在的内容（不存在、读不了时为 `None`）
pub fn read_text() -> Option<String> {
    location::text_at(&path()?).ok()?
}

/// 控制码会不会保存下来（有配置文件）：保存的话，注册时请服务器一直为它保留（`Register::keep`）
pub(crate) fn persistent() -> bool {
    path().is_some()
}

// The hosting process sets these together in check_host_profile. Never read a
// second, possibly truncated file between checking it and starting the host.
static SETTINGS: OnceLock<Settings> = OnceLock::new();
static STARTING_HOSTS: Mutex<Option<SavedHosts>> = Mutex::new(None);

/// 进程启动时读到的配置。服务托盘只读公开设置，不解开 SYSTEM 的凭据。
pub fn settings() -> &'static Settings {
    SETTINGS.get_or_init(|| {
        let Some(path) = path() else {
            return Settings::default();
        };
        if let Ok(Some(text)) = location::text_at(&path)
            && let Ok(settings) = parse(&text)
        {
            return settings;
        }
        error!("cannot read valid host settings at {}", path.display());
        Settings {
            autostart: false,
            ..Settings::default()
        }
    })
}

fn parse(text: &str) -> Result<Settings> {
    Ok(settings_from_doc(&checked_document(text)?))
}

fn settings_from_doc(doc: &DocumentMut) -> Settings {
    let mut s = Settings::default();
    if let Some(v) = doc.get("autostart").and_then(|v| v.as_bool()) {
        s.autostart = v;
    }
    #[cfg(windows)]
    if let Some(v) = doc.get("usb_keyboard_mouse").and_then(Item::as_bool) {
        s.usb_keyboard_mouse = v;
    }
    s.privacy_policy = PrivacyPolicy::from_doc(doc);
    #[cfg(windows)]
    if let Some(v) = doc.get("privacy_saver").and_then(Item::as_bool) {
        s.privacy_saver = v;
    }
    #[cfg(windows)]
    if let Some(v) = doc.get("privacy_saver_usb").and_then(Item::as_bool) {
        s.privacy_saver_usb = v;
    }
    #[cfg(windows)]
    if let Some(v) = doc.get("virtual_display_gpu").and_then(Item::as_str)
        && !v.trim().is_empty()
    {
        s.virtual_display_gpu = Some(v.trim().to_string());
    }
    if let Some(v) = doc.get("lock_on_end").and_then(|v| v.as_bool()) {
        s.lock_on_end = v;
    }
    if let Some(v) = doc.get("remote_terminal").and_then(|v| v.as_bool()) {
        s.remote_terminal = v;
    }
    if let Some(v) = doc.get("remote_files").and_then(|v| v.as_bool()) {
        s.remote_files = v;
    }
    if let Some(v) = doc.get("host_view_only").and_then(Item::as_bool) {
        s.host_view_only = v;
    }
    if let Some(v) = doc.get("terminal_shell").and_then(|v| v.as_str())
        && !v.trim().is_empty()
    {
        s.terminal_shell = Some(v.trim().to_string());
    }
    if let Some(v) = doc.get("prevent_sleep").and_then(|v| v.as_bool()) {
        s.prevent_sleep = v;
    }
    if let Some(v) = doc.get("pause_awdl").and_then(|v| v.as_bool()) {
        s.pause_awdl = v;
    }
    if let Some(channel) = doc
        .get("update_channel")
        .and_then(Item::as_str)
        .and_then(airhand_updater::Channel::from_code)
    {
        s.update_channel = channel;
    }
    if let Some(prefix) = doc
        .get("update_proxy")
        .and_then(Item::as_str)
        .and_then(airhand_updater::normalize_proxy)
    {
        s.update_proxy = prefix;
    }
    if let Some(v) = doc.get("check_updates").and_then(|v| v.as_bool()) {
        s.check_updates = v;
    }
    #[cfg(target_os = "linux")]
    {
        s.wayland_mode = wayland::Mode::read(doc);
        if let Some(v) = doc.get("hw_encoder").and_then(|v| v.as_str()) {
            match HwEncoderPref::parse(v) {
                Some(p) => s.hw_encoder = p,
                None => warn!("config.toml: unknown hw_encoder {v:?}, using auto"),
            }
        }
        if let Some(v) = doc.get("vaapi_device").and_then(|v| v.as_str())
            && !v.trim().is_empty()
        {
            s.vaapi_device = Some(v.trim().to_string());
        }
    }
    s
}

// ───────────────────────────── 写配置 ─────────────────────────────

fn header() -> String {
    tr!(
        r#"# Airhand 被控端配置。请勿分享此文件；手动修改前请先停止共享。
# 运行中删除时，Airhand 会根据上次读到的内容重新生成。
"#,
        r#"# Airhand host configuration. Keep this file private. Stop sharing before editing it.
# If deleted while Airhand is running, it is recovered from the last known contents.
"#
    )
}

/// Only a new file gets the built-in relay. It has no special role after that.
fn fresh_document() -> Result<DocumentMut> {
    let mut text = header();
    #[cfg(windows)]
    text.push_str(&tr!(
        "\n# 开机启动被控端服务（仅为当前用户安装时：登录时启动托盘）。\nautostart = true\n",
        "\n# Start the host service at boot (per-user install: start the tray at login).\nautostart = true\n"
    ));
    text.push_str(&tr!(
        "\n# 每个中转地址各有自己的控制码、身份和配对记录。不要直接改地址；添加新条目。没有中转时写 relays = []。\n# fingerprint 是证书的 SHA-256 指纹。留空时首次连接记下 tofu，之后拒绝不同的证书。\n",
        "\n# Each relay has its own control code, identity and pairings. Add a new entry rather than changing an address. Use relays = [] for none.\n# fingerprint is the SHA-256 certificate pin. If empty, Airhand saves the first certificate as tofu and refuses a different one.\n"
    ));
    let choice = ServerChoice::new(DEFAULT_SERVER, DEFAULT_SERVER_FP)?;
    let server = toml_edit::value(choice.server);
    let fingerprint = toml_edit::value(choice.fingerprint);
    text.push_str(&format!(
        "[[relays]]\nserver = {server}\nfingerprint = {fingerprint}\nenabled = true\n"
    ));
    checked_document(&text)
}

/// 本进程最近一次读到 / 写入的配置文件内容，供文件被删掉时重新生成（见 [`regenerate`]）。
/// 同时也是读改写配置文件的锁。
static LAST: Mutex<Option<String>> = Mutex::new(None);

fn last() -> MutexGuard<'static, Option<String>> {
    LAST.lock().unwrap_or_else(|e| e.into_inner())
}

fn writable() -> Result<MutexGuard<'static, Option<String>>> {
    let last = last();
    ensure!(
        !FROZEN.load(std::sync::atomic::Ordering::Acquire),
        "host storage is frozen"
    );
    Ok(last)
}

/// Restore the last valid document as a unit, including a deliberate empty
/// relay list. Merging with a fresh template could silently re-enable sharing.
fn regenerate(before: Option<&str>) -> Result<DocumentMut> {
    let Some(before) = before else {
        return fresh_document();
    };
    let mut doc = checked_document(before)?;
    if !before.trim_start().starts_with('#') {
        doc.decor_mut().set_prefix(header());
    }
    Ok(doc)
}

/// Serialize the read, comparison and atomic write, including service edits.
fn edit(f: impl FnOnce(&mut DocumentMut) -> Result<()>) -> Result<()> {
    match path() {
        Some(path) => edit_at(&path, f),
        #[cfg(test)]
        None => Ok(()),
        #[cfg(not(test))]
        None => anyhow::bail!("host storage not selected"),
    }
}

fn edit_at(path: &Path, f: impl FnOnce(&mut DocumentMut) -> Result<()>) -> Result<()> {
    let mut last = writable()?;
    let _guard = location::lock(path)?;
    let current = location::text_at(path)?;
    let mut doc = match current.as_deref() {
        // 用户写坏了的文件不覆盖：这次就不保存了
        Some(text) => {
            let doc = checked_document(text)?;
            // An externally modified record must be readable by this account
            // before a writer can replace it or make it a recovery snapshot.
            if last.as_deref() != Some(text) {
                credentials::read_all(&doc)?;
            }
            doc
        }
        // Only ensure_file can seed a new profile. A delayed credential
        // writer must never create even the built-in relay implicitly.
        None => regenerate(Some(last.as_deref().context("missing host configuration")?))?,
    };
    f(&mut doc)?;
    validate::check_fields(&doc)?;
    let text = doc.to_string();
    if current.is_some() {
        airhand_paths::write_atomic(path, text.as_bytes())?;
    } else {
        airhand_paths::write_new(path, text.as_bytes())?;
    }
    *last = Some(text);
    Ok(())
}

/// 配置文件不存在时按默认配置新建。已有文件只校验结构，安装程序不能解开 SYSTEM 的凭据。
/// 安装和本地被控端启动时调用。SYSTEM 被控端要求机器配置已经存在。
pub fn ensure_file() -> Result<()> {
    let Some(path) = path() else {
        #[cfg(not(test))]
        anyhow::bail!("host storage not selected");
        #[cfg(test)]
        return Ok(());
    };
    let mut last = writable()?;
    let _guard = location::lock(&path)?;
    match location::text_at(&path)? {
        Some(text) => {
            checked_document(&text)?;
            Ok(())
        }
        None => {
            let text = regenerate(last.as_deref())?.to_string();
            airhand_paths::write_new(&path, text.as_bytes())?;
            *last = Some(text);
            info!("created {}", path.display());
            Ok(())
        }
    }
}

// Only the host watches edits. An interrupted save or a foreign identity
// must not evict its last usable recovery snapshot.
fn remember_edit(last: &mut Option<String>, text: String) -> Result<()> {
    if last.as_ref() != Some(&text) {
        validate_host(&text)?;
        *last = Some(text);
    }
    Ok(())
}

/// 运行中配置文件被删掉了（文件或者整个目录）：几秒之内从上次读到的内容重新生成。
/// 只在维护配置文件的进程里调用（见 [`check_host_profile`]）
pub fn keep_file() {
    let Some(path) = path() else {
        return;
    };
    let spawned = std::thread::Builder::new()
        .name("airhand-config".into())
        .spawn(move || {
            let mut seen = None;
            loop {
                std::thread::sleep(KEEP_CHECK);
                #[cfg(test)]
                if STOP_KEEPING.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                if FROZEN.load(std::sync::atomic::Ordering::Acquire) {
                    return;
                }
                match std::fs::metadata(&path) {
                    Ok(m) => {
                        // 文件变了（包括手动修改）：记下新的内容，删掉之后接着用的是最新的
                        let modified = m.modified().ok();
                        if modified != seen {
                            seen = modified;
                            let mut last = last();
                            if let Ok(Some(text)) = location::text_at(&path) {
                                let _ = remember_edit(&mut last, text);
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        seen = None;
                        match edit_at(&path, |_| Ok(())) {
                            Ok(()) => info!("{} was deleted, recreated it", path.display()),
                            Err(e) => warn!("can't recreate {}: {e:#}", path.display()),
                        }
                    }
                    Err(_) => {}
                }
            }
        });
    if let Err(e) = spawned {
        warn!("can't watch the configuration file: {e}");
    }
}

/// 卸载（macOS 菜单里的"卸载 Airhand…"）、Windows 仅为当前用户安装的那一份给为所有用户安装的那份让开时：
/// 从现在起不再写配置文件，配置文件被删掉也不再重新生成。还在运行的东西（例如正在停下来的被控端保存控制码）
/// 也写不回去。返回时，正在写的那一次已经写完
pub fn freeze() {
    let _wait = last();
    FROZEN.store(true, std::sync::atomic::Ordering::Release);
}

/// 保存开机自动启动的设置（macOS：登录时自动启动的记录）
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub fn save_autostart(on: bool) -> Result<()> {
    edit(|doc| {
        put_autostart(doc, on);
        Ok(())
    })
}

/// macOS：还没有按默认打开过登录时自动启动（配置文件里还没有 `autostart`）。
///
/// macOS 的模板里没有这一项：第一次从"应用程序"文件夹运行时，Airhand 和 Windows 一样默认打开登录时自动启动，
/// 然后记下 `autostart`，之后再也不会自己打开——用户关掉了就一直关着（见 [`crate::login_item`]）。
/// 配置文件不存在、写坏了时返回 `false`：判断不了，宁可不打开
#[cfg(target_os = "macos")]
pub fn autostart_default_pending() -> bool {
    read_text()
        .and_then(|t| checked_document(&t).ok())
        .is_some_and(|doc| !doc.contains_key("autostart"))
}

/// 写入 `autostart`（macOS 的模板里没有，加上时带一段说明）
fn put_autostart(doc: &mut DocumentMut, on: bool) {
    put_setting(doc, "autostart", toml_edit::value(on), autostart_note);
}

#[cfg(windows)]
pub fn save_usb_keyboard_mouse(on: bool) -> Result<()> {
    edit(|doc| {
        put_usb_keyboard_mouse(doc, on);
        Ok(())
    })
}

#[cfg(windows)]
fn put_usb_keyboard_mouse(doc: &mut DocumentMut, on: bool) {
    put_setting(doc, "usb_keyboard_mouse", toml_edit::value(on), || {
        tr!(
            "# Windows 被控端优先使用 USB HID 键鼠（默认开启）。关闭后不接入虚拟键鼠，只用 SendInput\n",
            "# Prefer USB HID keyboard and mouse on Windows hosts (on by default). Turn off to use SendInput without attaching a virtual keyboard and mouse\n"
        )
    });
}

/// 虚拟显示器选卡：空字符串是自动选择，`default` 交给驱动，其他值是 DXGI 显卡名称。
#[cfg(windows)]
pub fn save_virtual_display_gpu(gpu: &str) -> Result<()> {
    edit(|doc| {
        put_virtual_display_gpu(doc, gpu);
        Ok(())
    })
}

#[cfg(windows)]
fn put_virtual_display_gpu(doc: &mut DocumentMut, gpu: &str) {
    if gpu.is_empty() {
        remove_setting(doc, "virtual_display_gpu");
    } else {
        put_setting(doc, "virtual_display_gpu", toml_edit::value(gpu), || {
            tr!(
                "# 虚拟显示器的渲染显卡（设置 → 组件）：DXGI 完整名称，\"default\" 交给驱动，删掉这一项自动选择\n",
                "# Virtual display GPU (Settings → Components): full DXGI name, \"default\" for the driver's choice. Delete this line for automatic selection\n"
            )
        });
    }
}

/// 同一次写入更新权限和自动开启，改防窥方式不经过这里。
#[cfg(any(windows, target_os = "macos"))]
pub fn save_privacy_policy(policy: PrivacyPolicy) -> Result<()> {
    edit(|doc| {
        put_privacy_policy(doc, policy);
        Ok(())
    })
}

#[cfg(any(windows, target_os = "macos", test))]
fn put_privacy_policy(doc: &mut DocumentMut, policy: PrivacyPolicy) {
    let allowed = policy != PrivacyPolicy::Disabled;
    let automatic = policy == PrivacyPolicy::Automatic;
    put_setting(doc, "privacy_mode", toml_edit::value(allowed), || {
        tr!(
            "# 允许防窥模式（共享本机 → 访问与隐私）。false 同时禁止手动和自动开启\n",
            "# Allow privacy mode (Share this device → Access & privacy). false blocks both manual and automatic activation\n"
        )
    });
    put_setting(doc, "privacy_on_start", toml_edit::value(automatic), || {
        tr!(
            "# 每次开始远程桌面控制时自动尝试开启防窥，默认关闭\n",
            "# Try to start privacy mode when remote desktop control begins. Off by default\n"
        )
    });
}

#[cfg(windows)]
pub fn save_privacy_saver(on: bool) -> Result<()> {
    edit(|doc| {
        put_privacy_saver(doc, on);
        Ok(())
    })
}

#[cfg(windows)]
fn put_privacy_saver(doc: &mut DocumentMut, on: bool) {
    put_setting(doc, "privacy_saver", toml_edit::value(on), || {
        tr!(
            "# Windows 防窥方式：true 隐私屏保（Windows 10 2004 起默认），false 物理屏幕隔离（虚拟显示器）\n",
            "# Windows privacy method: true for the privacy screen (default since Windows 10 2004), false for physical display isolation\n"
        )
    });
}

#[cfg(windows)]
pub fn save_privacy_saver_usb(on: bool) -> Result<()> {
    edit(|doc| {
        put_privacy_saver_usb(doc, on);
        Ok(())
    })
}

#[cfg(windows)]
fn put_privacy_saver_usb(doc: &mut DocumentMut, on: bool) {
    put_setting(doc, "privacy_saver_usb", toml_edit::value(on), || {
        tr!(
            "# 隐私屏保优先使用 USB HID 键鼠（默认关闭）。使用时本机键盘鼠标也能操作\n",
            "# Prefer USB HID with the privacy screen (off by default). The local keyboard and mouse also work while in use\n"
        )
    });
}

/// 保存"结束远程后锁屏"（托盘菜单或主窗口的设置里切换的）
pub fn save_lock_on_end(on: bool) -> Result<()> {
    edit(|doc| {
        put_lock_on_end(doc, on);
        Ok(())
    })
}

/// 写入 `lock_on_end`（模板里没有：默认不锁屏。加上时带一段说明）
fn put_lock_on_end(doc: &mut DocumentMut, on: bool) {
    put_setting(doc, "lock_on_end", toml_edit::value(on), lock_on_end_note);
}

/// `lock_on_end` 前面的说明
fn lock_on_end_note() -> String {
    tr!(
        "# 远程控制结束后锁屏（控制端断开；断线的话等它重连 30 秒），防窥模式也随之退出。在托盘菜单或共享本机 → 访问与隐私里切换时记下\n",
        "# Lock the screen when the remote control ends (the controller disconnects; if it dropped, after 30 seconds for it to reconnect), which also ends privacy mode. Saved when you switch it in the tray menu or Share this device → Access & privacy\n"
    )
}

pub fn save_host_view_only(on: bool) -> Result<()> {
    edit(|doc| {
        put_host_view_only(doc, on);
        Ok(())
    })
}

fn put_host_view_only(doc: &mut DocumentMut, on: bool) {
    put_setting(doc, "host_view_only", toml_edit::value(on), || {
        tr!(
            "# 仅允许观看本机：禁止远程操作、剪贴板同步、远程终端、应用和扩展屏。\n",
            "# View only: block remote input, clipboard sync, terminals, apps and wireless displays.\n"
        )
    });
}

#[cfg(any(windows, target_os = "macos"))]
pub fn save_remote_files(on: bool) -> Result<()> {
    edit(|doc| {
        put_remote_files(doc, on);
        Ok(())
    })
}

#[cfg(any(windows, target_os = "macos", test))]
fn put_remote_files(doc: &mut DocumentMut, on: bool) {
    put_setting(doc, "remote_files", toml_edit::value(on), || {
        tr!(
            "# 允许已配对设备通过文件管理器访问本机常用文件夹。桌面剪贴板同步单独设置。\n",
            "# Allow paired devices to access shared folders in the file manager. Desktop clipboard sync is separate.\n"
        )
    });
}

/// 保存"允许远程终端"（主窗口的设置里切换的）
pub fn save_remote_terminal(on: bool) -> Result<()> {
    edit(|doc| {
        put_remote_terminal(doc, on);
        Ok(())
    })
}

/// 写入 `remote_terminal`（模板里没有：默认允许。加上时带一段说明）
fn put_remote_terminal(doc: &mut DocumentMut, on: bool) {
    put_setting(
        doc,
        "remote_terminal",
        toml_edit::value(on),
        remote_terminal_note,
    );
}

/// `remote_terminal` 前面的说明
fn remote_terminal_note() -> String {
    tr!(
        "# 允许远程终端：配对过的控制端不看画面，以登录的用户的身份在这台电脑上开命令行终端。在共享本机 → 访问与隐私里切换时记下。\n# 终端里跑什么 shell 可以用 terminal_shell 改（Windows 是一整条命令行，macOS / Linux 是 shell 的路径），重新启动后生效\n",
        "# Allow remote terminal: paired controllers can open a command-line terminal on this computer as the signed-in user, without the screen. Saved when you switch it in Share this device → Access & privacy.\n# Change the shell with terminal_shell (a whole command line on Windows, the shell's path on macOS / Linux); takes effect after a restart\n"
    )
}

/// 保存"不自动睡眠"（菜单栏图标的菜单里切换的，macOS）
pub fn save_prevent_sleep(on: bool) -> Result<()> {
    edit(|doc| {
        put_prevent_sleep(doc, on);
        Ok(())
    })
}

/// 写入 `prevent_sleep`（模板里没有：默认照常睡眠。加上时带一段说明）
fn put_prevent_sleep(doc: &mut DocumentMut, on: bool) {
    put_setting(
        doc,
        "prevent_sleep",
        toml_edit::value(on),
        prevent_sleep_note,
    );
}

/// `prevent_sleep` 前面的说明
fn prevent_sleep_note() -> String {
    tr!(
        "# 不自动睡眠（macOS）：Airhand 作为被控端运行、接着外接电源时，电脑不因为空闲而睡眠，一直能被连接（显示器照常熄灭）。在菜单栏或设置 → 通用里切换时记下\n",
        "# Prevent automatic sleep (macOS): while Airhand runs as a host on a power adapter, the computer doesn't sleep when idle, so it can always be reached (the display still turns off). Saved when you switch it in the menu bar or Settings → General\n"
    )
}

/// 保存"远程控制时暂停隔空投送"（菜单栏图标的菜单里切换的，macOS）
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn save_pause_awdl(on: bool) -> Result<()> {
    edit(|doc| {
        put_pause_awdl(doc, on);
        Ok(())
    })
}

/// 写入 `pause_awdl`（模板里没有：默认不暂停。加上时带一段说明）
fn put_pause_awdl(doc: &mut DocumentMut, on: bool) {
    put_setting(doc, "pause_awdl", toml_edit::value(on), pause_awdl_note);
}

/// `pause_awdl` 前面的说明
fn pause_awdl_note() -> String {
    tr!(
        "# 远程控制时暂停隔空投送（macOS）：用 Wi-Fi 联网、被远程控制或者控制别的电脑时暂停 AWDL（隔空投送、隔空播放、随航、通用控制等用的 Wi-Fi 直连），远程控制不再周期性地卡顿，结束后恢复。要装一个小组件，在菜单栏或设置 → 通用里切换时记下\n",
        "# Pause AirDrop during remote control (macOS): while on Wi-Fi and being controlled or controlling another computer, pause AWDL (the Wi-Fi peer-to-peer link of AirDrop, AirPlay, Sidecar, Universal Control and the like) so remote control doesn't stutter now and then; it resumes afterwards. Needs a small helper; saved when you switch it in the menu bar or Settings → General\n"
    )
}

/// 保存更新的设置。服务也要校验从托盘收到的加速源；没有公钥的构建不改这个配置。
pub fn save_update(
    channel: airhand_updater::Channel,
    check: bool,
    proxy: Option<&str>,
) -> Result<()> {
    edit(|doc| {
        put_update_channel(doc, channel);
        if let Some(value) = proxy {
            let prefix = airhand_updater::normalize_proxy(value)
                .ok_or_else(|| anyhow::anyhow!("invalid update_proxy"))?;
            put_update_proxy(doc, &prefix);
        }
        put_check_updates(doc, check);
        Ok(())
    })
}

fn put_update_proxy(doc: &mut DocumentMut, proxy: &str) {
    put_setting(doc, "update_proxy", toml_edit::value(proxy), || {
        tr!(
            "# 更新加速：空串直连 GitHub，或填受信任的 HTTPS 前缀。只在内置了更新公钥时生效\n",
            "# Update proxy: leave empty for GitHub or enter a trusted HTTPS prefix. Requires a built-in update public key\n"
        )
    });
}

/// 写入 `update_channel`（模板里没有：默认正式版。加上时带一段说明）
fn put_update_channel(doc: &mut DocumentMut, channel: airhand_updater::Channel) {
    put_setting(
        doc,
        "update_channel",
        toml_edit::value(channel.code()),
        update_channel_note,
    );
}

/// 写入 `check_updates`（模板里没有：默认自动检查。加上时带一段说明）
fn put_check_updates(doc: &mut DocumentMut, on: bool) {
    put_setting(
        doc,
        "check_updates",
        toml_edit::value(on),
        check_updates_note,
    );
}

/// `update_channel` 前面的说明
fn update_channel_note() -> String {
    tr!(
        "# 更新通道：\"stable\"（正式版，默认）或 \"prerelease\"（预发布版：也升级到正在测试的 -rc 版本，新功能来得早，可能不稳定）。在主窗口的设置 → 更新里切换时记下。只往新版本升级：换回正式版不会降级\n",
        "# Update channel: \"stable\" (releases, the default) or \"prerelease\" (also the -rc versions being tested: new features sooner, possibly unstable). Saved when you switch it in the main window's Settings → Updates. Updates only go forward: switching back to stable doesn't downgrade\n"
    )
}

/// `check_updates` 前面的说明
fn check_updates_note() -> String {
    tr!(
        "# 自动检查更新（启动后和每 6 小时问一次 GitHub）。发现新版本只提示，点了\"更新\"才下载安装。在主窗口的设置 → 更新里切换时记下\n",
        "# Check for updates automatically (asks GitHub after starting and every 6 hours). A new version is only announced; it's downloaded and installed when you click \"Update\". Saved when you switch it in the main window's Settings → Updates\n"
    )
}

fn first_table(doc: &mut DocumentMut) -> Option<&mut toml_edit::Table> {
    doc.iter_mut().find_map(|(_, item)| match item {
        Item::Table(t) => Some(t),
        Item::ArrayOfTables(a) => a.get_mut(0),
        _ => None,
    })
}

/// 写入文件开头的一项设置（`key = value`）。已经有了就只改值；没有（模板里没有）时加上 `note()` 这段说明，
/// 排在已有的设置后面；一项设置都没有时放在文件开头的说明后面
/// （直接插入的话 toml_edit 会把它排在整个文件的第一行，开头的说明前面）
fn put_setting(doc: &mut DocumentMut, key: &str, value: Item, note: fn() -> String) {
    if let Some(item) = doc.get_mut(key) {
        *item = value;
        return;
    }
    let note = note();
    // 文件开头的说明属于排在最前面的那一项：已经有别的值时是那个值，
    // 否则是第一个表（模板里的 [[relays]]），这时在最后一个空行处分开，前半段移到这一项前面
    let has_values = doc.iter().any(|(_, item)| item.is_value());
    let mut prefix = format!("\n{note}");
    if !has_values && let Some(table) = first_table(doc) {
        let old = table
            .decor()
            .prefix()
            .and_then(|p| p.as_str())
            .unwrap_or_default()
            .to_string();
        let (head, tail) = old
            .rfind("\n\n")
            .map_or((old.as_str(), ""), |i| old.split_at(i + 1));
        prefix = format!("{head}\n{note}");
        table
            .decor_mut()
            .set_prefix(format!("\n{}", tail.trim_start_matches('\n')));
    }
    doc.insert(key, value);
    if let Some(mut key) = doc.as_table_mut().key_mut(key) {
        key.leaf_decor_mut().set_prefix(prefix);
    }
}

/// 去掉文件开头的一项设置（连同它前面的说明）。文件开头的说明属于排在最前面的那一项（见 [`put_setting`]）：
/// 去掉的是它的话，开头的说明（最后一个空行之前的部分）留给新的第一项（下一项设置，没有了就是第一个表）
#[cfg(windows)]
fn remove_setting(doc: &mut DocumentMut, key: &str) {
    let first = doc
        .iter()
        .find(|(_, item)| item.is_value())
        .is_some_and(|(k, _)| k == key);
    let prefix = doc
        .as_table()
        .key(key)
        .and_then(|k| k.leaf_decor().prefix())
        .and_then(|p| p.as_str())
        .unwrap_or_default()
        .to_string();
    if doc.remove(key).is_none() || !first {
        return;
    }
    let Some(i) = prefix.rfind("\n\n") else {
        return;
    };
    let head = &prefix[..=i];
    if head.trim().is_empty() {
        return;
    }
    let join = |old: &str| format!("{head}\n{}", old.trim_start_matches('\n'));
    let next_value = doc
        .iter()
        .find(|(_, item)| item.is_value())
        .map(|(k, _)| k.to_string());
    if let Some(next) = next_value {
        if let Some(mut k) = doc.as_table_mut().key_mut(&next) {
            let old = k
                .leaf_decor()
                .prefix()
                .and_then(|p| p.as_str())
                .unwrap_or_default()
                .to_string();
            k.leaf_decor_mut().set_prefix(join(&old));
        }
    } else if let Some(table) = first_table(doc) {
        let old = table
            .decor()
            .prefix()
            .and_then(|p| p.as_str())
            .unwrap_or_default()
            .to_string();
        table.decor_mut().set_prefix(join(&old));
    }
}

/// macOS 上 `autostart` 前面的说明
fn autostart_note() -> String {
    tr!(
        "# 登录时自动启动（\"系统设置 → 通用 → 登录项\"里的\"登录时打开\"）。第一次从\"应用程序\"文件夹运行时默认打开。\n# 以系统设置为准：在菜单栏图标的菜单里切换、或者在系统设置里改，这里都会跟着更新；只改这一项不起作用\n",
        "# Open at login (\"Open at Login\" in System Settings → General → Login Items). Turned on the first time Airhand runs from the Applications folder.\n# System Settings is what counts: switch it in the menu bar icon's menu or in System Settings and this line follows; editing only this line has no effect\n"
    )
}

// ───────────────────────────── 端到端加密的身份和配对 ─────────────────────────────

/// Transfer the validated snapshot, including disabled entries, exactly once.
/// Do not read the file again or manufacture identities on a failed read.
pub(crate) fn starting_hosts() -> SavedHosts {
    #[cfg(test)]
    if path().is_none() {
        return credentials::read_all(&fresh_document().unwrap()).unwrap();
    }
    STARTING_HOSTS
        .lock()
        .unwrap()
        .take()
        .expect("check_host_profile must precede host startup")
}

/// Only the account actually hosting this desktop can validate the secrets.
pub fn check_host_profile() -> Result<()> {
    let text = read_text().context("cannot read host configuration")?;
    let (settings, hosts) = validate_host(&text)?;
    SETTINGS
        .set(settings)
        .map_err(|_| anyhow::anyhow!("host settings already loaded"))?;
    *STARTING_HOSTS.lock().unwrap() = Some(hosts);
    *last() = Some(text);
    Ok(())
}

fn validate_host(text: &str) -> Result<(Settings, SavedHosts)> {
    let doc = checked_document(text)?;
    Ok((settings_from_doc(&doc), credentials::read_all(&doc)?))
}

#[cfg(test)]
pub(crate) mod tests;
