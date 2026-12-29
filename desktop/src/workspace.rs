//! Application-owned controller state. Windows hold handles, not independent
//! lists of devices. A session retains the service on which it was opened.
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use airhand_link::{Problem, ServerState, controller::SessionInfo, lan};
use airhand_profile::{Device, Profile};
use anyhow::{Context as _, Result};
use gpui_kit::{Context, Task};

use crate::{
    controller::{Controller, RelaySnapshot, watched_devices},
    launch,
};

mod persistence;

pub struct Workspace {
    pub profile: Profile,
    /// Quick connect and settings show the last selected relay. Saved devices
    /// look up their own link, independent of that selection.
    pub status: ServerState,
    /// No relay worker, watch, or sign-in. The service dials only when asked.
    lan: Arc<Controller>,
    relays: HashMap<String, Slot>,
    queue: persistence::Queue,
    pending: usize,
}

struct Slot {
    snapshot: RelaySnapshot,
    relay: Option<Arc<Controller>>,
    _updates: Option<Task<()>>,
}

impl Drop for Slot {
    fn drop(&mut self) {
        // A session may still own this service after removal or a pin change.
        // Stop sending saved-device credentials on that old link.
        if let Some(relay) = &self.relay {
            relay.watch_devices(&[]);
        }
    }
}

