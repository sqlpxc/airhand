//! The standalone, interactive host CLI. Messages here are in-process only.
use crate::{config, runtime, single_instance, status};
#[cfg(test)]
use airhand_link::ServerState;
use anyhow::{Result, ensure};
use tokio::sync::{mpsc, watch};

#[derive(Default, Clone, PartialEq, Eq)]
pub struct LocalState {
    pub relays: Vec<LocalRelay>,
    pub lan: Option<LocalLan>,
    pub connections: usize,
}

#[derive(Clone, PartialEq, Eq)]
pub struct LocalLan {
    pub addresses: Vec<std::net::SocketAddr>,
    pub pairing: Option<String>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct LocalRelay {
    pub server: String,
    pub code: Option<String>,
    pub pairing: Option<String>,
}

#[derive(Clone, PartialEq, Eq)]
pub enum LocalAction {
    DisconnectAll,
    NewPairing(String),
}

/// A foreground, unprivileged host. Owning this object is the lifetime of
/// sharing: no service is installed/started, no system credentials are copied.
/// Start once, on an entered Tokio runtime, from a graphical user session.
pub struct InteractiveHost {
    service: Option<runtime::HostService>,
    updates: tokio::task::JoinHandle<()>,
    commands: tokio::task::JoinHandle<()>,
    _instance: single_instance::Guard,
}

pub type Controls = (mpsc::Sender<LocalAction>, watch::Receiver<LocalState>);

impl InteractiveHost {
    pub fn start() -> Result<(Self, Controls)> {
        tokio::runtime::Handle::try_current()?;
        check_desktop_user()?;
        #[cfg(windows)]
        ensure!(
            !crate::winsvc::service_present(),
            "Airhand service already installed; use the tray to control it"
        );
        let instance = single_instance::acquire(false)
            .ok_or_else(|| anyhow::anyhow!("another Airhand host or tray is already running"))?;
        config::select_directory(&airhand_paths::user_host_dir()?)?;
        config::ensure_file()?;
        config::check_host_profile()?;
        config::keep_file();
        #[cfg(target_os = "macos")]
        if let Err(e) = runtime::mic::cleanup_stale() {
            tracing::warn!("stale virtual microphone: {e:#}");
        }
        let hub = status::new_hub();
        #[cfg(target_os = "macos")]
        crate::awdl::init(&hub);
        let service = runtime::HostService::start(hub.clone());
        let (state, snapshots) = watch::channel(LocalState::default());
        let mut events = hub.subscribe();
        let updates = tokio::spawn(async move {
            loop {
                if state.send(project(&events.borrow_and_update())).is_err() {
                    break;
                }
                tokio::select! {
                    _ = state.closed() => break,
                    r = events.changed() => if r.is_err() { break },
                }
            }
        });
        let (send, mut actions) = mpsc::channel(8);
        let commands = service.commands();
        let commands = tokio::spawn(async move {
            while let Some(action) = actions.recv().await {
                let command = match action {
                    LocalAction::DisconnectAll => runtime::Command::KickAll,
                    LocalAction::NewPairing(server) => runtime::Command::Relay {
                        server,
                        action: runtime::RelayAction::NewPairing,
                    },
                };
                if commands.send(command).is_err() {
                    break;
                }
            }
        });
        Ok((
            Self {
                service: Some(service),
                updates,
                commands,
                _instance: instance,
            },
            (send, snapshots),
        ))
    }
}

impl Drop for InteractiveHost {
    fn drop(&mut self) {
        self.commands.abort();
        self.updates.abort();
        self.service.take();
        runtime::ending::shutdown();
        runtime::virtual_display::shutdown();
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Err(e) = runtime::mic::shutdown() {
            tracing::warn!("virtual microphone cleanup: {e:#}");
        }
        config::freeze();
    }
}

#[test]
fn cli_redacts_offline_and_locked_pairing() {
    let mut app = status::AppStatus::default();
    let mut r = status::RelayStatus::new(config::HostRelay {
        choice: config::ServerChoice::new("home:4433", "").unwrap(),
        enabled: true,
    });
    r.pairing = Some("123456".into());
    r.code = Some(234567);
    app.host.relays.push(r);
    assert!(project(&app).relays[0].pairing.is_none());
    app.host.relays[0].server = ServerState::Connected;
    assert_eq!(project(&app).relays[0].pairing.as_deref(), Some("123456"));
    app.host.relays[0].pairing_locked = true;
    assert!(project(&app).relays[0].pairing.is_none());
    app.host.relays[0].relay.enabled = false;
    assert!(project(&app).relays.is_empty());
    app.host.lan.settings.enabled = true;
    app.host.lan.pairing = Some("000123".into());
    assert!(project(&app).lan.unwrap().pairing.is_none());
    app.host.lan.server = ServerState::Connected;
    assert_eq!(
        project(&app).lan.unwrap().pairing.as_deref(),
        Some("000123")
    );
    app.host.lan.pairing_locked = true;
    assert!(project(&app).lan.unwrap().pairing.is_none());
}

fn project(app: &status::AppStatus) -> LocalState {
    LocalState {
        lan: app.shared_lan().map(|lan| LocalLan {
            addresses: if app.ready(airhand_link::lan::NAMESPACE) {
                lan.addresses.clone()
            } else {
                Vec::new()
            },
            pairing: app
                .pairing_code(airhand_link::lan::NAMESPACE)
                .map(str::to_owned),
        }),
        relays: app
            .shared_relays()
            .map(|r| {
                let server = &r.relay.choice.server;
                LocalRelay {
                    server: server.clone(),
                    code: app.control_code(server).map(|c| format!("{c:06}")),
                    pairing: app.pairing_code(server).map(str::to_owned),
                }
            })
            .collect(),
        connections: app.host.controllers.len(),
    }
}

#[cfg(windows)]
pub fn check_desktop_user() -> Result<()> {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Security::{
        CheckTokenMembership, CreateWellKnownSid, DuplicateToken, GetTokenInformation,
        IsWellKnownSid, PSID, SECURITY_MAX_SID_SIZE, SecurityIdentification, TOKEN_DUPLICATE,
        TOKEN_ELEVATION, TOKEN_ELEVATION_TYPE, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
        TokenElevation, TokenElevationType, TokenElevationTypeDefault, TokenIntegrityLevel,
        WinHighLabelSid, WinInteractiveSid, WinLocalSystemSid, WinMediumLabelSid, WinServiceSid,
    };
    use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentProcessId, OpenProcessToken,
    };
    use windows::core::{BOOL, Owned};

