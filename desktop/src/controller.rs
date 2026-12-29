//! Each controller owns one namespace: the standalone LAN service or a
//! specific relay. Changing hub settings cannot retarget existing windows.
use crate::launch::{SessionLaunch, check_session};
use airhand_link::controller::policy::{self, Retry};
use airhand_link::controller::{Command, ControllerService, SessionInfo, SessionUi};
use airhand_link::{LinkConfig, Problem, ServerState, lan};
use airhand_profile::{Device, Profile};
use airhand_proto::handshake::DeviceAction;
use airhand_proto::session::DeviceActionStatus;
use airhand_proto::signal::{DevicePresence, WatchedDevice};
use std::sync::Arc;
use tokio::sync::{broadcast, watch};

pub struct Controller {
    pub service: ControllerService,
    /// Session retries need the raw progress of each connection attempt.
    pub state: watch::Receiver<ServerState>,
    server: String,
    online: broadcast::Sender<u32>,
    snapshots: watch::Sender<RelaySnapshot>,
}

/// Publish status and presence together. Even if the UI sleeps through a
/// disconnect and reconnect, it cannot show the previous connection's hosts.
#[derive(Clone, PartialEq)]
pub(crate) struct RelaySnapshot {
    pub status: ServerState,
    pub presence: DevicePresence,
}

impl RelaySnapshot {
    pub fn new(status: ServerState) -> Self {
        Self {
            status,
            presence: DevicePresence::default(),
        }
    }

    fn set_status(&mut self, next: ServerState) -> bool {
        if crate::ui::keep_relay_feedback(&self.status, &next) {
            return false;
        }
        if next != ServerState::Connected {
            self.presence.online.clear();
            self.presence.offline.clear();
        }
        self.status = next;
        true
    }

    fn set_presence(&mut self, next: &DevicePresence) -> bool {
        if self.status != ServerState::Connected
            || next.generation != self.presence.generation
            || self.presence == *next
        {
            return false;
        }
        self.presence.clone_from(next);
        true
    }
}

impl Controller {
    pub fn relay(profile: &Profile, server: &str) -> anyhow::Result<Arc<Self>> {
        Ok(Self::from_link(profile, profile.link_for(server)?))
    }

    pub fn lan(profile: &Profile) -> Arc<Self> {
        Self::from_link(profile, airhand_profile::lan_link())
    }

    fn from_link(profile: &Profile, link: Arc<LinkConfig>) -> Arc<Self> {
        let (send, state) = watch::channel(ServerState::Connecting);
        let snapshots = watch::Sender::new(RelaySnapshot::new(ServerState::Connecting));
        let status_updates = snapshots.clone();
        let (online, _) = broadcast::channel(128);
        let notify = online.clone();
        let server = link.server.clone();
        let service = ControllerService::start(
            link,
            tokio::runtime::Handle::current(),
            Arc::new(move |status| {
                status_updates.send_if_modified(|snapshot| snapshot.set_status(status.clone()));
                send.send_replace(status);
            }),
            Arc::new(move |code| {
                let _ = notify.send(code);
            }),
            profile.identity.clone(),
        );
        Arc::new(Self {
            service,
            state,
            server,
            online,
            snapshots,
        })
    }

    fn check_target(&self, device: &Device) -> Result<(), Problem> {
        if device.server != self.server {
            return Err(Problem::NotConnected);
        }
        if !device.valid_target() {
            return Err(Problem::InvalidCode);
        }
        Ok(())
    }

    pub fn ready(&self) -> bool {
        *self.state.borrow() == ServerState::Connected
    }

    /// A one-shot request never enters the desktop's wait/reconnect loop.
    pub async fn device_action(
        &self,
        device: &Device,
        action: DeviceAction,
    ) -> Result<DeviceActionStatus, Problem> {
        self.check_target(device)?;
        if !self.ready() {
            return Err(Problem::NotConnected);
        }
        let key = device.host_key.as_deref().ok_or(Problem::PairingRequired)?;
        self.service
            .device_action(&device.code, key, device.resume, action)
            .await
    }

    pub fn subscribe(&self) -> watch::Receiver<RelaySnapshot> {
        self.snapshots.subscribe()
    }

    pub fn watch_devices(&self, list: &[Device]) -> RelaySnapshot {
        if self.server == lan::NAMESPACE {
            return self.snapshots.borrow().clone();
        }
        let devices = watched_devices(&self.server, list);
        let generation = self.snapshots.borrow().presence.generation.wrapping_add(1);
        self.snapshots.send_modify(|snapshot| {
            snapshot.presence = DevicePresence {
                generation,
                ..Default::default()
            };
        });
        let snapshots = self.snapshots.clone();
        let _ = self
            .service
            .watch_devices(generation, devices, move |snapshot| {
                snapshots.send_if_modified(|current| current.set_presence(snapshot));
            });
        self.snapshots.borrow().clone()
    }

