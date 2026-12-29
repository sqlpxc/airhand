use super::*;
use airhand_proto::handshake::ExtensionPosition;
use airhand_proto::session::{VirtualDisplaySettings, VirtualMonitor};
use serde_json::{Value, json};

fn path(dir: &TempDir) -> PathBuf {
    // macOS temp directories can have a symlink in the system prefix.
    #[cfg(unix)]
    let root = dir.path().canonicalize().unwrap();
    #[cfg(not(unix))]
    let root = dir.path();
    root.join("devices.json")
}

fn saved() -> Device {
    let display = VirtualDisplaySettings {
        width: 2560,
        height: 1440,
        scale: 125,
        follow: false,
    };
    let mut d = device("123456");
    d.alias = Some("设计部".into());
    d.name = "LAB-PC".into();
    d.os = "Desktop".into();
    d.last_used = 1_762_597_230_000;
    d.quality = Some(QualitySettings::default());
    d.mouse = Some("game".into());
    d.swap_ctrl_command = true;
    d.auto_privacy = true;
    d.auto_host_mute = true;
    d.view_style = Some(ViewStyle::Native);
    d.virtual_display = Some(display);
    d.virtual_layout = vec![VirtualMonitor {
        settings: display,
        position: ExtensionPosition::Above,
    }];
    d.connection.sound = false;
    d.connection.route = Some(RoutePolicy::PreferDirect);
    d
}