    ensure!(
        !crate::winsvc::is_agent() && crate::runtime::desktop::user_desktop(),
        "not on the user desktop"
    );
    // CreateProcess 使用进程令牌。不能用可能正在模拟别人的线程令牌，也不能把查询失败当成未提权。
    unsafe {
        let mut session = 0;
        ProcessIdToSessionId(GetCurrentProcessId(), &mut session)?;
        ensure!(session != 0 && session != u32::MAX, "not a user session");
        let mut token = HANDLE::default();
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY | TOKEN_DUPLICATE,
            &mut token,
        )?;
        let token = Owned::new(token);
        let mut elevation = TOKEN_ELEVATION::default();
        let mut len = 0;
        GetTokenInformation(
            *token,
            TokenElevation,
            Some((&raw mut elevation).cast()),
            size_of_val(&elevation) as u32,
            &mut len,
        )?;
        // UAC 关闭时（内置 Administrator、EnableLUA=0）令牌没有提权边界：
        // ElevationTypeDefault 表示没有链接令牌，高完整性是登录后的默认，
        // 不是越界；ElevationTypeFull 才说明是普通管理员通过 UAC 提权得到的令牌。
        let mut elevation_type = TOKEN_ELEVATION_TYPE::default();
        GetTokenInformation(
            *token,
            TokenElevationType,
            Some((&raw mut elevation_type).cast()),
            size_of_val(&elevation_type) as u32,
            &mut len,
        )?;
        let no_uac_boundary =
            elevation.TokenIsElevated != 0 && elevation_type == TokenElevationTypeDefault;
        ensure!(
            elevation.TokenIsElevated == 0 || no_uac_boundary,
            "You opened Airhand with administrator rights. Close it, then open it normally (double-click the icon)."
        );
        if no_uac_boundary {
            // 装在用户可写目录的副本仍会被启动时的 check_entry 拒绝
            // （见 desktop/src/startup.rs）。
            tracing::warn!("elevated token without a linked token: continuing as the built-in administrator");
        }

