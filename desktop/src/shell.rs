//! Lifetime of the native desktop, independent of the number of GPUI windows.
//! The host and its authenticated service link are deliberately mutually
//! exclusive. No local HTTP server, inherited command pipe or UI subprocess.
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex, atomic::Ordering};
#[cfg(windows)]
use std::time::Duration;

#[cfg(windows)]
use airhand_host::winsvc::{self, ipc::ToAgent};
use airhand_host::{
    EXITING, config,
    management::{self, Action, Hosting},
    runtime,
    status::{self, StatusHub},
};
use airhand_updater as updater;
use anyhow::{Context as _, Result};
use gpui_kit::{App, Global};
use tokio::sync::mpsc;
use tracing::warn;

use crate::startup::{Installation, StartupMode};

pub enum Request {
    /// Process termination (SCM, OS signal, installer, updater), NOT a user
    /// request to stop the Windows service.
    Exit,
    #[cfg(windows)]
    StepAside,
    #[cfg(windows)]
    StopFailed,
    #[cfg(target_os = "macos")]
    Uninstall,
}

pub type Requests = mpsc::UnboundedSender<Request>;

#[derive(Clone)]
pub struct Shell {
    pub hub: StatusHub,
    pub updates: updater::StatusHub,
    pub updater: Option<Arc<updater::Updater>>,
    update_save: Rc<RefCell<Option<tokio::task::JoinHandle<()>>>>,
    host: Rc<RefCell<Option<Rc<Hosting>>>>,
    request: Requests,
}

impl Global for Shell {}

type UpdatePreferences = (updater::Channel, bool, Option<String>);

fn update_preferences(updates: &updater::StatusHub) -> UpdatePreferences {
    let u = updates.borrow();
    (u.channel, u.auto_check, u.proxy.clone())
}

static UPDATE_WRITER: Mutex<()> = Mutex::new(());

fn save_local_update(
    updates: &updater::StatusHub,
    expected: UpdatePreferences,
    write: impl FnOnce(updater::Channel, bool, Option<&str>) -> Result<()>,
) -> Result<()> {
    // Blocking tasks can start out of order. Serialize the recheck with the
    // write, but release the watch read guard before doing any disk I/O.
    let _writer = UPDATE_WRITER.lock().unwrap_or_else(|e| e.into_inner());
    if update_preferences(updates) == expected {
        let (channel, check, proxy) = expected;
        write(channel, check, proxy.as_deref())?;
    }
    Ok(())
}

impl Shell {
    #[cfg(all(test, windows, debug_assertions))]
    pub fn preview(request: Requests) -> Self {
        // Real UI and message pump, no IPC, update channel or live host.
        let hub = status::new_hub();
        hub.send_modify(|s| {
            for (server, code) in [("127.0.0.1:4433", 123456), ("127.0.0.1:4434", 654321)] {
                let mut relay = status::RelayStatus::new(config::HostRelay {
                    choice: config::ServerChoice::new(server, "").unwrap(),
                    enabled: true,
                });
                relay.server = airhand_link::ServerState::Connected;
                relay.code = Some(code);
                s.host.relays.push(relay);
            }
            // Exercise QR rendering for both address families without
            // binding a socket or opening the real host credential store.
            s.host.lan.settings.enabled = true;
            s.host.lan.server = airhand_link::ServerState::Connected;
            s.host.lan.addresses = vec![
                "192.168.1.2:4434".parse().unwrap(),
                "[fd00::1]:4434".parse().unwrap(),
            ];
            s.host.lan.pairing = Some("001122".into());
            s.host.view_only = Some(true);
            s.host.lock_on_end = Some(false);
            s.host.remote_terminal = Some(false);
            s.host.remote_files = Some(true);
            s.user_autostart = Some(false);
        });
        Self {
            hub,
            updates: updater::StatusHub::new(Default::default()),
            updater: None,
            update_save: Default::default(),
            host: Default::default(),
            request,
        }
    }

    pub fn get(cx: &App) -> Option<Self> {
        cx.try_global::<Self>().cloned()
    }

