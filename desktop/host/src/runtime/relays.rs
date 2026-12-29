//! One owner for changes from the tray, service pipe and CLI. Each relay
//! owns its registration, reclaim secret and gate. A separate LAN listener
//! shares the session machinery but never registers or requests a code.
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use airhand_link::ServerState;
use airhand_link::host::{HostCmd, HostEvents};
use airhand_link::lan::NAMESPACE;
use airhand_link::tasks::OwnedTask;
use airhand_proto::signal::Reclaim;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};
use tracing::warn;

use super::{gate::DesktopGate, power, session, terminal, virtual_display};
use crate::config::{self, HostRelay, LanChange, LanSettings, RelayChange, SavedHosts, SavedRelay};
use crate::status::{LanStatus, RelayStatus, StatusHub};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RelayAction {
    Disconnect,
    NewCode,
    NewPairing,
    ForgetPaired,
}

pub(crate) enum Command {
    KickAll,
    Relay {
        server: String,
        action: RelayAction,
    },
    Change(RelayChange, oneshot::Sender<Result<()>>),
    ChangeLan(LanChange, oneshot::Sender<Result<()>>),
    #[cfg(windows)]
    LanFirewall(
        Option<crate::winsvc::firewall::Change>,
        oneshot::Sender<Result<()>>,
    ),
    #[cfg(test)]
    Snapshot(String, oneshot::Sender<SavedRelay>),
}

pub struct HostService {
    task: OwnedTask<()>,
    cmd: mpsc::UnboundedSender<Command>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Startup {
    Desktop,
    /// Real registration and authentication, never desktop access in tests.
    #[cfg(test)]
    Registration,
}

impl HostService {
    pub fn start(hub: StatusHub) -> Self {
        Self::start_with(hub, config::starting_hosts(), Startup::Desktop)
    }

    fn start_with(hub: StatusHub, saved: SavedHosts, startup: Startup) -> Self {
        if startup == Startup::Desktop {
            super::init_host(&hub);
        }
        hub.send_modify(|s| {
            s.host.lan = LanStatus::new(saved.lan);
            s.host.relays = saved
                .relays
                .iter()
                .map(|r| RelayStatus::new(r.relay.clone()))
                .collect();
        });
        let (cmd, rx) = mpsc::unbounded_channel();
        Self {
            task: OwnedTask(tokio::spawn(run(hub, saved, rx, startup))),
            cmd,
        }
    }

    pub(crate) fn commands(&self) -> mpsc::UnboundedSender<Command> {
        self.cmd.clone()
    }

    pub(crate) fn send(&self, cmd: Command) {
        let _ = self.cmd.send(cmd);
    }

    pub async fn change_relay(&self, change: RelayChange) -> Result<()> {
        let (reply, result) = oneshot::channel();
        self.send(Command::Change(change, reply));
        result.await.context("host stopped during relay change")?
    }

    pub async fn change_lan(&self, change: LanChange) -> Result<()> {
        let (reply, result) = oneshot::channel();
        self.send(Command::ChangeLan(change, reply));
        result.await.context("host stopped during LAN change")?
    }

    #[cfg(test)]
    pub(crate) fn registration(hub: StatusHub, saved: Vec<SavedRelay>) -> Self {
        Self::start_with(
            hub,
            SavedHosts {
                relays: saved,
                ..Default::default()
            },
            Startup::Registration,
        )
    }

    #[cfg(test)]
    pub(crate) async fn snapshot(&self, server: &str) -> SavedRelay {
        let (reply, rx) = oneshot::channel();
        self.send(Command::Snapshot(server.to_owned(), reply));
        rx.await.unwrap()
    }
}

impl Drop for HostService {
    fn drop(&mut self) {
        self.task.abort();
        terminal::kill_all();
    }
}

enum Endpoint {
    Relay(HostRelay),
    Lan(LanSettings),
}

impl Endpoint {
    fn namespace(&self) -> &str {
        match self {
            Self::Relay(r) => &r.choice.server,
            Self::Lan(_) => NAMESPACE,
        }
    }

    fn enabled(&self) -> bool {
        match self {
            Self::Relay(r) => r.enabled,
            Self::Lan(lan) => lan.enabled,
        }
    }

