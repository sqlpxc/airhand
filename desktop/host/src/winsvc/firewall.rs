//! A single, explicitly approved Windows Firewall exception. Only the
//! installed host agent writes it, serialized with LAN settings changes.
//! A Windows profile ("Public") is NOT a network identity: two unrelated
//! Wi-Fi networks can even give us the same local address and prefix.
mod windows;

use std::net::{IpAddr, SocketAddr};

use airhand_link::lan::is_cgnat;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};
use tracing::warn;

use crate::runtime::Command;
use crate::status::StatusHub;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Profile {
    Public,
    Private,
    Domain,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Policy {
    Enabled,
    Disabled,
    Restricted,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Network {
    // NLM network, connection and adapter GUIDs. Never use the display
    // name, IP address or firewall category alone to carry consent over.
    identity: String,
    pub name: String,
    pub interface: String,
    pub ip: IpAddr,
    pub subnet: String,
    pub profile: Profile,
    pub policy: Policy,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub networks: Vec<Network>,
    pub allowed: Option<SocketAddr>,
    pub failed: bool,
}

impl Status {
    pub fn network(&self, ip: IpAddr) -> Option<&Network> {
        self.networks.iter().find(|n| n.ip == ip)
    }
}

/// The tray returns what the user saw, not a rule or command line. The
/// agent uses a fresh OS snapshot and its own executable and listener.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    pub expected: Network,
    pub port: u16,
    pub allow: bool,
}

trait Rules {
    fn networks(&self) -> Result<Vec<Network>>;
    fn remove(&mut self) -> Result<()>;
    fn install(&mut self, network: &Network, port: u16) -> Result<()>;
    fn present(&self, network: &Network, port: u16) -> Result<bool>;
}

pub const CGNAT_SCOPE: &str = "100.64.0.0/10";

// Keep the entire remote prefix within one allowed range. Never substitute
// LocalSubnet (which includes other NICs), a wildcard or a guessed /24.
fn subnet(ip: IpAddr, prefix: u8) -> Option<String> {
    let base = match ip {
        IpAddr::V4(ip) if ip.is_private() || is_cgnat(ip) => {
            let min = match ip.octets()[0] {
                10 => 8,
                // A mesh VPN's /32 describes only this host, not its peers.
                // Offer the full shared range for explicit approval on this NIC.
                100 if prefix == 32 => return Some(CGNAT_SCOPE.into()),
                100 => 10,
                172 => 12,
                _ => 16,
            };
            if !(min..32).contains(&prefix) {
                return None;
            }
            IpAddr::V4((ip.to_bits() & (u32::MAX << (32 - prefix))).into())
        }
        IpAddr::V6(ip) if ip.is_unique_local() && (7..128).contains(&prefix) => {
            IpAddr::V6((ip.to_bits() & (u128::MAX << (128 - prefix))).into())
        }
        _ => return None,
    };
    Some(format!("{base}/{prefix}"))
}

/// Approval is in memory, not a preference to open future networks.
/// Keep it across a port edit only while the same network is still up.
#[derive(Default)]
pub(crate) struct Manager {
    approved: Option<Network>,
    installed: Option<SocketAddr>,
    retry_cleanup: bool,
}

impl Manager {
    fn reconcile(
        &mut self,
        networks: &[Network],
        bound: &[SocketAddr],
        change: Option<&Change>,
    ) -> bool {
        if self.approved.as_ref().is_some_and(|n| {
            !networks.contains(n) || (!bound.is_empty() && !bound.iter().any(|a| a.ip() == n.ip))
        }) {
            self.approved = None;
            // Don't transfer an installed exception to a different network
            // with an identical socket address, even on a concurrent edit.
            return change.is_none();
        }
        let Some(change) = change else { return true };
        if !change.allow {
            if self.approved.as_ref() != Some(&change.expected)
                || self.installed != Some(SocketAddr::new(change.expected.ip, change.port))
            {
                return false;
            }
            self.approved = None;
            return true;
        }
        let Some(current) = networks.iter().find(|n| **n == change.expected) else {
            return false;
        };
        if current.policy != Policy::Enabled
            || self.approved.is_some()
            || !bound.contains(&SocketAddr::new(current.ip, change.port))
        {
            return false;
        }
        self.approved = Some(current.clone());
        true
    }

    fn sync(
        &mut self,
        rules: &mut impl Rules,
        enabled: bool,
        bound: &[SocketAddr],
        change: Option<&Change>,
        status: &mut Status,
    ) -> Result<bool> {
        if enabled {
            status.networks = rules.networks()?;
        }
        let accepted = self.reconcile(&status.networks, bound, change);
        let target = self
            .approved
            .as_ref()
            .and_then(|n| bound.iter().find(|a| a.ip() == n.ip).copied());
        if self.installed != target || self.retry_cleanup {
            rules.remove()?;
            self.retry_cleanup = false;
            self.installed = None;
            if let (Some(network), Some(addr)) = (&self.approved, target) {
                rules.install(network, addr.port())?;
                self.installed = Some(addr);
            }
        } else if let (Some(network), Some(addr)) = (&self.approved, target)
            && !rules.present(network, addr.port())?
        {
            // Respect an administrator deleting or disabling the exception.
            self.approved = None;
            self.installed = None;
            rules.remove()?;
        }
        status.allowed = self.installed;
        Ok(accepted)
    }

    fn update(
        &mut self,
        rules: &mut impl Rules,
        enabled: bool,
        bound: &[SocketAddr],
        change: Option<&Change>,
    ) -> (Option<Status>, Result<bool>) {
        let mut status = Status::default();
        let result = self.sync(rules, enabled, bound, change, &mut status);
        if let Err(e) = &result {
            // A lookup failure must not leave an old network trusted.
            warn!("LAN firewall: {e:#}");
            self.approved = None;
            self.installed = None;
            self.retry_cleanup = rules.remove().is_err();
            status.failed = true;
        }
        ((enabled || status.failed).then_some(status), result)
    }

    pub(crate) async fn refresh(&mut self, hub: &StatusHub, change: Option<Change>) -> Result<()> {
        if !super::is_agent() {
            ensure!(
                change.is_none(),
                "only the installed service manages LAN rules"
            );
            return Ok(());
        }
        let (enabled, bound) = {
            let st = hub.borrow();
            let lan = &st.host.lan;
            if !lan.settings.enabled && st.host.lan_firewall.is_none() && change.is_none() {
                return Ok(());
            }
            (lan.settings.enabled, lan.addresses.clone())
        };
        let mut manager = std::mem::take(self);
        let (next, status, result) = tokio::task::spawn_blocking(move || {
            let (status, result) =
                manager.update(&mut windows::Firewall, enabled, &bound, change.as_ref());
            (manager, status, result)
        })
        .await
        .context("LAN firewall worker stopped")?;
        *self = next;
        hub.send_if_modified(|s| {
            if s.host.lan_firewall == status {
                return false;
            }
            s.host.lan_firewall = status;
            true
        });
        ensure!(result?, "LAN network or listener changed");
        Ok(())
    }
}

pub(super) fn cleanup() {
    if let Err(e) = windows::Firewall.remove() {
        warn!("cannot clean up Airhand LAN firewall rule: {e:#}");
    }
}

/// Refresh on a listener rebind *and* network changes that keep the same
/// address. Also poll for policy edits and missed notifications. Coalesce
/// bursts: never queue more than one refresh behind a host operation.
pub(super) async fn monitor(hub: StatusHub, commands: mpsc::UnboundedSender<Command>) {
    let changed = std::sync::Arc::new(tokio::sync::Notify::new());
    let _subscription = windows::subscribe(changed.clone());
    let mut updates = hub.subscribe();
    let mut bound = Vec::new();
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(5));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = changed.notified() => {}
            _ = tick.tick() => {}
            update = updates.changed() => {
                if update.is_err() { break }
                let state = updates.borrow_and_update();
                if bound == state.host.lan.addresses {
                    continue;
                }
                bound.clone_from(&state.host.lan.addresses);
            }
        }
        {
            let st = hub.borrow();
            if !st.host.lan.settings.enabled && st.host.lan_firewall.is_none() {
                continue;
            }
        }
        let (tx, rx) = oneshot::channel();
        if commands.send(Command::LanFirewall(None, tx)).is_err() || rx.await.is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests;