    pub fn start(mode: StartupMode, request: Requests) -> Self {
        assert!(mode.share && !mode.isolated);
        let hub = status::new_hub();
        let user = mode.install == Installation::User;
        let target = updater::Target::detect(
            mode.service(),
            user,
            #[cfg(target_os = "macos")]
            airhand_host::login_item::bundle(),
        );
        let settings = config::settings();
        let updates = updater::StatusHub::new(updater::initial(
            &target,
            settings.update_channel,
            &settings.update_proxy,
            settings.check_updates,
        ));
        #[cfg(windows)]
        if !mode.service() {
            if user {
                hub.send_modify(|s| s.user_autostart = Some(settings.autostart));
            }
            let tx = request.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(15)).await;
                    if tx.is_closed() {
                        return;
                    }
                    if winsvc::service_present() {
                        let _ = tx.send(if user {
                            Request::StepAside
                        } else {
                            Request::Exit
                        });
                        return;
                    }
                }
            });
        }
        #[cfg(target_os = "macos")]
        {
            if let Err(e) = runtime::mic::cleanup_stale() {
                warn!("virtual microphone recovery: {e:#}");
            }
            airhand_host::awdl::init(&hub);
        }

        let host = if mode.service() {
            #[cfg(windows)]
            {
                connect_service(&hub, request.clone())
            }
            #[cfg(not(windows))]
            unreachable!("service hosting is only available on Windows")
        } else {
            Hosting::InProcess(runtime::HostService::start(hub.clone()))
        };
        #[cfg(target_os = "macos")]
        management::mac_startup(hub.clone());
        #[cfg(target_os = "linux")]
        if mode.install == Installation::SystemPackage {
            management::linux_startup(&hub);
        }
        let tx = request.clone();
        let updater = updater::start(
            updates.clone(),
            target,
            &crate::startup::paths().cache,
            move || {
                let _ = tx.send(Request::Exit);
            },
        )
        .map(Arc::new);
        Self {
            hub,
            updates,
            updater,
            update_save: Default::default(),
            host: Rc::new(RefCell::new(Some(Rc::new(host)))),
            request,
        }
    }

    fn active(&self) -> Result<Rc<Hosting>> {
        self.host.borrow().clone().context("host has stopped")
    }

    pub fn action(&self, action: Action) {
        let Ok(host) = self.active() else { return };
        match action {
            Action::Quit => {
                let tx = self.request.clone();
                #[cfg(windows)]
                if matches!(&*host, Hosting::Service(_)) {
                    // Quit only after SCM confirmed stop. Failure leaves the
                    // UI and tray up so the user can disconnect or retry.
                    let fail = tx.clone();
                    winsvc::quit(
                        move || {
                            let _ = tx.send(Request::Exit);
                        },
                        move || {
                            let _ = fail.send(Request::StopFailed);
                        },
                    );
                    return;
                }
                let _ = tx.send(Request::Exit);
            }
            Action::Uninstall =>
            {
                #[cfg(target_os = "macos")]
                if status::can_uninstall() {
                    let _ = self.request.send(Request::Uninstall);
                }
            }
            action => management::dispatch(&host, &self.hub, action),
        }
    }

    pub async fn read_terminal_chunk(
        &self,
        number: u32,
        offset: u64,
    ) -> Result<Option<runtime::terminal::TerminalChunk>> {
        let host = self.active()?;
        management::read_terminal_chunk(&host, number, offset).await
    }

    pub async fn change_lan(&self, change: config::LanChange) -> Result<()> {
        match &*self.active()? {
            Hosting::InProcess(host) => host.change_lan(change).await,
            #[cfg(windows)]
            Hosting::Service(link) => {
                anyhow::ensure!(
                    self.hub.borrow().service.is_some_and(|s| s.connected),
                    "service unavailable"
                );
                tokio::time::timeout(Duration::from_secs(10), link.change_lan(change))
                    .await
                    .context("service did not confirm the LAN change")?
            }
        }
    }

    #[cfg(windows)]
    pub async fn set_lan_firewall(&self, change: winsvc::firewall::Change) -> Result<()> {
        let host = self.active()?;
        let Hosting::Service(link) = &*host else {
            anyhow::bail!("no installed host service");
        };
        anyhow::ensure!(
            self.hub.borrow().service.is_some_and(|s| s.connected),
            "service unavailable"
        );
        tokio::time::timeout(Duration::from_secs(10), link.set_lan_firewall(change))
            .await
            .context("service did not confirm the firewall change")?
    }

    pub async fn change_relay(&self, change: config::RelayChange) -> Result<()> {
        match &*self.active()? {
            Hosting::InProcess(host) => host.change_relay(change).await,
            #[cfg(windows)]
            Hosting::Service(link) => {
                anyhow::ensure!(
                    self.hub.borrow().service.is_some_and(|s| s.connected),
                    "service unavailable"
                );
                // Never write the system profile from a user's tray. Wait
                // for this pipe's receipt, not a coincident status update.
                tokio::time::timeout(Duration::from_secs(10), link.change_relay(change))
                    .await
                    .context("service did not confirm the relay change")?
            }
        }
    }

    pub fn save_update(&self) {
        let Ok(host) = self.active() else { return };
        let (channel, check, proxy) = update_preferences(&self.updates);
        match &*host {
            #[cfg(windows)]
            Hosting::Service(link) => link.send(ToAgent::SetUpdate {
                channel,
                check,
                proxy,
            }),
            Hosting::InProcess(_) => {
                let updates = self.updates.clone();
                let save = tokio::task::spawn_blocking(move || {
                    if let Err(e) =
                        save_local_update(&updates, (channel, check, proxy), config::save_update)
                    {
                        warn!("could not save update preferences: {e:#}");
                    }
                });
                // Older tasks either precede this write or fail the recheck
                // under UPDATE_WRITER. Only this receipt needs to be drained.
                self.update_save.replace(Some(save));
            }
        }
    }

    pub fn shutdown(&self) -> impl Future<Output = ()> + use<> {
        if let Some(updater) = &self.updater {
            updater.shutdown();
        }
        let host = self.host.borrow_mut().take();
        if host.is_some() {
            EXITING.store(true, Ordering::Release);
        }
        let local = matches!(host.as_deref(), Some(Hosting::InProcess(_)));
        drop(host);
        let freeze = local.then(|| {
            runtime::ending::shutdown();
            runtime::virtual_display::shutdown();
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            if let Err(e) = runtime::mic::shutdown() {
                warn!("virtual microphone shutdown: {e:#}");
            }
            // freeze waits for the filesystem lock and rejects future writes.
            // Never call it on GPUI or ahead of an already submitted save.
            let save = self.update_save.take();
            tokio::spawn(async move {
                if let Some(save) = save
                    && let Err(e) = save.await
                {
                    warn!("update preferences worker failed: {e}");
                }
                if let Err(e) = tokio::task::spawn_blocking(config::freeze).await {
                    warn!("host configuration shutdown failed: {e}");
                }
            })
        });
        let updater = self.updater.clone();
        async move {
            if let Some(freeze) = freeze {
                let _ = freeze.await;
            }
            if let Some(updater) = updater {
                // The installer itself may be waiting for this app to exit.
                let _ =
                    tokio::time::timeout(std::time::Duration::from_millis(150), updater.stopped())
                        .await;
            }
        }
    }
}