        // 普通登录只允许中完整性令牌，排除高完整性、SYSTEM 和 UIAccess；
        // 没有 UAC 边界的账户登录令牌本身就是高完整性（中完整性也接受，兜底）。
        #[repr(C)]
        struct Level {
            label: TOKEN_MANDATORY_LABEL,
            sid: [u8; SECURITY_MAX_SID_SIZE as usize],
        }
        let mut level: Level = std::mem::zeroed();
        GetTokenInformation(
            *token,
            TokenIntegrityLevel,
            Some((&raw mut level).cast()),
            size_of::<Level>() as u32,
            &mut len,
        )?;
        let sid = level.label.Label.Sid;
        let integrity_ok = IsWellKnownSid(sid, WinMediumLabelSid).as_bool()
            || (no_uac_boundary && IsWellKnownSid(sid, WinHighLabelSid).as_bool());
        ensure!(integrity_ok, "unsupported process integrity level");

        // CheckTokenMembership 需要模拟令牌，显式复制进程令牌，而不是传 None。
        let mut copy = HANDLE::default();
        DuplicateToken(*token, SecurityIdentification, &mut copy)?;
        let copy = Owned::new(copy);
        let member = |kind| -> windows::core::Result<bool> {
            let mut buf = [0u32; SECURITY_MAX_SID_SIZE as usize / 4];
            let mut len = size_of_val(&buf) as u32;
            let sid = PSID(buf.as_mut_ptr().cast());
            CreateWellKnownSid(kind, None, Some(sid), &mut len)?;
            let mut yes = BOOL::default();
            CheckTokenMembership(Some(*copy), sid, &mut yes)?;
            Ok(yes.as_bool())
        };
        ensure!(
            member(WinInteractiveSid)? && !member(WinLocalSystemSid)? && !member(WinServiceSid)?,
            "not an interactive user"
        );
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn check_desktop_user() -> Result<()> {
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    ensure!(
        uid != 0 && gid != 0 && unsafe { uid == libc::geteuid() && gid == libc::getegid() },
        "root or set-id process"
    );
    #[cfg(target_os = "macos")]
    ensure!(
        unsafe { libc::issetugid() == 0 } && crate::runtime::macos::screen_locked() == Some(false),
        "not an ordinary graphical login"
    );
    #[cfg(target_os = "linux")]
    {
        // 到 setup 时 GTK 已连上图形桌面。再由内核确认来自本人的登录会话，且不持有额外能力。
        let login = std::fs::read_to_string("/proc/self/loginuid")?;
        let status = std::fs::read_to_string("/proc/thread-self/status")?;
        ensure!(
            login.trim().parse::<u32>()? == uid && unsafe { libc::getauxval(libc::AT_SECURE) == 0 },
            "not an ordinary login"
        );
        ensure!(
            status.lines().any(|line| line
                .strip_prefix("CapPrm:")
                .is_some_and(|s| u64::from_str_radix(s.trim(), 16) == Ok(0))),
            "process capabilities nonempty or unknown"
        );
    }
    Ok(())
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn check_desktop_user() -> Result<()> {
    anyhow::bail!("unsupported desktop")
}
