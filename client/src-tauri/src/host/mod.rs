//! 被控端服务：保持与服务器的连接（自动重连、取回原控制码），并为每个控制端请求启动会话。

pub(crate) mod audio;
pub mod capture;
pub(crate) mod clock;
mod cursor;
#[cfg(windows)]
pub(crate) mod desktop;
#[cfg(any(windows, target_os = "linux"))]
pub(crate) mod dock;
pub mod encoder;
pub(crate) mod ending;
pub(crate) mod gamepad;
pub mod gate;
mod input;
#[cfg(target_os = "macos")]
pub(crate) mod macos;
pub(crate) mod mic;
mod pace;
mod pipeline;
mod power;
#[cfg(target_os = "macos")]
pub(crate) mod sck;
mod session;
pub(crate) mod terminal;
pub mod virtual_display;
#[cfg(target_os = "linux")]
pub(crate) mod x11;

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use airhand_link::ServerState;
use airhand_link::files::LocalFs;
use airhand_link::host::{Gate, HostEvents, LAN_SESSION_ID_BASE};
use airhand_link::lan::{DiscoveryInfo, DiscoveryResponder, Listener, host_key_hash, local_addrs};
use airhand_proto::signal::Reclaim;

use gate::DesktopGate;
use tauri::async_runtime::JoinHandle;
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

pub use airhand_link::host::HostCmd;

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

