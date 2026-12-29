//! Per-user controller state shared by desktop windows, independent of the host.
//!
//! `profile.dat` lives in the per-user controller directory resolved by
//! [`airhand_paths::DesktopPaths`]. It contains
//! the controller identity, relay settings and trust history, and saved devices.
//! Windows seals the whole file with current-user DPAPI. Unix uses a private
//! directory (0700) and file (0600); the file contains plaintext credentials.
//! User-selected device backups can never supply an identity, relay settings
//! or certificates.

mod backup;
pub mod devices;
#[cfg(windows)]
pub mod dpapi;
mod relays;
mod session;
mod storage;
pub mod timestamp;
pub use relays::Relay;
pub use session::{MouseMode, SessionDefaults, SessionOverrides, ShortcutMode};

use std::env;
use std::path::PathBuf;
use std::sync::Arc;

use airhand_link::net::{format_fingerprint, parse_fingerprint};
use airhand_link::secure::Identity;
use airhand_link::{LinkConfig, lan};
use airhand_proto::handshake::RoutePolicy;
use anyhow::{Context, Result, anyhow, ensure};

pub use devices::{Device, ViewStyle};
use storage::{State, Store};

/// Maximum number of configured controller relays, including the initial seed.
pub const MAX_RELAYS: usize = 16;

/// One build-time relay for a fresh host and a fresh controller profile.
pub const DEFAULT_SERVER: &str = match option_env!("AIRHAND_SERVER") {
    Some(value) => value,
    None => "127.0.0.1:4433",
};
/// Empty means trust on first use; host and controller remember pins separately.
pub const DEFAULT_SERVER_FP: &str = match option_env!("AIRHAND_SERVER_FP") {
    Some(value) => value,
    None => "",
};

/// One per-user controller. Look up saved credentials by **both** server and code.
/// Persist edits through the methods below, not by mutating the snapshots.
/// Clones share the store (including observed trust and failed TOFU saves),
/// but keep their own snapshots and compare-and-swap revisions.
#[derive(Clone)]
pub struct Profile {
    /// Effective selection for this launch. Both fields are empty without a relay.
    pub server: String,
    pub fingerprint: String,
    /// Network policy for connections without a route override.
    pub route: RoutePolicy,
    pub session_defaults: SessionDefaults,
    /// All stored relays in display order, excluding launch-only overrides.
    pub relays: Vec<Relay>,
    pub devices: Vec<Device>,
    pub identity: Identity,
    store: Arc<Store>,
    relay_revision: u64,
    runtime_override: Option<LaunchRelay>,
}

#[derive(Default)]
struct LoadOptions<'a> {
    server_override: Option<&'a str>,
    fingerprint_override: Option<&'a str>,
}

/// Bind a launch-only pin to one address even if another console switches relays.
#[derive(Clone)]
struct LaunchRelay {
    server: String,
    fingerprint: Option<String>,
}

impl LoadOptions<'_> {
    fn resolve(self, selected: &str) -> Result<Option<LaunchRelay>> {
        if self.server_override.is_none() && self.fingerprint_override.is_none() {
            return Ok(None);
        }
        let server = match self.server_override {
            Some(server) => address(server)?,
            None => selected.to_owned(),
        };
        let fingerprint = self.fingerprint_override.map(pin).transpose()?;
        Ok((!server.is_empty()).then_some(LaunchRelay {
            server,
            fingerprint,
        }))
    }
}

fn selection<'a>(state: &'a State, launch: Option<&'a LaunchRelay>) -> (&'a str, &'a str) {
    let server = launch.map_or(&state.selected, |r| &r.server);
    let fingerprint = launch
        .and_then(|r| r.fingerprint.as_deref())
        .or_else(|| state.relay(server).map(|r| r.fingerprint.as_str()))
        .unwrap_or_default();
    (server, fingerprint)
}

fn controller_name() -> String {
    env::var("COMPUTERNAME")
        .or_else(|_| env::var("HOSTNAME"))
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .take(100)
        .collect()
}

/// LAN uses the same controller identity and display name, but no relay
/// selection, certificate, or first-use trust store.
pub fn lan_link() -> Arc<LinkConfig> {
    Arc::new(LinkConfig::lan(
        lan::DEFAULT_PORT,
        controller_name(),
        env::consts::OS,
    ))
}

