use std::fs;

use airhand_link::net::{Trust, TrustStore};
use airhand_proto::session::QualitySettings;
use tempfile::TempDir;

use super::*;

mod backup;
mod relays;
mod shared;

fn open(dir: &TempDir) -> Profile {
    Profile::open(dir.path().join("controller"), LoadOptions::default()).unwrap()
}

fn device(code: &str) -> Device {
    Device {
        server: "relay:4433".into(),
        code: code.into(),
        host_key: Some("ab".repeat(32)),
        resume: Some([7; 16]),
        ..Default::default()
    }
}

fn tofu(profile: &Profile) -> Arc<dyn TrustStore> {
    let link = profile.link().unwrap();
    let Trust::FirstUse(store) = &link.trust else {
        panic!("expected first-use trust")
    };
    store.clone()
}

#[test]
fn smoke_profile_is_isolated_from_other_profiles() {
    let dir = TempDir::new().unwrap();
    let smoke = dir.path().join("smoke");
    let p = Profile::isolated(smoke.clone(), "127.0.0.1:55889").unwrap();
    assert_eq!(p.server, "127.0.0.1:55889");
    assert!(p.fingerprint.is_empty());
    assert!(smoke.join("profile.dat").is_file());
    tofu(&p).save(&p.server, [0xf1; 32]);
    let other = open(&dir);
    assert_ne!(other.identity.public(), p.identity.public());
    assert_ne!(other.store.expected(&p.server).unwrap(), Some([0xf1; 32]));
}

#[test]
fn stale_device_snapshot_cannot_erase_a_new_host_key() {
    let dir = TempDir::new().unwrap();
    let mut a = open(&dir);
    let mut b = open(&dir);
    a.save_devices(vec![device("123456")]).unwrap();
    assert!(b.save_devices(vec![device("654321")]).is_err());
    b.set_server("other:1234", "").unwrap();
    assert_eq!(open(&dir).devices, a.devices);
}

#[test]
fn lan_pins_persist_without_relays_and_never_change_the_relay_store() {
    let dir = TempDir::new().unwrap();
    let mut profile = open(&dir);
    let seed = profile.relays[0].clone();
    profile.edit_relay(Some(&seed), None).unwrap();
    assert!(profile.link().is_err());
    assert!(profile.link_for(lan::NAMESPACE).is_err());
    assert!(profile.set_server(lan::NAMESPACE, "").is_err());
    let config = lan_link();
    assert!(config.is_lan());
    assert_eq!(config.server, lan::NAMESPACE);
    let trust = profile.store.snapshot().unwrap().remembered.clone();
    let mut target = Device {
        server: lan::NAMESPACE.into(),
        code: "192.168.1.42".into(),
        host_key: Some("ba".repeat(32)),
        ..Default::default()
    };
    profile.set_default_route(RoutePolicy::RelayOnly).unwrap();
    profile.save_devices(vec![target.clone()]).unwrap();
    target.code.push_str(":4434");
    let mut reopened = open(&dir);
    assert_eq!(reopened.devices, std::slice::from_ref(&target));
    assert!(reopened.server.is_empty() && reopened.relays.is_empty());
    assert_eq!(
        reopened.reconnect_route(&target, RoutePolicy::RelayOnly),
        RoutePolicy::Auto
    );
    target.host_key = Some("cd".repeat(32));
    target.code = "192.168.1.42".into();
    assert!(reopened.save_devices(vec![target]).is_err());
    assert_eq!(reopened.store.snapshot().unwrap().remembered, trust);
    assert_eq!(open(&dir).devices, profile.devices);
}

#[test]
fn private_profile_round_trips_without_touching_other_files() {
    let dir = TempDir::new().unwrap();
    let other = dir.path().join("unrelated.txt");
    fs::write(&other, "unrelated").unwrap();
    let mut profile = open(&dir);
    let public = *profile.identity.public();
    profile.set_server(" RELAY:4433 ", "").unwrap();
    let mut d = device("482913");
    assert_eq!(d.title(), "482 913");
    assert!(!format!("{d:?}").contains("482913"));
    d.name = "  Test PC ".into();
    d.alias = Some("   ".into());
    assert_eq!(d.title(), "Test PC");
    d.alias = Some("  Private alias ".into());
    assert_eq!(d.title(), "Private alias");
    d.quality = Some(QualitySettings {
        video_paused: true,
        draw_cursor: true,
        riv_video_mask: 7,
        ..Default::default()
    });
    profile.save_devices(vec![d]).unwrap();
    let loaded = open(&dir);
    assert_eq!(loaded.identity.public(), &public);
    assert_eq!(loaded.server, "relay:4433");
    assert_eq!(loaded.devices, profile.devices);
    assert_eq!(loaded.devices[0].alias.as_deref(), Some("Private alias"));
    assert_eq!(loaded.devices[0].quality, Some(QualitySettings::default()));
    assert_eq!(fs::read_to_string(other).unwrap(), "unrelated");
    let path = dir.path().join("controller/profile.dat");
    #[cfg(windows)]
    {
        let raw = fs::read(path).unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert!(!text.contains("482913") && !text.contains("Private alias"));
        assert!(dpapi::unprotect(&raw, b"unrelated domain").is_err());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        assert_eq!(mode(&path), 0o600);
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(Profile::open(dir.path().join("controller"), LoadOptions::default()).is_err());
    }
}