/// 被控端缺少的系统权限：`(屏幕与系统录音, 辅助功能)`，true = 缺少。目前只有 macOS 需要用户授权。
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
pub(crate) fn set_lock_on_end(hub: &StatusHub, on: bool) {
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

/// 菜单栏图标的菜单里切换"不自动睡眠"（macOS，见 [`power`]）：写进 config.toml，马上生效，菜单里跟着变。
/// 写不进去就不改（理由同 [`set_lock_on_end`]）。要写文件：不在主线程、异步任务里调用
pub(crate) fn set_prevent_sleep(hub: &StatusHub, on: bool) {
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

/// 本机的控制码和取回它用的密钥（服务器分配的，固定不变，见 `airhand_proto::signal` 的"固定控制码"）。克隆出来的是同一份。
///
/// 同一个进程里被控端停下再启动时（托盘进程里被控端一直运行，现在只有测试这样做；以前 macOS / Linux 打开控制台时
/// 被控端会停下）要接着用现在的控制码，所以服务器分配、更换控制码、换密钥时都记在这里，
/// 不能再从 [`config::settings`] 拿：那是进程启动时读到的内容，之后的变化都不在里面——拿着它去取回，
/// 刚装好（还没有控制码）时每次都会领到一个新的，更换过控制码时又会把换掉的旧控制码取回来。
/// 只在内存里：配置文件写不进去时，这次运行里也不会丢
#[derive(Clone, Default)]
pub struct HostCode(Arc<Mutex<Option<Option<Reclaim>>>>);

impl HostCode {
    /// 现在的控制码，`None`：还没有（让服务器分配一个）。第一次用时从配置文件读。不在创建时读：
    /// Windows 安装版的托盘也有一份但用不到，它解不开服务保存的密钥
    fn current(&self) -> Option<Reclaim> {
        *self.lock().get_or_insert_with(|| config::settings().code())
    }

    fn set(&self, code: Option<Reclaim>) {
        *self.lock() = Some(code);
    }

    fn lock(&self) -> MutexGuard<'_, Option<Option<Reclaim>>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub struct HostService {
    task: JoinHandle<()>,
    cmd: mpsc::UnboundedSender<HostCmd>,
    gate: Arc<DesktopGate>,
    /// 被控端运行期间按"不自动睡眠"不让电脑空闲睡眠（macOS，见 [`power`]）
    _hosting: power::Hosting,
}

impl HostService {
    /// 启动被控端，状态写进 `hub` 的 [`AppStatus::host`](crate::status::AppStatus::host)。
    /// `code`：取回哪个控制码；同一个进程里停下再启动的被控端要用同一个 [`HostCode`]
    pub fn start(hub: StatusHub, code: HostCode) -> Self {
        clock::init();
        let lock_on_end = Some(ending::lock_on_end());
        // 不自动睡眠只有 macOS 有（菜单里只在知道现在的设置时显示）
        let prevent_sleep = cfg!(target_os = "macos").then(power::prevent_sleep);
        let remote_terminal = Some(terminal::allowed());
        let gate = DesktopGate::load(hub.clone());
        let key_hash = Some(host_key_hash(gate.identity().public()));
        hub.send_if_modified(|s| {
            let changed = s.host.lock_on_end != lock_on_end
                || s.host.prevent_sleep != prevent_sleep
                || s.host.remote_terminal != remote_terminal
                || s.host.host_key_hash != key_hash;
            s.host.lock_on_end = lock_on_end;
            s.host.prevent_sleep = prevent_sleep;
            s.host.remote_terminal = remote_terminal;
            s.host.host_key_hash = key_hash;
            changed
        });
        let (cmd, rx) = mpsc::unbounded_channel();
        let task = tauri::async_runtime::spawn(run(hub, gate.clone(), code, rx));
        Self {
            task,
            cmd,
            gate,
            _hosting: power::hosting(),
        }
    }

    pub fn send(&self, c: HostCmd) {
        let _ = self.cmd.send(c);
    }

    /// 本机的身份、配对码、配对过的控制端（托盘菜单里换配对码、忘掉配对过的控制端）
    pub fn gate(&self) -> &Arc<DesktopGate> {
        &self.gate
    }

    /// 向被控端发命令的另一个入口（系统服务里的被控端经命名管道收到托盘的命令）
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn commands(&self) -> mpsc::UnboundedSender<HostCmd> {
        self.cmd.clone()
    }
}

impl Drop for HostService {
    fn drop(&mut self) {
        // 中止任务会依次释放会话、QUIC 连接（自动向服务器发送关闭帧）
        self.task.abort();
    }
}

async fn run(
    hub: StatusHub,
    gate: Arc<DesktopGate>,
    code: HostCode,
    mut cmds: mpsc::UnboundedReceiver<HostCmd>,
) {
    // 上次意外退出时虚拟显示器还启用着、防窥撤下的本机显示器还没放回来：先恢复，再接会话
    let _ = tokio::task::spawn_blocking(virtual_display::recover).await;
    let events = Arc::new(TrayStatus {
        hub,
        gate: gate.clone(),
        code: code.clone(),
    });
    run_transports(
        events,
        config::watch_link(),
        config::watch_lan(),
        DiscoveryResponder::bind,
        &mut cmds,
    )
    .await;
}

async fn run_transports(
    events: Arc<TrayStatus>,
    mut links: watch::Receiver<Arc<airhand_link::LinkConfig>>,
    mut lans: watch::Receiver<config::LanChoice>,
    bind_discovery: impl Fn() -> std::io::Result<DiscoveryResponder>,
    cmds: &mut mpsc::UnboundedReceiver<HostCmd>,
) {
    loop {
        let lan = *lans.borrow_and_update();
        let (lan_tx, lan_rx) = mpsc::unbounded_channel();
        let (relay_tx, relay_rx) = mpsc::unbounded_channel();
        let relay = async {
            if lan.enabled {
                std::future::pending::<()>().await;
            } else {
                run_relay(&events, &mut links, relay_rx).await;
            }
        };
        let restart = tokio::select! {
            () = listen_lan(&events, lan.port, lan.enabled, &bind_discovery, lan_rx) => false,
            () = relay => false,
            () = async {
                while let Some(cmd) = cmds.recv().await {
                    if cmd == HostCmd::KickAll {
                        terminal::kill_all();
                        let _ = lan_tx.send(cmd);
                    }
                    if !lan.enabled {
                        let _ = relay_tx.send(cmd);
                    }
                }
            } => false,
            change = lans.changed() => change.is_ok(),
        };
        // 本轮的监听器与会话已经释放。
        events.reset_transports();
        if !restart {
            return;
        }
    }
}

async fn run_relay(
    events: &Arc<TrayStatus>,
    links: &mut watch::Receiver<Arc<airhand_link::LinkConfig>>,
    mut cmds: mpsc::UnboundedReceiver<HostCmd>,
) {
    loop {
        let link = links.borrow_and_update().clone();
        events.server(ServerState::Connecting);
        let (tx, rx) = mpsc::unbounded_channel();
        let gate = events.gate.clone();
        let host = airhand_link::host::run(
            link,
            config::persistent(),
            events.code.current(),
            events.clone(),
            move |inc| {
                let gate = gate.clone();
                async move {
                    let _ = session::run(inc, gate).await;
                }
            },
            rx,
        );
        let restart = tokio::select! {
            () = host => false,
            () = async {
                while let Some(cmd) = cmds.recv().await {
                    let _ = tx.send(cmd);
                }
            } => false,
            change = links.changed() => change.is_ok(),
        };
        events.offline();
        if !restart {
            return;
        }
    }
}

const LAN_RETRY: Duration = Duration::from_secs(3);
const LAN_REFRESH: Duration = Duration::from_secs(5);

async fn listen_lan(
    events: &Arc<TrayStatus>,
    port: u16,
    strict: bool,
    bind_discovery: &impl Fn() -> std::io::Result<DiscoveryResponder>,
    mut cmds: mpsc::UnboundedReceiver<HostCmd>,
) {
    let (listener, actual_port) = loop {
        let bound = Listener::bind(port)
            .or_else(|error| {
                if strict {
                    Err(error)
                } else {
                    Listener::bind(0)
                }
            })
            .and_then(|listener| Ok((listener.local_addr()?.port(), listener)));
        match bound {
            Ok((actual_port, listener)) => break (listener, actual_port),
            Err(e) => {
                if strict {
                    events.lan_listener(port, Some(format!("{e:#}")));
                } else {
                    warn!("can't bind background LAN listener: {e:#}");
                }
                let retry = tokio::time::sleep(LAN_RETRY);
                tokio::pin!(retry);
                loop {
                    tokio::select! {
                        () = &mut retry => break,
                        cmd = cmds.recv() => if cmd.is_none() { return; },
                    }
                }
            }
        }
    };
    if strict {
        events.lan_listener(actual_port, None);
    }
    let (host_name, host_os) = crate::sysinfo::host_identity();
    let callbacks = events.clone();
    let host = airhand_link::host::run_lan(
        listener,
        &host_name,
        &host_os,
        move |inc| {
            let callbacks = callbacks.clone();
            async move {
                let session_id = inc.session_id;
                let _ = session::run(inc, callbacks.gate.clone()).await;
                callbacks.ended(session_id);
            }
        },
        cmds,
    );
    let discovery = DiscoveryInfo {
        host_name: host_name.clone(),
        host_os: host_os.clone(),
        port: actual_port,
        host_key_hash: host_key_hash(events.gate.identity().public()),
        code: None,
    };
    tokio::select! {
        () = host => {}
        () = refresh_lan_addresses(&events.hub, actual_port), if strict => {}
        () = async {
            let result = match bind_discovery() {
                Ok(responder) => advertise_lan(responder, &events.hub, discovery, strict).await,
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                warn!(%error, "LAN discovery responder stopped");
            }
            // 发现服务独立于会话监听。绑定或应答失败时，继续接受局域网连接。
            std::future::pending::<()>().await;
        } => {}
    }
}

async fn advertise_lan(
    responder: DiscoveryResponder,
    hub: &StatusHub,
    mut info: DiscoveryInfo,
    strict: bool,
) -> std::io::Result<()> {
    let mut status = hub.subscribe();
    if !strict {
        info.code = status.borrow_and_update().host.code;
    }
    let (state, incoming) = watch::channel(info);
    let update = async {
        while status.changed().await.is_ok() {
            let code = status.borrow_and_update().host.code;
            state.send_if_modified(|info| {
                if info.code == code {
                    return false;
                }
                info.code = code;
                true
            });
        }
    };
    tokio::select! {
        result = responder.run(incoming) => result,
        () = update, if !strict => Ok(()),
    }
}

async fn refresh_lan_addresses(hub: &StatusHub, port: u16) {
    let mut tick = tokio::time::interval(LAN_REFRESH);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        match tokio::task::spawn_blocking(move || local_addrs(port)).await {
            Ok(Ok(addrs)) => {
                let addrs: Vec<_> = addrs.iter().map(ToString::to_string).collect();
                hub.send_if_modified(|s| {
                    if s.host.lan_addrs == addrs {
                        return false;
                    }
                    s.host.lan_addrs = addrs;
                    true
                });
            }
            Ok(Err(e)) => warn!("can't enumerate LAN addresses: {e:#}"),
            Err(e) => warn!("can't enumerate LAN addresses: {e}"),
        }
    }
}

/// 被控端的状态写进托盘的 [`StatusHub`]，控制码记在 [`HostCode`] 里，并保存在 config.toml 里
struct TrayStatus {
    hub: StatusHub,
    gate: Arc<DesktopGate>,
    code: HostCode,
}

impl TrayStatus {
    fn reset_transports(&self) {
        self.hub.send_modify(|s| {
            s.host.code = None;
            s.host.controllers.clear();
            s.host.lan_mode = false;
            s.host.lan_port = None;
            s.host.lan_addrs.clear();
            s.host.lan_error = None;
        });
    }

    fn lan_listener(&self, port: u16, error: Option<String>) {
        self.hub.send_if_modified(|s| {
            let host = &mut s.host;
            if host.lan_mode && host.lan_port == Some(port) && host.lan_error == error {
                return false;
            }
            host.server = ServerState::Connecting;
            host.code = None;
            host.lan_mode = true;
            host.lan_port = Some(port);
            host.lan_addrs.clear();
            host.lan_error = error;
            true
        });
    }
}

/// 保存控制码（找不到配置文件的位置时什么也不做）。写不进去只是下次启动时换一个控制码，不影响这次运行
async fn save_code(code: Option<Reclaim>) {
    let r = tokio::task::spawn_blocking(move || config::save_code(code)).await;
    if let Ok(Err(e)) = r {
        warn!("can't save the control code: {e:#}");
    }
}

impl HostEvents for TrayStatus {
    fn server(&self, state: ServerState) {
        self.hub.send_if_modified(|st| {
            let changed = st.host.server != state;
            st.host.server = state;
            changed
        });
    }

    async fn registered(&self, code: Reclaim, changed: bool) {
        // 先记下来再保存：保存的时候被控端被停下（任务在这里被中止）也不丢
        self.code.set(Some(code));
        if changed {
            save_code(Some(code)).await;
        }
        self.hub.send_modify(|s| s.host.code = Some(code.code));
    }

    async fn released(&self) {
        self.code.set(None);
        self.hub.send_modify(|s| s.host.code = None);
        save_code(None).await;
    }

    fn ended(&self, session_id: u64) {
        self.hub.send_if_modified(|s| {
            let count = s.host.controllers.len();
            s.host.controllers.retain(|c| c.session_id != session_id);
            s.host.controllers.len() != count
        });
    }

    fn offline(&self) {
        self.hub.send_if_modified(|s| {
            let host = &mut s.host;
            let old_count = host.controllers.len();
            host.controllers
                .retain(|c| c.session_id > LAN_SESSION_ID_BASE);
            host.code.take().is_some() || host.controllers.len() != old_count
        });
    }

    fn kicked(&self, cmd: HostCmd) {
        if cmd == HostCmd::NewCode {
            self.hub.send_modify(|s| s.host.code = None);
            terminal::kill_all();
            // 更换控制码时也重置配对，以免旧控制端拿着原配对凭证连回来。
            self.gate.reset();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn switches_lan_port_and_relay_from_live_configuration() {
        use airhand_link::LinkConfig;
        use airhand_link::tasks::OwnedTask;
        use tokio::net::UdpSocket;
        use tokio::time::timeout;

        let hub = crate::status::new_hub();
        let events = Arc::new(TrayStatus {
            hub: hub.clone(),
            gate: DesktopGate::load(hub.clone()),
            code: HostCode::default(),
        });
        let blocked = Listener::bind(0).unwrap();
        let blocked_port = blocked.local_addr().unwrap().port();
        let free = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let free_port = free.local_addr().unwrap().port();
        drop(free);
        let relay = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let relay_addr = relay.local_addr().unwrap().to_string();
        let deadline = Duration::from_secs(8);
        let mut status = hub.subscribe();
        let (_link, links) = watch::channel(Arc::new(
            LinkConfig::new(&relay_addr, "", "host", "test").unwrap(),
        ));
        let (lan, lans) = watch::channel(config::LanChoice {
            enabled: true,
            port: blocked_port,
        });
        let (cmd, mut cmds) = mpsc::unbounded_channel();
        let mut task = OwnedTask(tokio::spawn(async move {
            run_transports(
                events,
                links,
                lans,
                || DiscoveryResponder::bind_addr("127.0.0.1:0".parse().unwrap()),
                &mut cmds,
            )
            .await;
        }));

        timeout(deadline, status.wait_for(|s| s.host.lan_error.is_some()))
            .await
            .unwrap()
            .unwrap();
        let view = crate::status::HostView::of(&status.borrow(), true);
        assert!(view.lan_mode && view.lan_addrs.is_empty());
        assert_eq!(view.lan_port, Some(blocked_port));
        let json = serde_json::to_value(view).unwrap();
        assert_eq!(json["lanMode"], true);
        assert_eq!(json["lanPort"], u64::from(blocked_port));
        assert_eq!(json["lanAddrs"], serde_json::json!([]));
        assert!(json["lanError"].is_string());

        lan.send_replace(config::LanChoice {
            enabled: true,
            port: free_port,
        });
        timeout(
            deadline,
            status.wait_for(|s| s.host.lan_ready() && s.host.lan_port == Some(free_port)),
        )
        .await
        .unwrap()
        .unwrap();
        let mut packet = [0; 1500];
        assert!(
            timeout(Duration::from_millis(200), relay.recv(&mut packet))
                .await
                .is_err()
        );

        lan.send_replace(config::LanChoice {
            enabled: false,
            port: free_port,
        });
        timeout(deadline, status.wait_for(|s| !s.host.lan_mode))
            .await
            .unwrap()
            .unwrap();
        assert!(
            timeout(deadline, relay.recv(&mut packet))
                .await
                .unwrap()
                .unwrap()
                > 0
        );
        let view = crate::status::HostView::of(&status.borrow(), true);
        assert!(view.controllers.is_empty() && view.lan_addrs.is_empty());
        assert!(view.lan_error.is_none() && view.lan_port.is_none());

        drop(cmd);
        timeout(deadline, &mut task.0).await.unwrap().unwrap();
    }

    fn loopback_signal() -> quinn::Endpoint {
        use base64::{Engine, engine::general_purpose::STANDARD};
        use quinn::crypto::rustls::QuicServerConfig;
        use quinn::rustls::{self, pki_types::PrivatePkcs8KeyDer};

        // 只用于回环信令测试的自签名 Ed25519 证书与私钥。
        let cert = STANDARD.decode(concat!(
            "MIIBMzCB5qADAgECAhR2g4Hk5ea1kbcc5gBeRmsew65JejAFBgMrZXAwIDEeMBwGA1UEAwwVQWlySGFuZCBsb29wYmFjayB0ZXN0",
            "MB4XDTI2MTIwOTEwNDkyOFoXDTM2MTIwNjEwNDkyOFowIDEeMBwGA1UEAwwVQWlySGFuZCBsb29wYmFjayB0ZXN0MCowBQYDK2Vw",
            "AyEAsDKdTmj+1Z90/EYizm5XshGgcTY6IWzf/9Q2BzK99xKjMjAwMB0GA1UdDgQWBBRJ8qAhLVT2y6z64t/3Rznkbk1QRTAPBgNV",
            "HRMBAf8EBTADAQH/MAUGAytlcANBACgumF7LNVBxbVa3fWxpCULX2JxCjwFJNzylCluatQXM5khayIDIKw/CoW5BuyBcWg7LHAHMISao7ScR8VAczQY=",
        )).unwrap();
        let key = STANDARD
            .decode("MC4CAQAwBQYDK2VwBCIEIKmKrMzFnWdb1Uo+/+OENJkyoNPnNxa1DQaPXoLXhaJ3")
            .unwrap();
        let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.into()], PrivatePkcs8KeyDer::from(key).into())
        .unwrap();
        tls.alpn_protocols = vec![airhand_proto::ALPN.to_vec()];
        let quic = QuicServerConfig::try_from(tls).unwrap();
        quinn::Endpoint::server(
            quinn::ServerConfig::with_crypto(Arc::new(quic)),
            "127.0.0.1:0".parse().unwrap(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn automatic_host_advertises_live_code_and_keeps_lan_after_relay_disconnect() {
        use airhand_link::controller::{
            ConnectOptions, ControllerService, Frontend, SessionEvent, SessionUi, UiClosed,
        };
        use airhand_link::lan::{LanDiscovery, discover_lan, resolve_lan};
        use airhand_link::secure::Identity;
        use airhand_link::tasks::OwnedTask;
        use airhand_link::wire::{read_msg, write_msg};
        use airhand_proto::signal::{ClientHello, ClientMsg, Peer, ServerHello, ServerMsg};
        use airhand_proto::{MAX_SIGNAL_MSG, Role};
        use tokio::time::timeout;

        struct NoUi;
        impl SessionUi for NoUi {
            fn event(&self, _: SessionEvent) -> Result<(), UiClosed> {
                Ok(())
            }
            fn packet(&self, _: Vec<u8>) -> Result<(), UiClosed> {
                Ok(())
            }
        }

        let relay = loopback_signal();
        let hub = crate::status::new_hub();
        let gate = DesktopGate::load(hub.clone());
        let identity = gate.identity();
        let host_hash = host_key_hash(identity.public());
        let reclaim = Reclaim {
            code: 482_913,
            secret: [5; 16],
        };
        let code = HostCode::default();
        code.set(Some(reclaim));
        let events = Arc::new(TrayStatus {
            hub: hub.clone(),
            gate,
            code,
        });
        let mut status = hub.subscribe();

        // 自动模式在首选端口被占用时仍能广播实际监听端口。
        let blocked = Listener::bind(0).unwrap();
        let blocked_port = blocked.local_addr().unwrap().port();
        let (_link_tx, links) = watch::channel(Arc::new(
            airhand_link::LinkConfig::new(
                relay.local_addr().unwrap().to_string(),
                "",
                "host",
                "test",
            )
            .unwrap(),
        ));
        let (_lan_tx, lans) = watch::channel(config::LanChoice {
            enabled: false,
            port: blocked_port,
        });
        let (cmd, mut cmds) = mpsc::unbounded_channel();
        let (discovery_tx, mut discovery_rx) = mpsc::unbounded_channel();
        let mut task = OwnedTask(tokio::spawn(async move {
            run_transports(
                events,
                links,
                lans,
                move || {
                    let responder = DiscoveryResponder::bind_addr("127.0.0.1:0".parse().unwrap())?;
                    let _ = discovery_tx.send(responder.local_addr()?);
                    Ok(responder)
                },
                &mut cmds,
            )
            .await;
        }));

        let deadline = Duration::from_secs(8);
        let incoming = timeout(deadline, relay.accept()).await.unwrap().unwrap();
        let signal = timeout(deadline, incoming).await.unwrap().unwrap();
        let (mut send, mut recv) = timeout(deadline, signal.accept_bi())
            .await
            .unwrap()
            .unwrap();
        let mut buf = Vec::new();
        let hello: ClientHello = timeout(deadline, read_msg(&mut recv, MAX_SIGNAL_MSG, &mut buf))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(hello.role, Role::Host);
        let register: ClientMsg = timeout(deadline, read_msg(&mut recv, MAX_SIGNAL_MSG, &mut buf))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            matches!(register, ClientMsg::Register { reclaim: Some(got), .. } if got == reclaim)
        );
        write_msg(&mut send, &ServerHello::new(None)).await.unwrap();
        write_msg(
            &mut send,
            &ServerMsg::Registered {
                code: reclaim.code,
                secret: reclaim.secret,
            },
        )
        .await
        .unwrap();
        timeout(
            deadline,
            status.wait_for(|s| s.host.code == Some(reclaim.code)),
        )
        .await
        .unwrap()
        .unwrap();

        let target = timeout(deadline, discovery_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let discovery = LanDiscovery {
            targets: Some(vec![target]),
            ..Default::default()
        };
        let peers = discover_lan(&discovery, discovery.discover_timeout)
            .await
            .unwrap();
        assert_eq!(peers.len(), 1);
        assert_eq!(
            peers[0].host_key_hash,
            airhand_link::secure::hex(&host_hash)
        );
        let addr: std::net::SocketAddr = peers[0].addr.parse().unwrap();
        assert_ne!(addr.port(), blocked_port);
        assert!(!status.borrow().host.lan_mode);
        assert!(status.borrow().host.lan_error.is_none());
        assert_eq!(
            resolve_lan(&discovery, reclaim.code, None, discovery.resolve_timeout)
                .await
                .unwrap(),
            vec![addr]
        );
        let controller = ControllerService::start_lan(
            "controller",
            "test",
            tokio::runtime::Handle::current(),
            Identity::generate(),
        );
        let error = controller
            .connect_lan(
                &peers[0].addr,
                ConnectOptions::default(),
                Arc::new(NoUi),
                Frontend::Browser,
            )
            .await
            .unwrap_err();
        assert_eq!(error, airhand_link::Problem::PairingRequired);

        // 用两条已认证会话的状态模拟托盘清理，避免在测试中启动屏幕捕获。
        let lan_id = LAN_SESSION_ID_BASE + 2;
        hub.send_modify(|s| {
            for session_id in [1, lan_id] {
                s.host.controllers.push(crate::status::Controller {
                    session_id,
                    peer: Peer {
                        name: "controller".into(),
                        ip: addr.ip(),
                    },
                    safety: Some("test".into()),
                    terminal: false,
                });
            }
        });
        signal.close(0u32.into(), b"test relay disconnected");
        relay.close(0u32.into(), b"test relay stopped");
        timeout(deadline, status.wait_for(|s| s.host.code.is_none()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            status
                .borrow()
                .host
                .controllers
                .iter()
                .map(|c| c.session_id)
                .collect::<Vec<_>>(),
            vec![lan_id]
        );
        assert!(
            resolve_lan(&discovery, reclaim.code, None, discovery.resolve_timeout)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            resolve_lan(
                &discovery,
                reclaim.code,
                Some(identity.public()),
                discovery.resolve_timeout
            )
            .await
            .unwrap(),
            vec![addr]
        );

        drop(cmd);
        timeout(deadline, &mut task.0).await.unwrap().unwrap();
        assert!(status.borrow().host.controllers.is_empty());
    }

    /// 服务器分配、换了密钥、放弃（更换控制码）都记进 [`HostCode`]：被控端停下再启动时取回的是现在的控制码，
    /// 不是进程启动时配置文件里的（测试里没有配置文件：一开始没有控制码）
    #[tokio::test]
    async fn restarted_host_reclaims_the_current_code() {
        let code = HostCode::default();
        assert_eq!(code.current(), None);
        let hub = crate::status::new_hub();
        let events = TrayStatus {
            hub: hub.clone(),
            gate: DesktopGate::load(hub.clone()),
            code: code.clone(),
        };
        // 托盘里只有一份，被控端每次启动拿的是它的克隆
        let next_start = code.clone();

        let first = Reclaim {
            code: 123_456,
            secret: [1; 16],
        };
        events.registered(first, true).await;
        assert_eq!(next_start.current(), Some(first));
        assert_eq!(hub.borrow().host.code, Some(123_456));

        // 断开所有控制端之后服务器换了密钥
        let rekeyed = Reclaim {
            secret: [2; 16],
            ..first
        };
        events.registered(rekeyed, true).await;
        assert_eq!(next_start.current(), Some(rekeyed));

        // 更换控制码：先放弃旧的（这时停下的话，再启动时领一个新的，不会取回旧的），再领到新的
        events.released().await;
        assert_eq!(next_start.current(), None);
        let second = Reclaim {
            code: 654_321,
            secret: [3; 16],
        };
        events.registered(second, true).await;
        assert_eq!(next_start.current(), Some(second));
    }
}