#[test]
fn portable_json_retains_preferences_but_never_credentials_or_trust() {
    let dir = TempDir::new().unwrap();
    let mut source = open(&dir);
    source.set_server("relay:4433", &"88".repeat(32)).unwrap();
    let mut extra = saved();
    extra.server = "other:1".into();
    source.save_devices(vec![saved(), extra]).unwrap();
    let path = path(&dir);
    assert_eq!(source.export_devices(&path).unwrap(), 2);
    let bytes = fs::read(&path).unwrap();
    let data: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(data["version"], 1);
    assert_eq!(data.as_object().unwrap().len(), 2);
    assert_eq!(data["devices"][0]["server"], "relay:4433");
    assert_eq!(data["devices"][0]["code"], "123456");
    assert_eq!(data["devices"][1]["server"], "other:1");
    let text = data.to_string();
    for excluded in [
        "hostKey",
        "host_key",
        "resume",
        "token",
        "auth",
        "key",
        "identity",
        "pin",
        "fingerprint",
        "remembered",
        "pairing",
        "password",
        "secret",
        "drawCursor",
    ] {
        assert!(!text.contains(&format!("\"{excluded}\"")));
    }
    assert!(!text.contains(&"ab".repeat(32)));
    assert!(!text.contains(&"88".repeat(32)));
    assert!(!text.contains(&json!(source.identity.private()).to_string()));
    assert!(!text.contains(&json!(source.devices[0].resume.unwrap()).to_string()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    }
    #[cfg(windows)]
    assert_owner_only(&path);

    let target = TempDir::new().unwrap();
    let mut dest = open(&target);
    dest.set_server("office:2", &"33".repeat(32)).unwrap();
    let relays = dest.relays.clone();
    let identity = *dest.identity.public();
    let trust = dest.store.snapshot().unwrap().remembered.clone();
    assert_eq!(dest.import_exported_devices(&path).unwrap(), 2);
    assert_eq!(dest.import_exported_devices(&path).unwrap(), 0);
    let reopened = open(&target);
    assert_eq!(reopened.identity.public(), &identity);
    assert_eq!(reopened.server, "office:2");
    assert_eq!(reopened.relays, relays);
    assert_eq!(reopened.store.snapshot().unwrap().remembered, trust);
    let mut expected = source.devices.clone();
    for d in &mut expected {
        d.host_key = None;
        d.resume = None;
    }
    assert_eq!(reopened.devices, expected);
    assert_eq!(fs::read(path).unwrap(), bytes);
}

#[test]
fn portable_lists_cannot_override_local_input_or_clipboard_defaults() {
    let dir = TempDir::new().unwrap();
    let mut source = open(&dir);
    let mut d = saved();
    d.session.clipboard_sync = Some(true);
    d.session.mouse = Some(MouseMode::Game);
    d.session.shortcuts = Some(ShortcutMode::Focused);
    source.save_devices(vec![d]).unwrap();
    let path = path(&dir);
    source.export_devices(&path).unwrap();
    let target = TempDir::new().unwrap();
    let mut dest = open(&target);
    let local = SessionDefaults {
        clipboard_sync: false,
        shortcuts: ShortcutMode::Off,
        ..Default::default()
    };
    dest.set_session_defaults(local).unwrap();
    dest.import_exported_devices(&path).unwrap();
    assert!(dest.devices[0].session.is_empty());
    assert_eq!(
        dest.devices[0].session.resolve(dest.session_defaults),
        local
    );
    let mut data: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    data["devices"][0]["session"] = json!({"clipboardSync": true});
    fs::write(&path, serde_json::to_vec(&data).unwrap()).unwrap();
    assert!(dest.import_exported_devices(&path).is_err());
}

#[test]
fn native_size_is_preserved_across_export_and_import() {
    let dir = TempDir::new().unwrap();
    let mut source = open(&dir);
    source.save_devices(vec![saved()]).unwrap();
    let path = path(&dir);
    source.export_devices(&path).unwrap();
    let backup: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(backup["devices"][0]["viewStyle"], "native");
    let target = TempDir::new().unwrap();
    let mut dest = open(&target);
    assert_eq!(dest.import_exported_devices(&path).unwrap(), 1);
    assert_eq!(open(&target).devices[0].view_style, Some(ViewStyle::Native));
}

#[test]
fn lan_backups_preserve_endpoints_without_pins_or_implicit_relay_setup() {
    let dir = TempDir::new().unwrap();
    let mut source = open(&dir);
    let mut local = Device {
        server: lan::NAMESPACE.into(),
        code: "10.10.1.1:7766".into(),
        resume: None,
        ..saved()
    };
    local.connection.route = None;
    source.save_devices(vec![local.clone()]).unwrap();
    let path = path(&dir);
    source.export_devices(&path).unwrap();
    let bytes = fs::read(&path).unwrap();
    let mut data: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(data["devices"][0]["code"], local.code);
    assert!(!data.to_string().contains(local.host_key.as_ref().unwrap()));
    let target = TempDir::new().unwrap();
    let mut dest = open(&target);
    let seed = dest.relays[0].clone();
    dest.edit_relay(Some(&seed), None).unwrap();
    for invalid in ["10.10.1.1", "123456", "1.2.3.4:7766"] {
        data["devices"][0]["code"] = json!(invalid);
        fs::write(&path, serde_json::to_vec(&data).unwrap()).unwrap();
        assert!(dest.import_exported_devices(&path).is_err());
    }
    fs::write(&path, bytes).unwrap();
    assert_eq!(dest.import_exported_devices(&path).unwrap(), 1);
    local.host_key = None;
    assert_eq!(open(&target).devices, [local]);
    assert!(dest.relays.is_empty() && dest.server.is_empty());
}

#[cfg(windows)]
fn assert_owner_only(path: &std::path::Path) {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::{HANDLE, HLOCAL, LocalFree};
    use windows::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
        SE_FILE_OBJECT,
    };
    use windows::Win32::Security::{DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};
    use windows::core::PWSTR;

    let file = fs::File::open(path).unwrap();
    // SAFETY: the handle outlives both calls and both outputs are LocalFree'd.
    let dacl = unsafe {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        GetSecurityInfo(
            HANDLE(file.as_raw_handle()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            None,
            None,
            Some(&mut sd),
        )
        .ok()
        .unwrap();
        let mut text = PWSTR::null();
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            sd,
            SDDL_REVISION_1,
            DACL_SECURITY_INFORMATION,
            &mut text,
            None,
        )
        .unwrap();
        let value = text.to_string().unwrap();
        LocalFree(Some(HLOCAL(text.0.cast())));
        LocalFree(Some(HLOCAL(sd.0)));
        value
    };
    assert!(dacl.starts_with("D:P"));
    assert_eq!(dacl.matches('(').count(), 1);
    assert!(dacl.ends_with("(A;;FA;;;OW)") || dacl.ends_with("(A;;FA;;;S-1-3-4)"));
}

#[test]
fn import_skips_whole_existing_records_never_evicts_and_rejects_stale_snapshots() {
    let dir = TempDir::new().unwrap();
    let mut source = open(&dir);
    let mut duplicate = saved();
    duplicate.code = "100000".into();
    source
        .save_devices(vec![duplicate, saved(), device("777777")])
        .unwrap();
    let path = path(&dir);
    source.export_devices(&path).unwrap();
    let target = TempDir::new().unwrap();
    let mut stale = open(&target);
    let mut dest = open(&target);
    let saved: Vec<_> = (100000..100049).map(|i| device(&i.to_string())).collect();
    dest.save_devices(saved.clone()).unwrap();
    assert!(stale.import_exported_devices(&path).is_err());
    assert!(stale.devices.is_empty());
    assert_eq!(dest.import_exported_devices(&path).unwrap(), 1);
    assert_eq!(dest.devices.len(), devices::MAX_DEVICES);
    assert!(saved.iter().all(|old| dest.devices.contains(old)));
    assert!(
        dest.devices
            .iter()
            .any(|d| d.code == "123456" && d.host_key.is_none())
    );
    assert_eq!(dest.import_exported_devices(&path).unwrap(), 0);
    assert_eq!(open(&target).devices, dest.devices);
}