impl Slot {
    fn install(
        server: String,
        relay: Result<Arc<Controller>>,
        devices: &[Device],
        cx: &mut Context<Workspace>,
    ) -> Self {
        let relay = match relay {
            Ok(relay) => relay,
            Err(error) => {
                return Self {
                    snapshot: RelaySnapshot::new(ServerState::Disconnected {
                        reason: Problem::failed(error),
                    }),
                    relay: None,
                    _updates: None,
                };
            }
        };
        let mut updates = relay.subscribe();
        let snapshot = relay.watch_devices(devices);
        let source = Arc::downgrade(&relay);
        let task = cx.spawn(async move |this, cx| {
            while updates.changed().await.is_ok() {
                let next = updates.borrow_and_update().clone();
                if this
                    .update(cx, |state, cx| {
                        let Some(slot) = state.relays.get_mut(&server) else {
                            return;
                        };
                        if slot
                            .relay
                            .as_ref()
                            .is_some_and(|r| source.ptr_eq(&Arc::downgrade(r)))
                            && next.presence.generation == slot.snapshot.presence.generation
                            && next != slot.snapshot
                        {
                            if server == state.profile.server {
                                state.status.clone_from(&next.status);
                            }
                            slot.snapshot = next;
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        Self {
            relay: Some(relay),
            snapshot,
            _updates: Some(task),
        }
    }
}

fn not_configured() -> ServerState {
    ServerState::Disconnected {
        reason: Problem::NotConnected,
    }
}

impl Workspace {
    pub fn new(profile: Profile, cx: &mut Context<Self>) -> Self {
        let (queue, updates) = persistence::Queue::start(profile.clone(), Controller::relay);
        cx.on_app_quit(|state, _| state.queue.shutdown()).detach();
        cx.spawn(async move |this, cx| {
            while let Ok(update) = updates.recv().await {
                if this
                    .update(cx, |state, cx| state.apply(update, cx))
                    .is_err()
                {
                    return;
                }
            }
            let _ = this.update(cx, |state, cx| {
                state.pending = 0;
                cx.notify();
            });
        })
        .detach();
        let mut this = Self {
            status: if profile.server.is_empty() {
                not_configured()
            } else {
                ServerState::Connecting
            },
            lan: Controller::lan(&profile),
            profile,
            queue,
            pending: 0,
            relays: HashMap::new(),
        };
        // The first link needs the same off-thread trust checks as a switch.
        this.edit(cx, |_| Ok(())).detach();
        this
    }

    pub fn pending(&self) -> bool {
        self.pending != 0
    }

    pub fn controller_for(&self, server: &str) -> Option<&Arc<Controller>> {
        if server == lan::NAMESPACE {
            Some(&self.lan)
        } else {
            self.relays.get(server)?.relay.as_ref()
        }
    }

    pub fn status_for(&self, server: &str) -> Option<&ServerState> {
        Some(&self.relays.get(server)?.snapshot.status)
    }

    pub fn online(&self, device: &Device) -> Option<bool> {
        device.resume?;
        let presence = &self.relays.get(&device.server)?.snapshot.presence;
        let code = device.code.parse().ok()?;
        if presence.online.contains(&code) {
            Some(true)
        } else if presence.offline.contains(&code) {
            Some(false)
        } else {
            None
        }
    }

    pub fn relay_key(&self) -> (String, String) {
        (
            self.profile.server.clone(),
            self.profile.fingerprint.clone(),
        )
    }

    /// Acknowledge only after GPUI has installed the worker's snapshot.
    pub fn edit<T: Send + 'static>(
        &mut self,
        cx: &mut Context<Self>,
        edit: impl FnOnce(&mut Profile) -> Result<T> + Send + 'static,
    ) -> Task<Result<T>> {
        let receipt = self.queue.submit(edit);
        if receipt.is_ok() {
            self.pending += 1;
            cx.notify();
        }
        cx.spawn(async move |_, _| receipt?.await.context("profile worker stopped")?)
    }

    fn apply(&mut self, update: persistence::Update, cx: &mut Context<Self>) {
        // Reconcile the exact worker snapshot, even after a partially successful
        // edit. A selection or alias change need not restart other subscriptions.
        let mut previous = std::mem::take(&mut self.relays);
        for (server, relay) in update.relays {
            let slot = if let Some(mut slot) = previous.remove(&server)
                && let Some(current) = &slot.relay
                && relay.as_ref().is_ok_and(|r| Arc::ptr_eq(r, current))
            {
                if watched_devices(&server, &self.profile.devices)
                    != watched_devices(&server, &update.profile.devices)
                {
                    slot.snapshot = current.watch_devices(&update.profile.devices);
                }
                slot
            } else {
                Slot::install(server.clone(), relay, &update.profile.devices, cx)
            };
            self.relays.insert(server, slot);
        }
        drop(previous);
        self.profile = update.profile;
        self.status = self
            .status_for(&self.profile.server)
            .cloned()
            .unwrap_or_else(not_configured);
        self.pending -= 1;
        cx.notify();
        (update.acknowledge)();
    }
}

/// A forget or re-pair that completed while a handshake was in flight takes
/// precedence over the late result. Never copy an old key to a new target.
pub fn remember(profile: &mut Profile, target: &Device, info: &SessionInfo) -> Result<()> {
    launch::check_session(target, info)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;
    profile.update_devices(|list| {
        let saved = launch::find_device(list, &target.server, &target.code);
        // A first-time connection has no pin yet. Another window may already
        // have paired while this one was opening, or renewed a revoked token
        // for the same host key. Neither result can be rolled back by a late save.
        if saved.and_then(|d| d.host_key.as_deref()) != target.host_key.as_deref()
            || saved.is_some_and(|d| d.resume != target.resume && d.resume != info.resume)
        {
            return list.to_vec();
        }
        launch::remember_device(list, target, info, now)
    })
}

pub fn save_layout(profile: &mut Profile, target: &Device) -> Result<()> {
    profile.update_devices(|list| {
        let mut list = list.to_vec();
        if let Some(device) = list.iter_mut().find(|d| {
            d.same_target(target) && target.host_key.is_some() && d.host_key == target.host_key
        }) {
            device.virtual_display = target.virtual_display;
            device.virtual_layout.clone_from(&target.virtual_layout);
        }
        list
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn status_and_presence_never_fall_back_to_the_quick_relay() {
        let root = tempfile::tempdir().unwrap();
        let profile = Profile::isolated(root.path().join("profile"), "quick:1").unwrap();
        let (queue, _) = persistence::Queue::start(profile.clone(), |_, _| unreachable!());
        let slot = |status, online, offline| {
            let mut snapshot = RelaySnapshot::new(status);
            snapshot.presence.online = online;
            snapshot.presence.offline = offline;
            Slot {
                snapshot,
                relay: None,
                _updates: None,
            }
        };
        let blocked = ServerState::Disconnected {
            reason: Problem::CertMismatch,
        };
        let mut workspace = Workspace {
            lan: Controller::lan(&profile),
            profile,
            status: ServerState::Connected,
            relays: HashMap::from([
                (
                    "quick:1".into(),
                    slot(ServerState::Connected, vec![123456], vec![]),
                ),
                (
                    "other:1".into(),
                    slot(ServerState::Connected, vec![], vec![123456]),
                ),
                ("blocked:1".into(), slot(blocked.clone(), vec![], vec![])),
            ]),
            queue,
            pending: 0,
        };
        let device = |server: &str| Device {
            code: "123456".into(),
            server: server.into(),
            resume: Some([9; 16]),
            ..Default::default()
        };
        assert_eq!(workspace.online(&device("quick:1")), Some(true));
        assert_eq!(workspace.online(&device("other:1")), Some(false));
        assert_eq!(workspace.status_for("blocked:1"), Some(&blocked));
        assert_eq!(workspace.online(&device("blocked:1")), None);
        assert_eq!(workspace.status_for("unknown:1"), None);
        assert_eq!(workspace.online(&device("unknown:1")), None);
        assert!(workspace.controller_for("unknown:1").is_none());
        assert!(workspace.controller_for(lan::NAMESPACE).is_some());
        assert!(workspace.status_for(lan::NAMESPACE).is_none());
        assert!(workspace.online(&device(lan::NAMESPACE)).is_none());
        let mut unpaired = device("quick:1");
        unpaired.resume = None;
        assert_eq!(workspace.online(&unpaired), None);
        workspace.queue.shutdown().await;
    }

    #[test]
    fn lan_pairing_pins_only_the_returned_address_and_survives_reopens() {
        let root = tempfile::tempdir().unwrap();
        let open = || Profile::isolated(root.path().join("profile"), "relay:4433").unwrap();
        let mut profile = open();
        let initial = Device {
            server: lan::NAMESPACE.into(),
            code: "10.1.2.3:4434".into(),
            ..Default::default()
        };
        let info = SessionInfo {
            sid: 1,
            code: initial.code.clone(),
            host_name: "Studio".into(),
            host_os: "Windows".into(),
            resume: None,
            host_key: "ab".repeat(32),
            safety: String::new(),
        };
        for invalid in [
            SessionInfo {
                resume: Some([3; 16]),
                ..info.clone()
            },
            SessionInfo {
                code: "10.1.2.3:4435".into(),
                ..info.clone()
            },
            SessionInfo {
                code: "123 456".into(),
                ..info.clone()
            },
        ] {
            assert!(remember(&mut profile, &initial, &invalid).is_err());
        }
        assert!(open().devices.is_empty());
        remember(&mut profile, &initial, &info).unwrap();
        let pinned = open().devices.remove(0);
        assert_eq!(pinned.host_key.as_ref(), Some(&info.host_key));
        assert!(pinned.resume.is_none());
        assert_eq!((&pinned.name, &pinned.os), (&info.host_name, &info.host_os));
        let changed = SessionInfo {
            host_key: "cd".repeat(32),
            ..info.clone()
        };
        assert!(remember(&mut profile, &pinned, &changed).is_err());
        remember(&mut profile, &initial, &changed).unwrap();
        assert_eq!(open().devices, std::slice::from_ref(&pinned));
        let mut other = open();
        other.save_devices(vec![]).unwrap();
        remember(&mut profile, &pinned, &info).unwrap();
        assert!(open().devices.is_empty());
    }

    #[test]
    fn pairing_and_layout_are_persistent_without_any_windows() {
        let root = tempfile::tempdir().unwrap();
        let open = || Profile::isolated(root.path().join("profile"), "127.0.0.1:4433").unwrap();
        let mut profile = open();
        let mut device = Device {
            server: profile.server.clone(),
            code: "123456".into(),
            ..Default::default()
        };
        let info = SessionInfo {
            sid: 1,
            code: "123 456".into(),
            host_name: "Test".into(),
            host_os: "Linux".into(),
            resume: Some([17; 16]),
            host_key: "ab".repeat(32),
            safety: String::new(),
        };
        remember(&mut profile, &device, &info).unwrap();
        let unpaired = device.clone();
        let late = SessionInfo {
            host_key: "cd".repeat(32),
            resume: Some([33; 16]),
            ..info.clone()
        };
        remember(&mut profile, &unpaired, &late).unwrap();
        device.host_key = Some(info.host_key.clone());
        device.resume = info.resume;
        assert_eq!(open().devices[0].resume, info.resume);
        assert_eq!(open().devices[0].host_key, device.host_key);
        let renewed = SessionInfo {
            resume: Some([42; 16]),
            ..info.clone()
        };
        // Toggling playback in the session must not change the next launch.
        device.connection.sound = false;
        remember(&mut profile, &device, &renewed).unwrap();
        remember(&mut profile, &device, &info).unwrap();
        let saved = open().devices.remove(0);
        assert_eq!(saved.resume, renewed.resume);
        assert!(saved.connection.sound);
        device.resume = renewed.resume;
        let mut other = open();
        let mut list = other.devices.clone();
        list[0].alias = Some("Renamed during handshake".into());
        other.save_devices(list).unwrap();
        other.set_server("127.0.0.1:4444", "").unwrap();
        remember(&mut profile, &device, &renewed).unwrap();
        device.virtual_display = Some(airhand_proto::session::VirtualDisplaySettings {
            width: 1920,
            height: 1080,
            scale: 125,
            follow: false,
        });
        save_layout(&mut profile, &device).unwrap();
        assert_eq!(open().devices[0].virtual_display, device.virtual_display);
        assert_eq!(
            open().devices[0].alias.as_deref(),
            Some("Renamed during handshake")
        );
        assert!(profile.set_server("127.0.0.1:5555", "").is_err());
        other.refresh().unwrap();
        other.save_devices(Vec::new()).unwrap();
        remember(&mut profile, &device, &info).unwrap();
        save_layout(&mut profile, &device).unwrap();
        assert!(open().devices.is_empty());
    }
}