impl Profile {
    /// Open the per-user controller profile using trusted application paths,
    /// never paths from the UI. Only an absent profile gets a new identity;
    /// invalid or unreadable data is never replaced.
    ///
    /// Runtime `AIRHAND_SERVER` / `AIRHAND_SERVER_FP` override saved settings for
    /// this launch only. Changing address doesn't transfer the previous relay's
    /// pin. A new profile starts with the compile-time values of those variables.
    /// If unset at build time, the default is `127.0.0.1:4433` with TOFU.
    pub fn load(paths: &airhand_paths::DesktopPaths) -> Result<Self> {
        ensure!(
            paths.controller.is_absolute(),
            "expected an absolute profile directory"
        );
        let get = |name| match env::var(name) {
            Ok(value) => Ok(Some(value)),
            Err(env::VarError::NotPresent) => Ok(None),
            Err(_) => Err(anyhow!("{name} is not valid Unicode")),
        };
        Self::open(
            paths.controller.clone(),
            LoadOptions {
                server_override: get("AIRHAND_SERVER")?.as_deref(),
                fingerprint_override: get("AIRHAND_SERVER_FP")?.as_deref(),
            },
        )
    }

    /// Open a temporary smoke-test profile without consulting user paths or
    /// runtime overrides. Pass a fresh, private directory.
    // Consumers' release-mode tests also need this constructor. The desktop
    // executable separately gates its test-profile launch path.
    #[doc(hidden)]
    pub fn isolated(dir: PathBuf, server: &str) -> Result<Self> {
        Self::open(
            dir,
            LoadOptions {
                server_override: Some(server),
                fingerprint_override: Some(""),
            },
        )
    }

    fn open(dir: PathBuf, options: LoadOptions<'_>) -> Result<Self> {
        let (store, mut state) = Store::open(dir)?;
        let runtime_override = options.resolve(&state.selected)?;
        let (server, fingerprint) = selection(&state, runtime_override.as_ref());
        Ok(Self {
            server: server.to_owned(),
            fingerprint: fingerprint.to_owned(),
            route: state.route,
            session_defaults: state.session_defaults,
            relays: std::mem::take(&mut state.relays),
            devices: std::mem::take(&mut state.devices),
            identity: Identity::from_private(state.key),
            store: Arc::new(store),
            relay_revision: state.relay_revision,
            runtime_override,
        })
    }

    fn current(&self) -> Result<State> {
        let state = self.store.snapshot()?;
        ensure!(
            self.identity.private() == &state.key,
            "controller identity changed"
        );
        Ok(state)
    }

    /// Read only the route for an existing session. A forgotten or re-paired
    /// target cannot supply an override, even if it has the same control code.
    pub fn reconnect_route(&self, device: &Device, fallback: RoutePolicy) -> RoutePolicy {
        if device.is_lan() {
            return RoutePolicy::Auto;
        }
        let Ok(state) = self.current() else {
            return fallback;
        };
        state
            .devices
            .iter()
            .find(|d| {
                d.same_target(device) && d.host_key.is_some() && d.host_key == device.host_key
            })
            .and_then(|d| d.connection.route)
            .unwrap_or(state.route)
    }

    /// Reconcile another console's edits. Never switch a running controller's
    /// identity or accept a removed/replaced host key on a retained device.
    /// Launch-only relay overrides (including isolated smoke tests) stay local.
    pub fn refresh(&mut self) -> Result<bool> {
        let mut state = self.current()?;
        check_host_keys(&self.devices, &state.devices)?;
        let mut changed = self.devices != state.devices
            || self.route != state.route
            || self.session_defaults != state.session_defaults;
        changed |= self.refresh_relays(&mut state);
        self.route = state.route;
        self.session_defaults = state.session_defaults;
        self.devices = std::mem::take(&mut state.devices);
        Ok(changed)
    }

    fn refresh_relays(&mut self, state: &mut State) -> bool {
        let (server, fingerprint) = selection(state, self.runtime_override.as_ref());
        let changed =
            self.relays != state.relays || self.server != server || self.fingerprint != fingerprint;
        server.clone_into(&mut self.server);
        fingerprint.clone_into(&mut self.fingerprint);
        self.relays = std::mem::take(&mut state.relays);
        self.relay_revision = state.relay_revision;
        changed
    }

    /// The selected relay's remembered TOFU certificate. An explicit pin is
    /// displayed separately; clearing that pin does not forget the certificate.
    pub fn remembered(&self) -> Result<Option<String>> {
        if self.server.is_empty() || !pin(&self.fingerprint)?.is_empty() {
            return Ok(None);
        }
        Ok(self
            .store
            .expected(&self.server)?
            .as_ref()
            .map(format_fingerprint))
    }

    /// Produce a checked link for the currently selected relay. A configured pin
    /// takes priority over TOFU; otherwise the store remembers the first certificate.
    pub fn link(&self) -> Result<Arc<LinkConfig>> {
        ensure!(!self.server.is_empty(), "no relay selected");
        self.link_for(&self.server)
    }