#[test]
fn tofu_is_first_writer_wins_per_address_across_reloads_and_pin_changes() {
    let dir = TempDir::new().unwrap();
    let mut p = open(&dir);
    p.set_server("relay:4433", "").unwrap();
    let old = tofu(&p);
    assert_eq!(old.load(&p.server), None);
    p.set_server("other:4433", "").unwrap();
    let other = tofu(&p);
    other.save(&p.server, [2; 32]);
    old.save("relay:4433", [1; 32]);
    assert!(old.try_save("relay:4433", [3; 32]).is_err());
    p.save_devices(vec![device("123456")]).unwrap();
    let mut p = open(&dir);
    assert_eq!(tofu(&p).load(&p.server), Some([2; 32]));
    p.set_server("RELAY:4433", "").unwrap();
    assert_eq!(tofu(&p).load(&p.server), Some([1; 32]));
    p.set_server("relay:4433", &["CD"; 32].join(":")).unwrap();
    assert_eq!(p.fingerprint, "cd".repeat(32));
    let link = open(&dir).link().unwrap();
    assert!(matches!(&link.trust, Trust::Pinned(fp) if *fp == [0xcd; 32]));
    p.set_server("relay:4433", "").unwrap();
    old.save("relay:4433", [1; 32]);
    assert_eq!(tofu(&p).load(&p.server), Some([0xcd; 32]));
}