    fn relay(&self) -> Option<&HostRelay> {
        match self {
            Self::Relay(r) => Some(r),
            Self::Lan(_) => None,
        }
    }
}

struct Slot {
    endpoint: Endpoint,
    access: Access,
    code: Arc<Mutex<Option<Reclaim>>>,
    registration: Option<Registration>,
}

// Do not generate a key or consume a pairing attempt on a disabled entry.
// Once opened, retain the gate (including the failure budget) across pauses.
enum Access {
    Stored(config::HostSecurity),
    Open(Arc<DesktopGate>),
}

struct Registration {
    gate: Arc<DesktopGate>,
    task: OwnedTask<()>,
    retry: Option<tokio::task::JoinHandle<()>>,
    commands: mpsc::UnboundedSender<HostCmd>,
    drained: oneshot::Receiver<()>,
}

impl Slot {
    fn new(saved: SavedRelay) -> Self {
        Self {
            endpoint: Endpoint::Relay(saved.relay),
            access: Access::Stored(saved.security),
            code: Arc::new(Mutex::new(saved.code)),
            registration: None,
        }
    }

    async fn start(&mut self, hub: &StatusHub, startup: Startup) {
        if !self.endpoint.enabled() {
            return;
        }
        debug_assert!(self.registration.is_none());
        let gate = match &mut self.access {
            Access::Open(gate) => gate.clone(),
            Access::Stored(saved) => {
                let status = hub.clone();
                let server = self.endpoint.namespace().to_owned();
                let saved = std::mem::take(saved);
                let gate =
                    tokio::task::spawn_blocking(move || DesktopGate::load(status, server, saved))
                        .await
                        .expect("load host identity");
                self.access = Access::Open(gate.clone());
                gate
            }
        };
        gate.publish();
        let (commands, rx) = mpsc::unbounded_channel();
        let (lifetime, drained) = oneshot::channel();
        let events = Arc::new(Events {
            hub: hub.clone(),
            gate: gate.clone(),
            code: self.code.clone(),
            lifetime: Arc::new(lifetime),
        });
        let (link, keep, reclaim) = match &self.endpoint {
            Endpoint::Relay(relay) => (
                config::relay_link(&relay.choice),
                config::persistent(),
                *self.code.lock().unwrap(),
            ),
            Endpoint::Lan(settings) => {
                let (name, os) = crate::sysinfo::host_identity();
                (
                    Arc::new(airhand_link::LinkConfig::lan(settings.port, name, os)),
                    false,
                    None,
                )
            }
        };
        let task = OwnedTask(tokio::spawn(airhand_link::host::run(
            link,
            keep,
            reclaim,
            events.clone(),
            move |inc| {
                let events = events.clone();
                async move {
                    // The wire ID belongs to this connection only. Every
                    // desktop resource, including USB and display leases,
                    // gets a unique process-local ID instead.
                    let local = LocalSession::new(events);
                    let gate = local.events.gate.clone();
                    match startup {
                        Startup::Desktop => {
                            let _ = session::run(inc, gate, local.id).await;
                        }
                        #[cfg(test)]
                        Startup::Registration => {
                            crate::e2e::handshake_only(inc, gate, local.id).await
                        }
                    }
                }
            },
            rx,
        )));
        self.registration = Some(Registration {
            gate,
            task,
            retry: None,
            commands,
            drained,
        });
    }

    async fn stop(&mut self, hub: &StatusHub) {
        let Some(mut registration) = self.registration.take() else {
            return;
        };
        let server = self.endpoint.namespace();
        // A deliberate stop isn't a network failure. Let active sessions
        // release privacy/input leases instead of waiting for a reconnect.
        let graceful = matches!(self.endpoint, Endpoint::Lan(_)) || hub.borrow().ready(server);
        if graceful && registration.commands.send(HostCmd::Stop).is_ok() {
            let _ =
                tokio::time::timeout(std::time::Duration::from_secs(1), &mut registration.task.0)
                    .await;
        }
        registration.task.abort();
        // Cancelling the link aborts its JoinSet, but its child sessions and
        // blocking saves can still be running. Drain them before reusing an
        // address, especially if the new record has a different identity.
        let _ = registration.drained.await;
        if let Some(retry) = registration.retry {
            let _ = retry.await;
        }
        if registration.gate.needs_save() {
            let gate = registration.gate;
            let _ = tokio::task::spawn_blocking(move || gate.retry_save()).await;
        }
        terminal::host().kill_relay(server);
        hub.send_modify(|s| {
            s.host.controllers.retain(|c| c.relay != server);
            s.host.terminals.retain(|t| t.relay != server);
            if let Endpoint::Lan(settings) = self.endpoint {
                s.host.lan = LanStatus::new(settings);
            } else if let Some(r) = s
                .host
                .relays
                .iter_mut()
                .find(|r| r.relay.choice.server == server)
            {
                *r = RelayStatus::new(r.relay.clone());
            }
        });
    }