    pub async fn connect(
        self: &Arc<Self>,
        launch: &SessionLaunch,
        pairing: Option<String>,
        automatic: bool,
        ui: Arc<dyn SessionUi>,
        waiting: impl Fn(bool),
    ) -> Result<Connection, Problem> {
        self.check_target(&launch.device)?;
        let code = &launch.device.code;
        let mut state = self.state.clone();
        let mut opts = launch.options(pairing);
        opts.automatic = automatic;
        loop {
            let online = if launch.device.is_lan() {
                None
            } else {
                wait_for_relay(&mut state).await?;
                // Subscribe before the request: an online event can race its
                // offline reply. Don't consume stale events from earlier attempts.
                Some(self.online.subscribe())
            };
            // Keep the adapter dormant during setup. Only the foreground
            // window can start sync after receiving control and a picture.
            let (clipboard_mode, clipboard) = airhand_clipboard::opt_in();
            let failure = match self
                .service
                .connect_with_policy(code, opts.clone(), ui.clone(), clipboard_mode)
                .await
            {
                Ok(info) => {
                    let connection = Connection {
                        controller: self.clone(),
                        info,
                        clipboard,
                        #[cfg(target_os = "macos")]
                        _wifi: airhand_host::awdl::session(),
                    };
                    check_session(&launch.device, &connection.info)?;
                    return Ok(connection);
                }
                Err(error) => error,
            };
            match failure.recovery {
                Retry::Stop => return Err(failure.reason),
                Retry::WhenOnline => {
                    let Some(mut online) = online else {
                        return Err(failure.reason);
                    };
                    let target = airhand_proto::parse_code(code).ok_or(Problem::InvalidCode)?;
                    opts.failures = 0;
                    waiting(true);
                    wait_for_host(target, &mut state, &mut online).await?;
                    waiting(false);
                }
                Retry::After { delay_ms, failures } => {
                    opts.failures = failures;
                    // The window owns this future. Dropping it cancels both
                    // the timer and any pending request; no detached retry.
                    tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                }
            }
        }
    }
}

async fn wait_for_relay(state: &mut watch::Receiver<ServerState>) -> Result<(), Problem> {
    loop {
        match &*state.borrow_and_update() {
            ServerState::Connected => return Ok(()),
            ServerState::Disconnected { reason } if !policy::transient(reason) => {
                return Err(reason.clone());
            }
            _ => {}
        }
        state.changed().await.map_err(|_| Problem::ServerLost {
            detail: "relay stopped".into(),
        })?;
    }
}

async fn wait_for_host(
    target: u32,
    state: &mut watch::Receiver<ServerState>,
    online: &mut broadcast::Receiver<u32>,
) -> Result<(), Problem> {
    use broadcast::error::RecvError;
    loop {
        tokio::select! {
            // On a new relay connection the wait must be registered again.
            changed = state.changed() => return changed.map_err(|_| Problem::NotConnected),
            event = online.recv() => match event {
                Ok(code) if code != target => continue,
                Ok(_) | Err(RecvError::Lagged(_)) => return Ok(()),
                Err(RecvError::Closed) => return Err(Problem::NotConnected),
            }
        }
    }
}

#[tokio::test]
async fn offline_wait_uses_only_the_target_or_a_new_relay_and_propagates_refusals() {
    let (status, mut state) = watch::channel(ServerState::Connected);
    let (notify, mut online) = broadcast::channel(4);
    wait_for_relay(&mut state).await.unwrap();
    notify.send(123456).unwrap();
    tokio::select! {
        biased;
        _ = wait_for_host(654321, &mut state, &mut online) => panic!("unrelated device"),
        _ = std::future::ready(()) => {}
    }
    notify.send(654321).unwrap();
    wait_for_host(654321, &mut state, &mut online)
        .await
        .unwrap();
    status.send_replace(ServerState::Connected);
    wait_for_host(654321, &mut state, &mut online)
        .await
        .unwrap();
    status.send_replace(ServerState::Disconnected {
        reason: Problem::CertMismatch,
    });
    assert_eq!(wait_for_relay(&mut state).await, Err(Problem::CertMismatch));
    drop(notify);
    assert_eq!(
        wait_for_host(654321, &mut state, &mut online).await,
        Err(Problem::NotConnected)
    );
}

// Always scope credentials to the relay that actually owns the connection,
// even if the hub has already switched to another server.
pub(crate) fn watched_devices(server: &str, list: &[Device]) -> Vec<WatchedDevice> {
    list.iter()
        .filter(|device| !device.is_lan() && device.server == server && device.valid_target())
        .filter_map(|device| {
            Some(WatchedDevice {
                code: device.code.parse().ok()?,
                resume: device.resume?,
            })
        })
        .collect()
}