#[test]
fn runtime_overrides_are_scoped_and_not_saved_by_unrelated_edits() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("controller");
    let mut saved = open(&dir);
    saved.set_server("a:123", &"ab".repeat(32)).unwrap();
    let mut runtime = Profile::open(
        path.clone(),
        LoadOptions {
            server_override: Some("[::1]:444"),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(runtime.server, "[::1]:444");
    assert_eq!(tofu(&runtime).load(&runtime.server), None);
    runtime.save_devices(vec![device("482913")]).unwrap();
    let from_disk = open(&dir);
    assert_eq!(from_disk.fingerprint, saved.fingerprint);
    assert_eq!(from_disk.server, saved.server);
    let with_pin = |fingerprint| {
        Profile::open(
            path.clone(),
            LoadOptions {
                fingerprint_override: Some(fingerprint),
                ..Default::default()
            },
        )
    };
    let pin = "de".repeat(32);
    let mut pinned = with_pin(&pin).unwrap();
    assert_eq!(pinned.fingerprint, pin);
    assert!(with_pin("bad").is_err());
    saved.set_server("b:123", "").unwrap();
    assert!(pinned.refresh().unwrap());
    assert_eq!(pinned.server, "a:123");
    assert!(matches!(pinned.link().unwrap().trust, Trust::Pinned(fp) if fp == [0xde; 32]));
    assert!(!pinned.link_for("b:123").unwrap().pinned());
    assert_eq!(open(&dir).server, "b:123");
}

#[test]
fn rejected_edits_preserve_the_previous_disk_and_memory_snapshots() {
    let dir = TempDir::new().unwrap();
    let mut p = open(&dir);
    p.set_server("relay:4433", "").unwrap();
    p.save_devices(vec![device("123456")]).unwrap();
    let path = dir.path().join("controller/profile.dat");
    let before = fs::read(&path).unwrap();
    for bad in [
        "a",
        "a:0",
        ":4433",
        "a:65536",
        "a:+1",
        "a b:1",
        "a..b:1",
        "foo/bar:1",
        "::1:4433",
        "[broken]:1",
        "https://a:1",
        "a:1\nb:2",
    ] {
        assert!(p.set_server(bad, "").is_err(), "{bad}");
    }
    for bad in ["123", ":", "wrong"] {
        assert!(p.set_server("relay:4433", bad).is_err());
    }
    assert!(p.save_devices(vec![device("012345")]).is_err());
    for key in [None, Some("bad".into()), Some("aa".repeat(32))] {
        let mut changed = device("123456");
        changed.host_key = key;
        assert!(p.save_devices(vec![changed]).is_err());
    }
    assert_eq!(p.server, "relay:4433");
    assert!(p.fingerprint.is_empty());
    assert_eq!(p.devices, vec![device("123456")]);
    assert_eq!(fs::read(path).unwrap(), before);
    p.fingerprint = ":".into();
    assert!(p.link().is_err());
    p.fingerprint.clear();
    p.server = "bad".into();
    assert!(p.link().is_err());
}

#[test]
fn damaged_profile_never_resets_trust_or_replaces_the_identity() {
    let dir = TempDir::new().unwrap();
    let mut p = open(&dir);
    p.set_server("relay:4433", "").unwrap();
    let trust = tofu(&p);
    trust.save(&p.server, [7; 32]);
    let path = dir.path().join("controller/profile.dat");
    fs::write(&path, b"damaged").unwrap();
    assert!(Profile::open(dir.path().join("controller"), LoadOptions::default()).is_err());
    assert_eq!(
        p.reconnect_route(&device("123456"), RoutePolicy::RelayOnly),
        RoutePolicy::RelayOnly
    );
    assert!(p.save_devices(vec![device("123456")]).is_err());
    assert!(p.devices.is_empty());
    assert!(p.link().is_err());
    assert_eq!(trust.load(&p.server), Some([0; 32]));
    assert!(trust.try_save(&p.server, [1; 32]).is_err());
    assert_eq!(fs::read(path).unwrap(), b"damaged");
}

#[test]
fn snapshot_clones_share_the_failed_first_use_latch() {
    let dir = TempDir::new().unwrap();
    let mut writer = open(&dir);
    writer.set_server("relay:4433", "").unwrap();
    let snapshot = writer.clone();
    let trust = tofu(&snapshot);
    let path = dir.path().join("controller/profile.dat");
    let moved = dir.path().join("moved.dat");
    fs::rename(&path, &moved).unwrap();
    assert!(trust.try_save(&snapshot.server, [8; 32]).is_err());
    fs::rename(moved, path).unwrap();
    // A fresh disk read succeeds, but neither clone can silently retry TOFU.
    assert!(writer.link().is_err());
    assert!(snapshot.remembered().is_err());
    writer.set_server("relay:4433", &"08".repeat(32)).unwrap();
    assert!(writer.link().unwrap().pinned());
    assert!(snapshot.fingerprint.is_empty());
    assert!(snapshot.link().is_err());
}

#[test]
fn an_open_profile_never_recreates_a_missing_identity() {
    let dir = TempDir::new().unwrap();
    let mut app = open(&dir);
    let path = dir.path().join("controller/profile.dat");
    fs::remove_file(&path).unwrap();
    assert_eq!(
        app.reconnect_route(&device("123456"), RoutePolicy::PreferDirect),
        RoutePolicy::PreferDirect
    );
    assert!(app.set_default_route(RoutePolicy::RelayOnly).is_err());
    assert!(!path.exists());
}

#[test]
fn playback_is_stored_only_on_devices() {
    let dir = TempDir::new().unwrap();
    let mut profile = open(&dir);
    let mut muted = device("123456");
    muted.connection.sound = false;
    profile.save_devices(vec![muted, device("654321")]).unwrap();
    profile.set_default_route(RoutePolicy::RelayOnly).unwrap();
    let mut data = serde_json::to_value(profile.store.snapshot().unwrap()).unwrap();
    assert!(data.get("sound").is_none());
    assert_eq!(data["devices"][0]["connection"]["sound"], false);
    assert_eq!(data["devices"][1]["connection"]["sound"], true);

    data["sound"] = false.into();
    data["devices"][1]["connection"]["sound"] = serde_json::Value::Null;
    let restored = storage::State::decode(&serde_json::to_vec(&data).unwrap()).unwrap();
    assert_eq!(restored.devices, profile.devices);
    assert!(&restored.key == profile.identity.private());
    let saved = serde_json::to_value(restored).unwrap();
    assert!(saved.get("sound").is_none());
}

#[test]
fn profile_requires_the_current_schema_and_rejects_duplicate_certificates() {
    use serde_json::json;

    let dir = TempDir::new().unwrap();
    let mut p = open(&dir);
    p.set_server("relay:4433", &"ab".repeat(32)).unwrap();
    let good = serde_json::to_value(p.store.snapshot().unwrap()).unwrap();
    assert_eq!(good["version"], storage::VERSION);
    assert_eq!(good["selected"], p.server);
    assert_eq!(good["relays"], json!(p.relays));
    assert!(good.get("server").is_none() && good.get("fingerprint").is_none());
    let reject = |bytes: &[u8]| assert!(storage::State::decode(bytes).is_err());
    for (field, value) in [
        ("version", json!(storage::VERSION - 1)),
        ("version", json!(storage::VERSION + 1)),
        ("unexpected", json!(false)),
        ("session_defaults", json!({"shortcuts": "always"})),
        ("session_defaults", json!({"clipboardSync": "true"})),
        ("session_defaults", json!({"unknown": 1})),
        ("server", json!("relay:4433")),
        ("fingerprint", json!("ab".repeat(32))),
        ("selected", json!("")),
        ("selected", json!("missing:4433")),
        ("selected", json!("RELAY:04433")),
        ("relays", json!([])),
        ("relays", json!([p.relays.last(), p.relays.last()])),
        ("sound", json!(null)),
        ("remembered", json!({})),
        ("key", json!(vec![0; 32])),
    ] {
        let mut bad = good.clone();
        bad[field] = value;
        reject(&serde_json::to_vec(&bad).unwrap());
    }
    for field in good.as_object().unwrap().keys() {
        let mut bad = good.clone();
        bad.as_object_mut().unwrap().remove(field);
        reject(&serde_json::to_vec(&bad).unwrap());
    }
    let duplicate = good.to_string().replacen(
        "\"remembered\":{",
        &format!("\"remembered\":{{\"relay:4433\":{},", json!(vec![9; 32])),
        1,
    );
    reject(duplicate.as_bytes());
}