    fn disconnect(&self) {
        if let Some(reg) = &self.registration {
            // Even if offline, detached shells must end immediately.
            terminal::host().kill_relay(self.endpoint.namespace());
            let _ = reg.commands.send(HostCmd::KickAll);
        }
    }

    async fn action(&self, action: RelayAction) {
        let Some(reg) = &self.registration else {
            return;
        };
        match action {
            RelayAction::Disconnect => self.disconnect(),
            RelayAction::NewCode => {
                if matches!(self.endpoint, Endpoint::Relay(_)) {
                    let _ = reg.commands.send(HostCmd::NewCode);
                }
            }
            RelayAction::NewPairing | RelayAction::ForgetPaired => {
                let gate = reg.gate.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    if action == RelayAction::NewPairing {
                        gate.new_pairing_code();
                    } else {
                        gate.forget_paired();
                    }
                })
                .await;
            }
        }
    }
}

async fn run(
    hub: StatusHub,
    saved: SavedHosts,
    mut commands: mpsc::UnboundedReceiver<Command>,
    startup: Startup,
) {
    if startup == Startup::Desktop {
        let _ = tokio::task::spawn_blocking(virtual_display::recover).await;
    }
    let terms = terminal::host();
    let mut changes = terms.subscribe();
    let mut lan = Slot {
        endpoint: Endpoint::Lan(saved.lan),
        access: Access::Stored(saved.lan_security),
        code: Default::default(),
        registration: None,
    };
    lan.start(&hub, startup).await;
    let mut slots = HashMap::new();
    for record in saved.relays {
        let mut slot = Slot::new(record);
        slot.start(&hub, startup).await;
        slots.insert(slot.endpoint.namespace().to_owned(), slot);
    }
    let mut hosting = None;
    #[cfg(windows)]
    let mut firewall = crate::winsvc::firewall::Manager::default();
    let mut retry = tokio::time::interval(std::time::Duration::from_secs(5));
    retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let active = startup == Startup::Desktop
            && (lan.registration.is_some() || slots.values().any(|s| s.registration.is_some()));
        if active != hosting.is_some() {
            hosting = active.then(power::hosting);
        }
        tokio::select! {
            _ = retry.tick() => {
                for slot in slots.values_mut().chain(std::iter::once(&mut lan)) {
                    if let Some(reg) = &mut slot.registration
                        && reg.gate.needs_save()
                        && reg.retry.as_ref().is_none_or(|task| task.is_finished())
                    {
                        // Do not block other registrations or queue duplicate retries.
                        let gate = reg.gate.clone();
                        reg.retry = Some(tokio::task::spawn_blocking(move || gate.retry_save()));
                    }
                }
            }
            Ok(()) = changes.changed() => {
                let list = terms.list();
                hub.send_if_modified(|s| {
                    if s.host.terminals == list {
                        return false;
                    }
                    s.host.terminals = list;
                    true
                });
            }
            command = commands.recv() => match command {
                None => break,
                Some(Command::KickAll) => {
                    lan.disconnect();
                    for slot in slots.values() {
                        slot.disconnect();
                    }
                }
                Some(Command::Relay { server, action }) => {
                    if server == NAMESPACE {
                        lan.action(action).await;
                    } else if let Some(slot) = slots.get(&server) {
                        slot.action(action).await;
                    }
                }
                Some(Command::ChangeLan(change, reply)) => {
                    if !reply.is_closed() {
                        let result = change_lan(&hub, &mut lan, change, startup).await;
                        // Serialize rule removal with stopping or moving the
                        // listener. A firewall error must not undo a stop.
                        #[cfg(windows)]
                        if result.is_ok() {
                            let _ = firewall.refresh(&hub, None).await;
                        }
                        let _ = reply.send(result);
                    }
                }
                #[cfg(windows)]
                Some(Command::LanFirewall(change, reply)) => {
                    if !reply.is_closed() {
                        let _ = reply.send(firewall.refresh(&hub, change).await);
                    }
                }
                Some(Command::Change(change, reply)) => {
                    if !reply.is_closed() {
                        let _ = reply.send(change_relay(&hub, &mut slots, change, startup).await);
                    }
                }
                #[cfg(test)]
                Some(Command::Snapshot(server, reply)) => {
                    if let Some(slot) = slots.get(&server) {
                        let _ = reply.send(SavedRelay {
                            relay: slot.endpoint.relay().unwrap().clone(),
                            code: *slot.code.lock().unwrap(),
                            security: match &slot.access {
                                Access::Open(gate) => gate.security(),
                                Access::Stored(saved) => saved.clone(),
                            },
                        });
                    }
                }
            }
        }
    }
}

