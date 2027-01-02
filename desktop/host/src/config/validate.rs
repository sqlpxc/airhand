//! The installer's account cannot open the host's DPAPI records. Validate
//! the same public fields and table shapes everywhere, without opening keys
//! or echoing TOML diagnostics (which can include private values).
use std::collections::HashSet;

use airhand_profile::{MAX_RELAYS, timestamp};
use anyhow::{Context, Result, ensure};
use toml_edit::{DocumentMut, Item, Table};

use super::{HostRelay, trust};

pub(crate) fn checked_document(text: &str) -> Result<DocumentMut> {
    let doc = text
        .parse::<DocumentMut>()
        .map_err(|_| anyhow::anyhow!("invalid config.toml"))?;
    check_fields(&doc)?;
    Ok(doc)
}

pub(super) fn check_fields(doc: &DocumentMut) -> Result<()> {
    // Whitespace and comments alone are valid TOML, not a host profile.
    ensure!(!doc.is_empty(), "empty config.toml");
    #[cfg(windows)]
    ensure!(
        doc.contains_key("autostart"),
        "missing autostart in config.toml"
    );
    for name in [
        "autostart",
        "usb_keyboard_mouse",
        "privacy_mode",
        "privacy_on_start",
        "privacy_saver",
        "privacy_saver_usb",
        "lock_on_end",
        "remote_terminal",
        "remote_files",
        "host_view_only",
        "prevent_sleep",
        "pause_awdl",
        "check_updates",
    ] {
        if let Some(item) = doc.get(name) {
            ensure!(item.is_bool(), "{name} must be a boolean in config.toml");
        }
    }
    let string = |name: &str| {
        doc.get(name)
            .map(|item| {
                item.as_str()
                    .with_context(|| format!("invalid {name} in config.toml"))
            })
            .transpose()
    };
    for name in ["virtual_display_gpu", "terminal_shell", "vaapi_device"] {
        if let Some(value) = string(name)? {
            ensure!(!value.contains('\0'), "invalid {name} in config.toml");
        }
    }
    if let Some(channel) = string("update_channel")? {
        airhand_updater::Channel::from_code(channel)
            .context("invalid update_channel in config.toml")?;
    }
    if let Some(proxy) = string("update_proxy")? {
        airhand_updater::normalize_proxy(proxy).context("invalid update_proxy in config.toml")?;
    }
    // Never reinterpret shared or partially migrated secrets as a fresh host.
    // Unrelated extensions are preserved, not deserialized or rewritten.
    for name in [
        "server",
        "server_fp",
        "server_trust",
        "fingerprint",
        "tofu",
        "code",
        "host",
        "paired",
    ] {
        ensure!(
            !doc.contains_key(name),
            "unexpected top-level {name} in config.toml"
        );
    }
    super::LanSettings::read(doc)?;
    if let Some(lan) = doc.get("lan").and_then(Item::as_table) {
        check_records(lan)?;
    }
    let relays = doc.get("relays").context("missing relays in config.toml")?;
    if relays.as_array().is_some_and(|a| a.is_empty()) {
        return Ok(());
    }
    let relays = relays
        .as_array_of_tables()
        .context("expected [[relays]] or relays = []")?;
    ensure!(
        (1..=MAX_RELAYS).contains(&relays.len()),
        "invalid host relay count"
    );
    let mut seen = HashSet::new();
    for table in relays {
        let relay = HostRelay::read(table)?;
        ensure!(seen.insert(relay.choice.server), "duplicate host relay");
        ensure!(
            !table.contains_key("server_fp") && !table.contains_key("server_trust"),
            "invalid relay trust fields"
        );
        trust::tofu(table)?;
        check_records(table)?;
    }
    Ok(())
}

fn check_records(relay: &Table) -> Result<()> {
    let opaque = |v: &Item| v.as_str().is_some_and(|s| !s.trim().is_empty());
    if let Some(item) = relay.get("host") {
        let host = item.as_table().context("invalid host table")?;
        for field in ["key", "pairing"] {
            if let Some(value) = host.get(field) {
                ensure!(opaque(value), "invalid host.{field}");
            }
        }
        if let Some(value) = host.get("pairing_locked") {
            ensure!(value.is_bool(), "invalid host.pairing_locked");
            ensure!(
                value.as_bool() != Some(true) || host.contains_key("pairing"),
                "locked host pairing is missing its code"
            );
        }
    }
    if let Some(item) = relay.get("code") {
        let table = item.as_table().context("invalid code table")?;
        // An explicitly released code can still have extension fields.
        if table.contains_key("code") || table.contains_key("secret") {
            let code = table
                .get("code")
                .and_then(Item::as_integer)
                .and_then(|n| u32::try_from(n).ok())
                .context("invalid code.code")?;
            ensure!(
                (airhand_proto::CODE_MIN..=airhand_proto::CODE_MAX).contains(&code)
                    && table.get("secret").is_some_and(opaque),
                "invalid reserved code in config.toml"
            );
        }
    }
    if let Some(item) = relay.get("paired") {
        let paired = item
            .as_array_of_tables()
            .context("invalid paired records")?;
        ensure!(
            paired.len() <= airhand_link::host::pairing::MAX_PAIRED,
            "too many paired records"
        );
        let mut seen = HashSet::new();
        for peer in paired {
            let key = peer
                .get("key")
                .and_then(Item::as_str)
                .context("missing paired.key")?;
            let key = airhand_link::secure::unhex32(key).context("invalid paired.key")?;
            ensure!(seen.insert(key), "duplicate paired.key");
            if let Some(name) = peer.get("name") {
                ensure!(name.is_str(), "invalid paired.name");
            }
            if let Some(since) = peer.get("since") {
                since
                    .as_datetime()
                    .and_then(timestamp::to_unix_millis)
                    .context("invalid paired.since")?;
            }
            #[cfg(target_os = "linux")]
            super::wayland::check_grants(peer)?;
        }
    }
    Ok(())
}