#[test]
fn invalid_unknown_oversize_or_partial_backups_are_rejected_before_any_addition() {
    let dir = TempDir::new().unwrap();
    let mut source = open(&dir);
    source
        .save_devices(vec![saved(), device("654321")])
        .unwrap();
    let path = path(&dir);
    source.export_devices(&path).unwrap();
    let data: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let target = TempDir::new().unwrap();
    let mut dest = open(&target);
    let destination = target.path().join("controller/profile.dat");
    let previous = fs::read(&destination).unwrap();
    let mut reject = |bytes: &[u8]| {
        fs::write(&path, bytes).unwrap();
        let e = dest.import_exported_devices(&path).unwrap_err();
        assert!(!format!("{e:#}").contains("123456"));
        assert!(dest.devices.is_empty());
        assert_eq!(fs::read(&destination).unwrap(), previous);
    };
    reject(b"{\"version\":1,\"devices\":[{\"code\":\"123456\"");
    reject(br#"{"version":1,"version":1,"devices":[]}"#);
    reject(&vec![b' '; storage::MAX_BYTES + 1]);
    for (field, value) in [
        ("/version", json!(2)),
        ("/devices/1/code", json!("012345")),
        ("/devices/1/server", json!("bad:0")),
        ("/devices/1/alias", json!("a".repeat(201))),
        ("/devices/1/name", json!("embedded\ncontrol")),
        ("/devices/1/lastUsed", json!(-1)),
        ("/devices/1/mouse", json!("bad")),
        ("/devices/0/viewStyle", json!("zoom")),
        ("/devices/0/quality/fps", json!(0)),
        ("/devices/0/virtualDisplay/scale", json!(29)),
        ("/devices/0/virtualLayout/0/settings/width", json!(0)),
        ("/devices/1", data["devices"][0].clone()),
        (
            "/devices",
            json!(vec![data["devices"][0].clone(); devices::MAX_DEVICES + 1]),
        ),
    ] {
        let mut bad = data.clone();
        *bad.pointer_mut(field).unwrap() = value;
        reject(&serde_json::to_vec(&bad).unwrap());
    }
    for pointer in [
        "",
        "/devices/1",
        "/devices/0/connection",
        "/devices/0/quality",
        "/devices/0/virtualLayout/0/settings",
    ] {
        let mut bad = data.clone();
        bad.pointer_mut(pointer).unwrap()["hostKey"] = json!("123456");
        reject(&serde_json::to_vec(&bad).unwrap());
    }
}

#[test]
fn export_requires_a_new_explicit_json_file_and_never_follows_links() {
    let dir = TempDir::new().unwrap();
    let source = open(&dir);
    let path = path(&dir);
    let root = path.parent().unwrap();
    assert_eq!(source.export_devices(&path).unwrap(), 0);
    fs::write(&path, "do not replace").unwrap();
    for bad in [
        path.clone(),
        PathBuf::from("relative.json"),
        root.join("profile.dat"),
        root.join("absent/destination.json"),
        root.join("controller/../escape.json"),
    ] {
        assert!(source.export_devices(&bad).is_err());
    }
    assert_eq!(fs::read_to_string(&path).unwrap(), "do not replace");
    assert!(!root.join("absent").exists());
    #[cfg(windows)]
    assert!(
        source
            .export_devices(&root.join("devices.json:backup.json"))
            .is_err()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let mut dest = open(&dir);
        let actual = root.join("actual.json");
        source.export_devices(&actual).unwrap();
        let link = root.join("link.json");
        symlink(&actual, &link).unwrap();
        assert!(dest.import_exported_devices(&link).is_err());
        assert!(source.export_devices(&link).is_err());
        let dangling = root.join("dangling.json");
        symlink(root.join("missing.json"), &dangling).unwrap();
        assert!(source.export_devices(&dangling).is_err());
        let parent = root.join("link");
        symlink(root, &parent).unwrap();
        assert!(source.export_devices(&parent.join("new.json")).is_err());
        assert!(
            dest.import_exported_devices(&parent.join("actual.json"))
                .is_err()
        );
    }
}