async fn change_lan(
    hub: &StatusHub,
    slot: &mut Slot,
    change: LanChange,
    startup: Startup,
) -> Result<()> {
    change.validate()?;
    ensure!(
        matches!(slot.endpoint, Endpoint::Lan(settings) if settings == change.expected),
        "LAN settings changed; refresh before saving"
    );
    if change.expected == change.replacement {
        return Ok(());
    }
    // Drain before disabling the credential store, including any pending
    // pairing failure. Never replace the gate on a port change or pause.
    slot.stop(hub).await;
    let saved = tokio::task::spawn_blocking(move || config::apply_lan_change(change))
        .await
        .context("host storage task stopped")
        .and_then(|result| result);
    if saved.is_ok() {
        slot.endpoint = Endpoint::Lan(change.replacement);
        hub.send_modify(|s| s.host.lan = LanStatus::new(change.replacement));
    }
    slot.start(hub, startup).await;
    saved
}

async fn change_relay(
    hub: &StatusHub,
    slots: &mut HashMap<String, Slot>,
    change: RelayChange,
    startup: Startup,
) -> Result<()> {
    change.validate()?;
    let server = change.server.clone();
    ensure!(
        slots.get(&server).and_then(|s| s.endpoint.relay()) == change.expected.as_ref(),
        "host relay settings changed; refresh before saving"
    );
    if change.expected == change.replacement {
        return Ok(());
    }
    // The installation profile, not an unprivileged UI snapshot, is
    // authoritative. Never interrupt an unrelated registration.
    if let Some(slot) = slots.get_mut(&server) {
        slot.stop(hub).await;
    }
    let replacement = change.replacement.clone();
    let saved = tokio::task::spawn_blocking(move || config::apply_relay_change(&change))
        .await
        .context("host storage task stopped")
        .and_then(|result| result);
    if let Err(e) = saved {
        if let Some(slot) = slots.get_mut(&server) {
            slot.start(hub, startup).await;
        }
        return Err(e);
    }
    let Some(relay) = replacement else {
        slots.remove(&server);
        hub.send_modify(|s| s.host.relays.retain(|r| r.relay.choice.server != server));
        return Ok(());
    };
    let mut slot = match slots.remove(&server) {
        Some(mut slot) => {
            slot.endpoint = Endpoint::Relay(relay.clone());
            slot
        }
        None => Slot::new(SavedRelay {
            relay: relay.clone(),
            code: None,
            security: Default::default(),
        }),
    };
    hub.send_modify(|s| {
        let next = RelayStatus::new(relay);
        if let Some(old) = s
            .host
            .relays
            .iter_mut()
            .find(|r| r.relay.choice.server == server)
        {
            *old = next;
        } else {
            s.host.relays.push(next);
        }
    });
    slot.start(hub, startup).await;
    slots.insert(server, slot);
    Ok(())
}

struct Events {
    hub: StatusHub,
    gate: Arc<DesktopGate>,
    code: Arc<Mutex<Option<Reclaim>>>,
    // The last drop closes the receiver in Registration::drained.
    lifetime: Arc<oneshot::Sender<()>>,
}

impl Events {
    fn update(&self, edit: impl FnOnce(&mut RelayStatus)) {
        self.hub.send_modify(|s| {
            if let Some(r) = s
                .host
                .relays
                .iter_mut()
                .find(|r| r.relay.choice.server == self.gate.server())
            {
                edit(r);
            }
        });
    }

    async fn save(&self, code: Option<Reclaim>) {
        let server = self.gate.server().to_owned();
        let lifetime = self.lifetime.clone();
        let result = tokio::task::spawn_blocking(move || {
            let _guard = lifetime;
            config::save_code(&server, code)
        })
        .await;
        if let Ok(Err(e)) = result {
            warn!("can't save the control code: {e:#}");
        }
    }
}

impl HostEvents for Events {
    fn server(&self, state: ServerState) {
        if self.gate.server() == NAMESPACE {
            self.hub.send_modify(|s| {
                if state != ServerState::Connected {
                    s.host.lan.addresses.clear();
                }
                s.host.lan.server = state;
            });
            return;
        }
        self.update(|r| r.server = state);
    }

