//! Explicit, portable JSON backups. Not an alternate encoding of State or
//! Device: only the fields below may cross the profile's trust boundary.

use std::fs;
use std::path::{Component, Path};

use airhand_proto::session::{Codec, QualitySettings, VirtualDisplaySettings, VirtualMonitor};
use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::devices::{ConnectionPreferences, MAX_DEVICES, ViewStyle};
use crate::{Device, Profile, storage, validate_saved_devices};

#[cfg(windows)]
mod windows;

const VERSION: u8 = 1;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Backup {
    version: u8,
    devices: Vec<Record>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Record {
    server: String,
    code: String,
    alias: Option<String>,
    name: String,
    os: String,
    last_used: i64,
    quality: Option<Quality>,
    mouse: Option<String>,
    swap_ctrl_command: bool,
    auto_privacy: bool,
    auto_host_mute: bool,
    view_style: Option<ViewStyle>,
    virtual_display: Option<VirtualDisplaySettings>,
    virtual_layout: Vec<VirtualMonitor>,
    connection: ConnectionPreferences,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Quality {
    fps: u8,
    bitrate_kbps: u32,
    max_short: u16,
    adaptive: bool,
    codec: Codec,
}

impl From<&Device> for Record {
    fn from(d: &Device) -> Self {
        Self {
            server: d.server.clone(),
            code: d.code.clone(),
            alias: d.alias.clone(),
            name: d.name.clone(),
            os: d.os.clone(),
            last_used: d.last_used,
            quality: d.quality.map(|q| Quality {
                fps: q.fps,
                bitrate_kbps: q.bitrate_kbps,
                max_short: q.max_short,
                adaptive: q.adaptive,
                codec: q.codec,
            }),
            mouse: d.mouse.clone(),
            swap_ctrl_command: d.swap_ctrl_command,
            auto_privacy: d.auto_privacy,
            auto_host_mute: d.auto_host_mute,
            view_style: d.view_style,
            virtual_display: d.virtual_display,
            virtual_layout: d.virtual_layout.clone(),
            connection: d.connection,
        }
    }
}

impl From<Record> for Device {
    fn from(d: Record) -> Self {
        Self {
            server: d.server,
            code: d.code,
            alias: d.alias,
            name: d.name,
            os: d.os,
            last_used: d.last_used,
            quality: d.quality.map(|q| QualitySettings {
                fps: q.fps,
                bitrate_kbps: q.bitrate_kbps,
                max_short: q.max_short,
                adaptive: q.adaptive,
                codec: q.codec,
                ..Default::default()
            }),
            mouse: d.mouse,
            swap_ctrl_command: d.swap_ctrl_command,
            auto_privacy: d.auto_privacy,
            auto_host_mute: d.auto_host_mute,
            view_style: d.view_style,
            virtual_display: d.virtual_display,
            virtual_layout: d.virtual_layout,
            connection: d.connection,
            // A portable device list must not opt this controller into sharing
            // its clipboard or taking over its system shortcuts.
            session: Default::default(),
            host_key: None,
            resume: None,
        }
    }
}

impl Backup {
    fn validate(&self) -> Result<()> {
        ensure!(self.version == VERSION, "unsupported device backup version");
        ensure!(
            self.devices.len() <= MAX_DEVICES,
            "too many devices in backup"
        );
        for d in &self.devices {
            ensure!(
                (0..=253_402_300_799_999).contains(&d.last_used)
                    && [&d.name, &d.os]
                        .into_iter()
                        .chain(&d.alias)
                        .all(|text| !text.chars().any(char::is_control)),
                "invalid device metadata"
            );
        }
        Ok(())
    }
}

fn check_path(path: &Path) -> Result<()> {
    ensure!(
        path.is_absolute()
            && !path.as_os_str().as_encoded_bytes().contains(&0)
            && path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json")),
        "choose an absolute .json backup path"
    );
    for component in path.components() {
        ensure!(
            !matches!(component, Component::ParentDir | Component::CurDir),
            "invalid backup path"
        );
        #[cfg(windows)]
        match component {
            Component::Prefix(p) => {
                use std::path::Prefix;
                ensure!(
                    matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)),
                    "choose a local backup path"
                );
            }
            Component::Normal(name) => {
                // A ".json" suffix does not make a DOS device or an NTFS
                // alternate stream a normal file. Reject both before any I/O.
                let name = name.to_string_lossy();
                let stem = name
                    .split('.')
                    .next()
                    .unwrap_or("")
                    .trim_end()
                    .to_ascii_uppercase();
                let port = stem
                    .strip_prefix("COM")
                    .or_else(|| stem.strip_prefix("LPT"));
                ensure!(
                    !name.contains([':', '/', '\\'])
                        && !name.ends_with([' ', '.'])
                        && !matches!(
                            stem.as_str(),
                            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
                        )
                        && !port
                            .is_some_and(|n| n.chars().count() == 1 && "0123456789¹²³".contains(n)),
                    "invalid backup filename"
                );
            }
            _ => {}
        }
    }
    let parent = path.parent().context("missing backup directory")?;
    for dir in parent.ancestors().collect::<Vec<_>>().into_iter().rev() {
        let meta = fs::symlink_metadata(dir)?;
        ensure!(
            meta.is_dir() && !airhand_paths::is_link(&meta),
            "invalid backup directory"
        );
    }
    Ok(())
}