#[test]
fn presence_excludes_other_relays_and_unpaired_records() {
    let device = |server: &str, resume| Device {
        server: server.into(),
        code: "123456".into(),
        resume,
        ..Default::default()
    };
    let list = [
        device("other:1", Some([1; 16])),
        device("current:1", Some([2; 16])),
        device("current:1", None),
        device(lan::NAMESPACE, Some([3; 16])),
    ];
    assert!(watched_devices(lan::NAMESPACE, &list).is_empty());
    let watched = watched_devices("current:1", &list);
    assert_eq!(watched.len(), 1);
    assert_eq!(watched[0].code, 123456);
    assert_eq!(watched[0].resume, [2; 16]);
}

#[tokio::test]
async fn standalone_lan_accepts_addresses_without_a_relay_and_rejects_mis_scoped_credentials() {
    use crate::launch::{ConnectionMode, manual_target};
    use crate::playback::Media;
    let root = tempfile::tempdir().unwrap();
    let mut profile = Profile::isolated(root.path().join("profile"), "quick:1").unwrap();
    while let Some(relay) = profile.relays.last().cloned() {
        profile.edit_relay(Some(&relay), None).unwrap();
    }
    assert!(profile.server.is_empty());
    let controller = Controller::lan(&profile);
    assert!(controller.ready());
    let mut request = SessionLaunch {
        session: Default::default(),
        device: manual_target(
            &[],
            &profile.server,
            "192.168.7.5",
            Default::default(),
            Default::default(),
        )
        .unwrap(),
        mode: ConnectionMode::Control,
        route: profile.route,
        view: Vec::new(),
        extension_override: None,
    };
    let snapshot = controller.watch_devices(std::slice::from_ref(&request.device));
    assert_eq!(snapshot.presence.generation, 0);
    assert_eq!(snapshot.status, ServerState::Connected);
    // The real service validates pairing before dialing. This exercises
    // address dispatch without sending a packet or touching the clipboard.
    let (media, _inbox) = Media::channel(1);
    let result = controller
        .connect(&request, Some("bad".into()), false, media.clone(), |_| {
            panic!("LAN cannot wait for relay presence")
        })
        .await;
    assert!(matches!(result, Err(Problem::PairingFailed)));
    let action = DeviceAction::LockScreen;
    assert_eq!(
        controller.device_action(&request.device, action).await,
        Err(Problem::PairingRequired)
    );
    request.device.resume = Some([1; 16]);
    assert_eq!(
        controller.device_action(&request.device, action).await,
        Err(Problem::InvalidCode)
    );
    let result = controller
        .connect(&request, None, true, media, |_| unreachable!())
        .await;
    assert!(matches!(result, Err(Problem::InvalidCode)));
    request.device.server = "quick:1".into();
    request.device.code = "123456".into();
    assert_eq!(
        controller.device_action(&request.device, action).await,
        Err(Problem::NotConnected)
    );
}

#[test]
fn retries_keep_the_failure_visible_and_discard_stale_presence() {
    use ServerState::*;
    let mut shown = RelaySnapshot::new(Connecting);
    let offline = Disconnected {
        reason: Problem::ServerTimeout,
    };
    assert!(!shown.set_status(Connecting));
    assert!(shown.set_status(offline.clone()));
    for _ in 0..3 {
        assert!(!shown.set_status(Connecting));
        let retry = Disconnected {
            reason: Problem::ServerUnreachable {
                detail: "connection refused".into(),
            },
        };
        assert!(!shown.set_status(retry));
        assert_eq!(shown.status, offline);
    }
    let blocked = Disconnected {
        reason: Problem::CertMismatch,
    };
    assert!(shown.set_status(blocked.clone()));
    assert_eq!(shown.status, blocked);
    let live = DevicePresence {
        generation: 42,
        online: vec![123456],
        offline: vec![654321],
    };
    shown.presence.generation = live.generation;
    assert!(!shown.set_presence(&live));
    assert!(shown.set_status(Connected));
    assert!(shown.set_presence(&live));
    assert!(!shown.set_presence(&live));
    assert!(shown.set_status(Connecting));
    assert!(shown.set_status(Connected));
    assert!(shown.presence.online.is_empty() && shown.presence.offline.is_empty());
    assert!(shown.set_presence(&live));
    assert!(!shown.set_presence(&DevicePresence {
        generation: 41,
        ..Default::default()
    }));
    assert_eq!(shown.presence, live);
}

/// A cancelled window must also close a session that just finished connecting
/// on the network runtime but has not been installed in a view yet.
pub struct Connection {
    pub info: SessionInfo,
    pub clipboard: airhand_clipboard::ClipboardControl,
    controller: Arc<Controller>,
    #[cfg(target_os = "macos")]
    _wifi: airhand_host::awdl::Session,
}

impl Connection {
    pub fn sync_clipboard(&self, enabled: bool) -> bool {
        if !self.clipboard.set_enabled(enabled) {
            return false;
        }
        let sid = self.info.sid;
        if self
            .controller
            .service
            .command(Command::ClipboardSync { sid, enabled })
            .is_err()
        {
            let _ = self.clipboard.set_enabled(false);
            return false;
        }
        true
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        let _ = self
            .controller
            .service
            .command(Command::Disconnect { sid: self.info.sid });
    }
}