    fn lan_addresses(&self, addresses: Vec<std::net::SocketAddr>) {
        if self.gate.server() == NAMESPACE {
            self.hub.send_modify(|s| s.host.lan.addresses = addresses);
        }
    }

    async fn registered(&self, code: Reclaim, changed: bool) {
        *self.code.lock().unwrap() = Some(code);
        if changed {
            self.save(Some(code)).await;
        }
        self.update(|r| r.code = Some(code.code));
    }

    async fn released(&self) {
        *self.code.lock().unwrap() = None;
        self.save(None).await;
    }

    fn ended(&self, _wire_id: u64) {
        // LocalSession owns removal, even when a session was aborted.
    }

    fn offline(&self) {
        let server = self.gate.server();
        self.hub.send_modify(|s| {
            if server == NAMESPACE {
                s.host.lan.server = ServerState::Connecting;
                s.host.lan.addresses.clear();
            } else if let Some(r) = s
                .host
                .relays
                .iter_mut()
                .find(|r| r.relay.choice.server == server)
            {
                r.code = None;
                r.server = ServerState::Connecting;
            }
            s.host.controllers.retain(|c| c.relay != server);
        });
    }

    fn kicked(&self, cmd: HostCmd) {
        terminal::host().kill_relay(self.gate.server());
        if cmd == HostCmd::NewCode {
            self.gate.reset();
        }
    }
}

struct LocalSession {
    events: Arc<Events>,
    id: u64,
}

impl LocalSession {
    fn new(events: Arc<Events>) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            events,
            id: NEXT.fetch_add(1, Ordering::Relaxed),
        }
    }
}