    /// Connect to a configured relay or the active launch override without
    /// switching the user's selection. Never accept pins from a UI snapshot.
    pub fn link_for(&self, server: &str) -> Result<Arc<LinkConfig>> {
        let server = address(server)?;
        let state = self.current()?;
        state.check_relay_revision(self.relay_revision)?;
        let (active, fingerprint) = selection(&state, self.runtime_override.as_ref());
        ensure!(
            self.server == active && self.fingerprint == fingerprint,
            "invalid relay selection"
        );
        let fingerprint = if server == active {
            fingerprint
        } else {
            &state.relay(&server).context("unknown relay")?.fingerprint
        };
        let link = LinkConfig::new(server, fingerprint, controller_name(), env::consts::OS)?;
        if !link.pinned() {
            self.store.expected_in(&state, &link.server)?;
        }
        Ok(Arc::new(link.with_store(self.store.clone())))
    }

    /// Only compare and update the route, never unrelated preferences.
    pub fn set_default_route(&mut self, route: RoutePolicy) -> Result<()> {
        self.store.edit(|state| {
            ensure!(
                state.route == self.route,
                "another controller changed the default route; reload the profile"
            );
            state.route = route;
            Ok(())
        })?;
        self.route = route;
        Ok(())
    }

    /// Apply a single change to the latest snapshot on the profile writer.
    pub fn set_session_defaults(&mut self, defaults: SessionDefaults) -> Result<()> {
        self.store.edit(|state| {
            ensure!(
                self.session_defaults == state.session_defaults,
                "another controller changed the session defaults; reload the profile"
            );
            state.session_defaults = defaults;
            Ok(())
        })?;
        self.session_defaults = defaults;
        Ok(())
    }

    /// Replace the list atomically; retain the newest 50 distinct (server, code)
    /// pairs. A saved host key cannot be silently cleared or changed by an edit.
    /// To forget a host, explicitly remove its record first. New records without
    /// credentials may omit `server` to select the current relay.
    pub fn save_devices(&mut self, mut devices: Vec<Device>) -> Result<()> {
        ensure!(
            devices.len() <= devices::MAX_DEVICE_RECORDS,
            "too many devices"
        );
        for d in devices.iter_mut().filter(|d| d.server.is_empty()) {
            ensure!(
                d.host_key.is_none() && d.resume.is_none(),
                "saved credentials require an explicit relay address"
            );
            d.server.clone_from(&self.server);
        }
        self.devices = self.revise_devices(|current| {
            ensure!(
                current == self.devices,
                "another controller changed the saved devices; reload the profile"
            );
            Ok(devices)
        })?;
        Ok(())
    }

    /// Merge a delayed session result into the latest records, under one
    /// profile lock. Do not advance the revision of unrelated relay settings:
    /// an open settings editor must still detect another console's changes.
    pub fn update_devices(&mut self, edit: impl FnOnce(&[Device]) -> Vec<Device>) -> Result<()> {
        self.devices = self.revise_devices(|current| Ok(edit(current)))?;
        Ok(())
    }

    fn revise_devices(
        &self,
        edit: impl FnOnce(&[Device]) -> Result<Vec<Device>>,
    ) -> Result<Vec<Device>> {
        self.store.edit(|state| {
            check_host_keys(&self.devices, &state.devices)?;
            let devices = devices::checked(edit(&state.devices)?)?;
            check_host_keys(&state.devices, &devices)?;
            state.devices.clone_from(&devices);
            Ok(devices)
        })
    }
}

fn check_host_keys(old: &[Device], new: &[Device]) -> Result<()> {
    for d in new {
        if let Some(previous) = old.iter().find(|old| old.same_target(d)) {
            ensure!(
                previous.host_key.is_none() || d.host_key == previous.host_key,
                "cannot replace the saved host key"
            );
        }
    }
    Ok(())
}

/// A stored profile or explicit backup must not need lossy repair. Unlike a
/// UI save, don't clip text, discard preferences or merge duplicate targets.
fn validate_saved_devices(list: &[Device]) -> Result<()> {
    ensure!(list.len() <= devices::MAX_DEVICES, "too many saved devices");
    let checked = devices::checked(list.to_vec())?;
    ensure!(
        checked.len() == list.len() && checked.iter().all(|d| list.contains(d)),
        "invalid or duplicate saved device"
    );
    Ok(())
}

/// Canonical explicit relay pin, or an empty string for trust on first use.
fn pin(text: &str) -> Result<String> {
    ensure!(text.len() <= 512, "relay fingerprint is too long");
    match parse_fingerprint(text)? {
        Some(fp) => Ok(format_fingerprint(&fp)),
        None if text.trim().is_empty() => Ok(String::new()),
        None => Err(anyhow!("invalid relay fingerprint")),
    }
}

pub use airhand_link::net::relay_address as address;

#[cfg(test)]
mod tests;