impl Profile {
    /// Create a **plaintext** device list at a new absolute `.json` path.
    /// Warn users before exporting: it includes LAN and relay addresses,
    /// codes and names, but neither identity nor any trust/resume material.
    pub fn export_devices(&self, path: &Path) -> Result<usize> {
        check_path(path)?;
        ensure!(!storage::entry_exists(path)?, "choose a new backup file");
        let state = self.store.snapshot()?;
        ensure!(
            state.devices == self.devices,
            "another controller changed the saved devices; reload the profile"
        );
        let backup = Backup {
            version: VERSION,
            devices: state.devices.iter().map(Record::from).collect(),
        };
        backup.validate()?;
        let data = Zeroizing::new(serde_json::to_vec_pretty(&backup)?);
        ensure!(data.len() <= storage::MAX_BYTES, "device backup too large");
        #[cfg(windows)]
        windows::write_new(path, &data)?;
        #[cfg(not(windows))]
        airhand_paths::write_new(path, &data)?;
        Ok(backup.devices.len())
    }

    /// Validate a complete device backup, then add as many new targets as
    /// fit. Existing devices (including their host keys) always win. Newly
    /// added devices require the normal first connection and authentication.
    pub fn import_exported_devices(&mut self, path: &Path) -> Result<usize> {
        check_path(path)?;
        let data = storage::read_backup(path)?;
        // Decode the typed structure first (including duplicate-field checks).
        // Protocol preference types tolerate extra JSON fields; backups must
        // round-trip exactly, including nested objects, without ignoring any.
        // Never include parser diagnostics with raw codes in an error.
        let invalid = |_| anyhow!("invalid device backup");
        let backup: Backup = serde_json::from_slice(&data).map_err(invalid)?;
        backup.validate()?;
        ensure!(
            serde_json::from_slice::<serde_json::Value>(&data).map_err(invalid)?
                == serde_json::to_value(&backup)?,
            "unexpected or missing fields in device backup"
        );
        let incoming: Vec<_> = backup.devices.into_iter().map(Device::from).collect();
        validate_saved_devices(&incoming)?;
        let mut merged = self.devices.clone();
        let before = merged.len();
        merged.extend(
            incoming
                .into_iter()
                .filter(|d| !self.devices.iter().any(|old| old.same_target(d)))
                .take(MAX_DEVICES.saturating_sub(before)),
        );
        let added = merged.len() - before;
        if added != 0 {
            // Recheck the snapshot and host keys under the normal profile lock.
            self.save_devices(merged)?;
        }
        Ok(added)
    }
}