impl Drop for LocalSession {
    fn drop(&mut self) {
        self.events
            .hub
            .send_modify(|s| s.host.controllers.retain(|c| c.session_id != self.id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use airhand_link::host::{Admission, Admitted, Gate};
    use airhand_proto::handshake::SessionMode;

    fn relay(server: &str, enabled: bool) -> HostRelay {
        HostRelay {
            choice: config::ServerChoice::new(server, "").unwrap(),
            enabled,
        }
    }

    fn events(hub: &StatusHub, server: &str) -> Arc<Events> {
        hub.send_modify(|s| s.host.relays.push(RelayStatus::new(relay(server, true))));
        Arc::new(Events {
            hub: hub.clone(),
            gate: DesktopGate::load(hub.clone(), server.to_owned(), Default::default()),
            code: Default::default(),
            lifetime: Arc::new(oneshot::channel().0),
        })
    }

    #[tokio::test]
    async fn same_code_and_same_controller_on_two_registrations_are_independent() {
        let hub = crate::status::new_hub();
        let home = events(&hub, "home:1");
        let work = events(&hub, "work:1");
        let a = Reclaim {
            code: 123456,
            secret: [1; 16],
        };
        let b = Reclaim {
            secret: [2; 16],
            ..a
        };
        home.registered(a, true).await;
        work.registered(b, true).await;
        home.server(ServerState::Connected);
        work.server(ServerState::Connected);
        let peer = Admitted {
            key: [8; 32],
            name: "same controller".into(),
            os: String::new(),
            safety: String::new(),
            admission: Admission::Paired,
            settings: Default::default(),
            audio: false,
            view: Vec::new(),
            privacy: false,
            mode: SessionMode::Desktop,
        };
        let session_a = LocalSession::new(home.clone());
        let session_b = LocalSession::new(work.clone());
        assert_ne!(session_a.id, session_b.id);
        for session in [&session_a, &session_b] {
            let gate = &session.events.gate;
            assert!(gate.begin_pairing().unwrap().complete(peer.key, &peer.name));
            gate.admitted(session.id, std::net::Ipv4Addr::LOCALHOST.into(), &peer);
        }
        work.gate.mode_changed(session_b.id, true);
        assert!(!hub.borrow().host.controllers[0].view_only);
        assert!(hub.borrow().host.controllers[1].view_only);

        let rekeyed = Reclaim {
            secret: [3; 16],
            ..b
        };
        work.registered(rekeyed, true).await;
        assert_eq!(*work.code.lock().unwrap(), Some(rekeyed));
        work.kicked(HostCmd::NewCode);
        work.released().await;
        work.offline();
        drop(session_b);
        assert!(home.gate.is_known(&peer.key));
        assert!(!work.gate.is_known(&peer.key));
        assert_eq!(*home.code.lock().unwrap(), Some(a));
        assert!(work.code.lock().unwrap().is_none());
        assert_eq!(hub.borrow().control_code("home:1"), Some(a.code));
        assert_eq!(hub.borrow().control_code("work:1"), None);
        assert_eq!(hub.borrow().host.controllers.len(), 1);
        assert_eq!(hub.borrow().host.controllers[0].session_id, session_a.id);
        drop(session_a);
        assert!(hub.borrow().host.controllers.is_empty());
    }

    #[tokio::test]
    async fn lan_gate_is_independent_of_relay_pairings_and_failure_budget() {
        let hub = crate::status::new_hub();
        let relay = events(&hub, "lan:4433");
        hub.send_modify(|s| s.host.lan.settings.enabled = true);
        let lan = Events {
            hub: hub.clone(),
            gate: DesktopGate::load(hub.clone(), NAMESPACE.into(), Default::default()),
            code: Default::default(),
            lifetime: Arc::new(oneshot::channel().0),
        };
        lan.server(ServerState::Connected);
        lan.lan_addresses(vec!["192.168.1.2:4434".parse().unwrap()]);
        assert_ne!(lan.gate.public_key(), relay.gate.public_key());
        assert_eq!(hub.borrow().control_code(NAMESPACE), None);
        assert!(hub.borrow().pairing_code(NAMESPACE).is_some());
        let key = [77; 32];
        assert!(relay.gate.begin_pairing().unwrap().complete(key, "PC"));
        assert!(!lan.gate.is_known(&key));
        for _ in 0..airhand_link::host::pairing::MAX_FAILURES {
            drop(lan.gate.begin_pairing().unwrap());
        }
        assert!(hub.borrow().host.lan.pairing_locked);
        assert!(hub.borrow().pairing_code(NAMESPACE).is_none());
        assert!(!hub.borrow().host.relays[0].pairing_locked);
        lan.gate.new_pairing_code();
        assert!(lan.gate.begin_pairing().unwrap().complete(key, "PC"));
        assert_eq!(hub.borrow().host.lan.paired, 1);
        lan.gate.forget_paired();
        assert!(!lan.gate.is_known(&key));
        assert!(relay.gate.is_known(&key));
        lan.offline();
        assert!(hub.borrow().host.lan.addresses.is_empty());
        assert!(hub.borrow().pairing_code(NAMESPACE).is_none());
    }

    #[tokio::test]
    async fn lan_settings_do_not_accept_stale_or_invalid_changes() {
        let hub = crate::status::new_hub();
        let host = HostService::registration(hub.clone(), vec![]);
        let off = LanSettings::default();
        assert_eq!(hub.borrow().host.lan.settings, off);
        let replacement = LanSettings { port: 5599, ..off };
        let edit = LanChange {
            expected: off,
            replacement,
        };
        host.change_lan(edit).await.unwrap();
        assert!(host.change_lan(edit).await.is_err());
        let invalid = LanChange {
            expected: replacement,
            replacement: LanSettings {
                enabled: true,
                port: 0,
            },
        };
        assert!(host.change_lan(invalid).await.is_err());
        assert_eq!(hub.borrow().host.lan.settings, replacement);
        assert!(hub.borrow().host.lan.pairing.is_none());
        assert!(hub.borrow().host.relays.is_empty());
        let collision = RelayChange {
            server: NAMESPACE.into(),
            expected: None,
            replacement: None,
        };
        assert!(host.change_relay(collision).await.is_err());
    }

    #[tokio::test]
    async fn disabled_entries_neither_register_nor_generate_credentials_and_cannot_be_retargeted() {
        let hub = crate::status::new_hub();
        let home = relay("home:1", false);
        let host = HostService::registration(
            hub.clone(),
            vec![SavedRelay {
                relay: home.clone(),
                code: None,
                security: Default::default(),
            }],
        );
        let saved = host.snapshot("home:1").await;
        assert!(saved.code.is_none() && saved.security.key.is_none());
        assert!(saved.security.pairing.code.is_empty());
        assert!(!hub.borrow().online());
        let mut change = RelayChange {
            server: "home:1".into(),
            expected: Some(home),
            replacement: Some(relay("work:1", true)),
        };
        assert!(host.change_relay(change.clone()).await.is_err());
        assert_eq!(hub.borrow().host.relays.len(), 1);
        change.replacement = None;
        host.change_relay(change).await.unwrap();
        assert!(hub.borrow().host.relays.is_empty());
    }
}