#[cfg(test)]
#[test]
fn local_update_writes_ignore_superseded_preferences() {
    let updates = updater::StatusHub::new(Default::default());
    let old = update_preferences(&updates);
    updates.send_modify(|u| {
        u.channel = updater::Channel::Prerelease;
        u.auto_check = true;
        u.proxy = Some("https://mirror.example/".into());
    });
    let latest = update_preferences(&updates);
    updates.send_modify(|u| u.state = updater::UpdateState::Checking);
    let mut written = Vec::new();
    let mut write = |channel, check, proxy: Option<&str>| {
        assert!(matches!(
            UPDATE_WRITER.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        ));
        written.push((channel, check, proxy.map(str::to_owned)));
        Ok(())
    };
    save_local_update(&updates, latest.clone(), &mut write).unwrap();
    save_local_update(&updates, old, &mut write).unwrap();
    assert_eq!(written, [latest]);
}

#[cfg(windows)]
fn connect_service(hub: &StatusHub, tx: Requests) -> Hosting {
    hub.send_modify(|s| {
        s.service = Some(status::ServiceStatus {
            connected: false,
            running: false,
            elsewhere: false,
            autostart: config::settings().autostart,
        })
    });
    std::thread::spawn(|| {
        if let Err(e) = winsvc::start() {
            warn!("cannot start Airhand service: {e:#}");
        }
    });
    // SYSTEM delegates OLE and user files to the logged-in user only.
    drop(winsvc::clip::start_tray());
    Hosting::Service(winsvc::ipc::AgentLink::start(hub.clone(), move || {
        let _ = tx.send(Request::Exit);
    }))
}

pub fn watch_exit(mode: StartupMode, tx: Requests) {
    if mode.isolated {
        return;
    }
    #[cfg(windows)]
    if mode.install != Installation::Portable {
        winsvc::watch_quit(mode.share, move || {
            let _ = tx.send(Request::Exit);
        });
    }
    #[cfg(unix)]
    tokio::spawn(async move {
        use tokio::signal::unix::{SignalKind, signal};
        let (Ok(mut term), Ok(mut hup), Ok(mut int)) = (
            signal(SignalKind::terminate()),
            signal(SignalKind::hangup()),
            signal(SignalKind::interrupt()),
        ) else {
            return;
        };
        tokio::select! {
            _ = term.recv() => (),
            _ = hup.recv() => (),
            _ = int.recv() => (),
            _ = tx.closed() => return,
        }
        let _ = tx.send(Request::Exit);
    });
}
