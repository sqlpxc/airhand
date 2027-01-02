use super::*;
use airhand_link::net::{Trust, TrustStore};
use airhand_proto::signal::Reclaim;
use std::sync::Arc;

const EMPTY: &str = "autostart = false\nrelays = []\n";
const ONE: &str =
    "autostart = false\n[[relays]]\nserver = 'one:4433'\nfingerprint = ''\nenabled = true\n";

fn template() -> String {
    fresh_document().unwrap().to_string()
}

// TEST_PATH is thread-local, but the recovery snapshot and watcher are not.
pub(super) fn file_test() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    *last() = None;
    guard
}

pub(crate) fn with_file(text: &str, test: impl FnOnce(&Path)) {
    let _guard = file_test();
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("host");
    airhand_paths::ensure_private_dir(&dir).unwrap();
    let file = dir.join(FILE_NAME);
    TEST_PATH.with(|p| *p.borrow_mut() = Some(file.clone()));
    airhand_paths::write_new(&file, text.as_bytes()).unwrap();
    remember_edit(&mut last(), text.to_owned()).unwrap();
    test(&file);
    TEST_PATH.with(|p| *p.borrow_mut() = None);
}

fn relay(server: &str) -> HostRelay {
    HostRelay {
        choice: ServerChoice::new(server, "").unwrap(),
        enabled: true,
    }
}

fn change(
    server: &str,
    expected: Option<&HostRelay>,
    replacement: Option<&HostRelay>,
) -> Result<()> {
    apply_relay_change(&RelayChange {
        server: server.to_owned(),
        expected: expected.cloned(),
        replacement: replacement.cloned(),
    })
}

pub(crate) fn saved() -> Vec<SavedRelay> {
    validate_host(&read_text().unwrap()).unwrap().1.relays
}

#[test]
fn lan_is_opt_in_and_persists_without_a_relay_or_a_control_code() {
    use airhand_link::lan::{DEFAULT_PORT, NAMESPACE};
    let off = LanSettings::default();
    assert!(!off.enabled);
    assert_eq!(off.port, DEFAULT_PORT);
    assert_eq!(validate_host(EMPTY).unwrap().1.lan, off);
    assert_eq!(validate_host(&template()).unwrap().1.lan, off);
    with_file(EMPTY, |_| {
        let read = || validate_host(&read_text().unwrap()).unwrap().1;
        let on = LanSettings {
            enabled: true,
            port: 5500,
        };
        let set_lan = |expected, replacement| {
            apply_lan_change(LanChange {
                expected,
                replacement,
            })
        };
        let state = PairingState {
            code: "000123".into(),
            locked: true,
            paired: vec![Paired {
                key: "ab".repeat(32),
                name: "phone".into(),
                since: 1000,
            }],
        };
        assert!(save_security(NAMESPACE, &[7; 32], &state).is_err());
        set_lan(off, on).unwrap();
        assert!(set_lan(off, on).is_err());
        assert!(save_code(NAMESPACE, None).is_err());
        save_security(NAMESPACE, &[7; 32], &state).unwrap();
        set_lan(on, off).unwrap();
        assert!(save_security(NAMESPACE, &[7; 32], &state).is_err());
        let enabled = LanSettings {
            enabled: true,
            ..off
        };
        set_lan(off, enabled).unwrap();
        let result = read();
        assert!(result.relays.is_empty());
        assert_eq!(result.lan, enabled);
        assert_eq!(result.lan_security.key, Some([7; 32]));
        assert_eq!(result.lan_security.pairing, state);
        let doc = checked_document(&read_text().unwrap()).unwrap();
        assert!(!doc["lan"].as_table().unwrap().contains_key("code"));
        assert_ne!(doc["lan"]["host"]["pairing"].as_str(), Some("000123"));
        // A DNS label "lan" with a port is still an ordinary relay.
        let server = "lan:4433";
        let host = relay(server);
        change(server, None, Some(&host)).unwrap();
        let other = PairingState {
            code: "908172".into(),
            ..Default::default()
        };
        save_security(server, &[9; 32], &other).unwrap();
        assert_eq!(read().relays[0].security.key, Some([9; 32]));
        assert!(read().relays[0].security.pairing.paired.is_empty());
        change(server, Some(&host), None).unwrap();
        assert_eq!(read().lan_security.key, Some([7; 32]));
        assert_eq!(read().lan_security.pairing, state);
    });
}

#[test]
fn lan_rejects_invalid_ports_relay_fields_and_cross_scoped_keys() {
    assert!(ServerChoice::new("lan", "").is_err());
    assert!(validate_host(&ONE.replace("one:4433", "lan")).is_err());
    for bad in [
        "port = 0",
        "port = 65536",
        "port = -1",
        "port = '4434'",
        "server = 'a:1'",
        "fingerprint = ''",
        "[lan.code]",
        "[lan.host]\npairing_locked = true",
    ] {
        assert!(checked_document(&format!("{EMPTY}[lan]\nenabled = true\n{bad}")).is_err());
    }
    let key = secret::seal_bytes("one:4433", &[2; 32], secret::Kind::HostKey).unwrap();
    let text = format!("{ONE}[lan]\nenabled = false\n[lan.host]\nkey = '{key}'");
    checked_document(&text).unwrap();
    assert!(validate_host(&text).is_err());
}

fn store(relay: &HostRelay) -> Arc<dyn TrustStore> {
    let Trust::FirstUse(store) = &relay_link(&relay.choice).trust else {
        panic!("expected TOFU");
    };
    store.clone()
}

#[test]
fn standalone_host_rejects_corrupt_or_foreign_identity() {
    let zero_key = secret::seal_bytes("two:4433", &[0; 32], secret::Kind::HostKey).unwrap();
    let pairing = secret::seal_bytes("two:4433", b"not digits", secret::Kind::Pairing).unwrap();
    for record in [
        "[relays.host]\nkey = 'DO_NOT_LOG'",
        "[relays.host]\npairing = 'DO_NOT_LOG'",
        "[relays.code]\ncode = 123456\nsecret = 'DO_NOT_LOG'",
        &format!("[relays.host]\nkey = '{zero_key}'"),
        &format!("[relays.host]\npairing = '{pairing}'"),
    ] {
        let text = format!(
            "{ONE}[[relays]]\nserver = 'two:4433'\nfingerprint = ''\nenabled = false\n{record}"
        );
        checked_document(&text).unwrap(); // installer has no decryption rights
        let error = validate_host(&text).err().unwrap();
        assert!(!format!("{error:#}").contains("DO_NOT_LOG"));
        with_file(ONE, |file| {
            std::fs::write(file, &text).unwrap();
            assert!(save_autostart(true).is_err());
            assert_eq!(read_text().unwrap(), text);
            assert_eq!(last().as_deref(), Some(ONE));
        });
    }
}

#[test]
fn bad_config_is_not_a_fresh_profile_or_a_source_for_recovery() {
    let _guard = file_test();
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("host");
    airhand_paths::ensure_private_dir(&dir).unwrap();
    let file = dir.join(FILE_NAME);
    TEST_PATH.with(|p| *p.borrow_mut() = Some(file.clone()));
    let previous = ONE;
    let mut snapshot = Some(previous.to_owned());
    for bad in [
        "",
        "\r\n\t ",
        "# only a comment",
        "autostart = false\n[broken",
        "autostart = true",
        "autostart = 'false'\nrelays = []",
        "autostart = false\nrelays = []\nremote_terminal = 'no'",
        "autostart = false\nrelays = []\nremote_files = 'no'",
        "autostart = false\nrelays = [{}]",
        "autostart = false\n[relays]",
        "autostart = false\n[[relays]]",
        &format!("{ONE}[relays.host]\npairing_locked = 1"),
        &format!("{ONE}[relays.host]\npairing_locked = true"),
        &format!("{ONE}[relays.code]\nsecret = 'orphaned'"),
        &format!("{ONE}tofu = ''"),
        &format!("{ONE}[[relays.paired]]\nkey = 'truncated'"),
        #[cfg(windows)]
        "relays = []\n",
    ] {
        std::fs::write(&file, bad).unwrap();
        assert!(ensure_file().is_err(), "{bad:?}");
        assert!(check_host_profile().is_err(), "{bad:?}");
        assert!(save_autostart(true).is_err(), "{bad:?}");
        assert!(regenerate(Some(bad)).is_err(), "{bad:?}");
        assert!(remember_edit(&mut snapshot, bad.to_owned()).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), bad);
    }
    assert_eq!(snapshot.as_deref(), Some(previous));
    let recovered = regenerate(snapshot.as_deref()).unwrap();
    assert_eq!(recovered["relays"][0]["server"].as_str(), Some("one:4433"));
    #[cfg(windows)]
    assert_eq!(recovered["autostart"].as_bool(), Some(false));
    let edited = "autostart = false\nlock_on_end = true\nrelays = []";
    remember_edit(&mut snapshot, edited.to_owned()).unwrap();
    assert_eq!(snapshot.as_deref(), Some(edited));
    TEST_PATH.with(|p| *p.borrow_mut() = None);
}

#[test]
fn relay_trust_is_independent_and_fails_closed() {
    with_file(ONE, |file| {
        let one = relay("one:4433");
        let two = relay("two:4433");
        let a = one.choice.server.as_str();
        let b = two.choice.server.as_str();
        change(b, None, Some(&two)).unwrap();
        let first = store(&one);
        let other = store(&two);
        let concurrent = store(&one);
        assert_eq!(first.load(a), None);
        assert_eq!(first.load(b), Some([0; 32]));
        assert!(first.try_save(b, [7; 32]).is_err());
        first.try_save(a, [1; 32]).unwrap();
        assert!(concurrent.try_save(a, [9; 32]).is_err());
        assert_eq!(other.load(b), None);
        other.try_save(b, [2; 32]).unwrap();
        let good = read_text().unwrap();
        let restored = regenerate(Some(&good)).unwrap();
        assert_eq!(
            trust::tofu(restored["relays"][0].as_table().unwrap()).unwrap(),
            Some([1; 32])
        );
        assert_eq!(first.load(a), Some([1; 32]));
        assert_eq!(other.load(b), Some([2; 32]));

        let startup = store(&one);
        for damaged in [
            String::new(),
            EMPTY.into(),
            ONE.into(),
            good.replace(&"01".repeat(32), "invalid"),
            good.replace(&"01".repeat(32), &"03".repeat(32)),
        ] {
            std::fs::write(file, &damaged).unwrap();
            assert_eq!(startup.load(a), Some([0; 32]));
            assert_eq!(first.load(a), Some([0; 32]));
            assert!(first.try_save(a, [3; 32]).is_err());
            assert_eq!(read_text().unwrap(), damaged);
        }
        std::fs::remove_file(file).unwrap();
        assert_eq!(first.load(a), Some([0; 32]));
        std::fs::write(file, good).unwrap();
        let mut pinned = one.clone();
        pinned.choice.fingerprint = "ab".repeat(32);
        change(a, Some(&one), Some(&pinned)).unwrap();
        assert!(
            matches!(&relay_link(&pinned.choice).trust, Trust::Pinned(fp) if *fp == [0xab; 32])
        );
        assert!(first.try_save(a, [1; 32]).is_err());
        assert_eq!(first.load(a), Some([0; 32]));
        change(a, Some(&pinned), Some(&one)).unwrap();
        assert_eq!(store(&one).load(a), Some([0xab; 32]));
        assert_eq!(other.load(b), Some([2; 32]));
    });
}

#[test]
fn failed_initial_trust_write_does_not_reopen_first_use() {
    with_file(ONE, |file| {
        let entry = relay("one:4433");
        let server = &entry.choice.server;
        let trust = store(&entry);
        assert_eq!(trust.load(server), None);
        std::fs::write(file, "invalid").unwrap();
        assert!(trust.try_save(server, [1; 32]).is_err());
        std::fs::write(file, ONE).unwrap();
        assert_eq!(trust.load(server), Some([0; 32]));
        assert!(trust.try_save(server, [2; 32]).is_err());
        assert_eq!(read_text().unwrap(), ONE);
    });
}

#[test]
fn fingerprint_check_matches_the_host_pin_parser() {
    let hex = "ab".repeat(32);
    for s in [
        String::new(),
        "::".into(),
        " ".repeat(513),
        hex.clone(),
        ["AB"; 32].join(":"),
        format!(" {hex}\n"),
        "ab".repeat(31),
        format!("sha256: {hex}"),
        "é".into(),
    ] {
        assert_eq!(
            super::fingerprint_is_valid(&s),
            ServerChoice::new("relay:4433", &s).is_ok(),
            "{s:?}"
        );
    }
}

#[test]
fn template_and_edits_roundtrip() {
    let text = template();
    let (settings, hosts) = validate_host(&text).unwrap();
    let entries = hosts.relays;
    assert_eq!(settings, Settings::default());
    let initial = HostRelay {
        choice: ServerChoice::new(DEFAULT_SERVER, DEFAULT_SERVER_FP).unwrap(),
        enabled: true,
    };
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].relay, initial);
    assert_eq!(entries[0].code, None);
    assert_eq!(entries[0].security.key, None);
    assert_eq!(entries[0].security.pairing, PairingState::default());
    assert_eq!(starting_hosts().relays[0].relay, initial);
    with_file(&text, |file| {
        let server = initial.choice.server.as_str();
        change(server, Some(&initial), None).unwrap();
        assert!(saved().is_empty());
        assert!(read_text().unwrap().starts_with("# Airhand"));
        assert!(read_text().unwrap().contains("relays = []"));
        std::fs::remove_file(file).unwrap();
        save_autostart(false).unwrap();
        assert!(saved().is_empty());
        assert!(!parse(&read_text().unwrap()).unwrap().autostart);
        change(server, None, Some(&initial)).unwrap();
        assert_eq!(saved()[0].relay, initial);
        assert_eq!(read_text().unwrap().matches("# Airhand").count(), 1);
    });
}

#[cfg(windows)]
#[test]
fn usb_keyboard_mouse_defaults_on_and_is_independent_of_privacy() {
    assert!(parse(&template()).unwrap().usb_keyboard_mouse);
    assert!(parse("autostart = false\nrelays = []\nusb_keyboard_mouse = 'false'").is_err());
    let mut doc = regenerate(None).unwrap();
    put_privacy_saver_usb(&mut doc, true);
    for on in [false, true] {
        put_usb_keyboard_mouse(&mut doc, on);
        let text = doc.to_string();
        assert_eq!(text.matches("usb_keyboard_mouse = ").count(), 1);
        assert_eq!(parse(&text).unwrap().usb_keyboard_mouse, on);
        doc = regenerate(Some(&text)).unwrap();
        let saved = parse(&doc.to_string()).unwrap();
        assert_eq!(saved.usb_keyboard_mouse, on);
        assert!(saved.privacy_saver_usb);
    }
}

#[cfg(windows)]
#[test]
fn virtual_display_gpu_is_optional() {
    assert_eq!(parse(&template()).unwrap().virtual_display_gpu, None);
    assert_eq!(
        parse("autostart = true\nrelays = []\nvirtual_display_gpu = '  '")
            .unwrap()
            .virtual_display_gpu,
        None
    );
    let s =
        parse("autostart = true\nrelays = []\nvirtual_display_gpu = '  NVIDIA GeForce RTX 4080  '")
            .unwrap();
    assert_eq!(
        s.virtual_display_gpu.as_deref(),
        Some("NVIDIA GeForce RTX 4080")
    );

    let mut doc = regenerate(None).unwrap();
    // Compare the exact original, not a second template whose comments can
    // change language while the process-wide i18n switch test runs.
    let original = doc.to_string();
    put_virtual_display_gpu(&mut doc, "NVIDIA GeForce RTX 4080");
    let text = doc.to_string();
    assert_eq!(parse(&text).unwrap(), s);
    let mut doc = regenerate(Some(&text)).unwrap();
    assert_eq!(parse(&doc.to_string()).unwrap(), s);
    put_virtual_display_gpu(&mut doc, "default");
    assert_eq!(doc["virtual_display_gpu"].as_str(), Some("default"));
    put_virtual_display_gpu(&mut doc, "");
    assert_eq!(doc.to_string(), original);
}

#[test]
fn privacy_policy_prioritizes_denial_and_defaults_to_manual() {
    use PrivacyPolicy::*;
    let policy = |s: &str| parse(s).unwrap().privacy_policy;
    assert_eq!(policy(&template()), Manual);
    assert_eq!(
        policy("autostart = true\nrelays = []\nprivacy_mode = true"),
        Manual
    );
    assert_eq!(
        policy("autostart = true\nrelays = []\nprivacy_mode = false"),
        Disabled
    );
    assert_eq!(
        policy("autostart = true\nrelays = []\nprivacy_on_start = true"),
        Automatic
    );
    assert!(parse("autostart = true\nrelays = []\nprivacy_on_start = 'true'").is_err());
    let conflict = "autostart = true\nprivacy_mode = false\nprivacy_on_start = true\nrelays = []\n";
    assert_eq!(policy(conflict), Disabled);
    assert_eq!(
        policy(&regenerate(Some(conflict)).unwrap().to_string()),
        Disabled
    );

    let mut doc = regenerate(None).unwrap();
    for p in [Automatic, Disabled, Manual] {
        put_privacy_policy(&mut doc, p);
        let text = doc.to_string();
        assert_eq!(text.matches("privacy_mode = ").count(), 1);
        assert_eq!(text.matches("privacy_on_start = ").count(), 1);
        assert_eq!(policy(&text), p);
        assert_eq!(policy(&regenerate(Some(&text)).unwrap().to_string()), p);
    }
}

#[cfg(windows)]
#[test]
fn privacy_method_does_not_grant_permission() {
    let defaults = parse(&template()).unwrap();
    assert_eq!(
        defaults.privacy_saver,
        crate::sysinfo::windows_build() >= 19041
    );
    assert!(!defaults.privacy_saver_usb);
    assert!(parse("autostart = true\nrelays = []\nprivacy_saver_usb = 'true'").is_err());
    let mut doc: DocumentMut = "autostart = true\nprivacy_mode = false\nrelays = []\n"
        .parse()
        .unwrap();
    put_privacy_saver(&mut doc, true);
    put_privacy_saver_usb(&mut doc, true);
    let text = doc.to_string();
    let settings = parse(&text).unwrap();
    assert_eq!(settings.privacy_policy, PrivacyPolicy::Disabled);
    assert!(settings.privacy_saver);
    let again = regenerate(Some(&text)).unwrap();
    assert!(parse(&again.to_string()).unwrap().privacy_saver);
    put_privacy_saver(&mut doc, false);
    let again = regenerate(Some(&doc.to_string())).unwrap();
    let settings = parse(&again.to_string()).unwrap();
    assert_eq!(settings.privacy_policy, PrivacyPolicy::Disabled);
    assert!(!settings.privacy_saver);
    assert!(settings.privacy_saver_usb);
    put_privacy_saver_usb(&mut doc, false);
    assert!(!parse(&doc.to_string()).unwrap().privacy_saver_usb);
}

/// 远程控制结束后默认不锁屏（模板里没有这一项）；在设置里打开时记下，带一段说明，之后只改值；
/// 文件被删掉重新生成时接着用
#[test]
fn lock_on_end_is_saved() {
    let tpl = template();
    assert!(!tpl.contains("lock_on_end"));
    assert!(!parse(&tpl).unwrap().lock_on_end);

    let mut doc: DocumentMut = tpl.parse().unwrap();
    put_lock_on_end(&mut doc, true);
    let text = doc.to_string();
    let note = lock_on_end_note();
    let note = note.lines().next().unwrap();
    let at = |s: &str| text.find(s).unwrap_or_else(|| panic!("missing {s:?}"));
    assert!(at(note) < at("lock_on_end = true"));
    assert!(at("lock_on_end = true") < at("[[relays]]"));
    assert!(parse(&text).unwrap().lock_on_end);

    put_lock_on_end(&mut doc, false);
    let text = doc.to_string();
    assert_eq!(text.matches(note).count(), 1);
    assert_eq!(text.matches("lock_on_end = ").count(), 1);
    assert!(!parse(&text).unwrap().lock_on_end);

    put_lock_on_end(&mut doc, true);
    let again = regenerate(Some(&doc.to_string())).unwrap().to_string();
    assert!(parse(&again).unwrap().lock_on_end);
}

#[test]
fn host_view_only_is_opt_in_and_survives_regeneration() {
    let mut doc: DocumentMut = template().parse().unwrap();
    assert!(!parse(&doc.to_string()).unwrap().host_view_only);
    put_host_view_only(&mut doc, true);
    let again = regenerate(Some(&doc.to_string())).unwrap();
    assert!(parse(&again.to_string()).unwrap().host_view_only);
    put_host_view_only(&mut doc, false);
    assert!(!parse(&doc.to_string()).unwrap().host_view_only);
}

#[test]
fn file_manager_permission_is_persistent_and_independent() {
    let mut doc: DocumentMut = template().parse().unwrap();
    assert!(parse(&doc.to_string()).unwrap().remote_files);
    put_remote_files(&mut doc, false);
    let saved = regenerate(Some(&doc.to_string())).unwrap();
    let settings = parse(&saved.to_string()).unwrap();
    assert!(!settings.remote_files);
    assert!(settings.remote_terminal);
    assert!(!settings.host_view_only);
    put_remote_files(&mut doc, true);
    assert_eq!(doc.to_string().matches("remote_files = ").count(), 1);
    assert!(parse(&doc.to_string()).unwrap().remote_files);
}

/// 远程终端默认允许（模板里没有这一项）；在托盘里关掉时记下，带一段说明；文件被删掉重新生成时接着用。
/// 手动写的 shell 原样读出来
#[test]
fn remote_terminal_is_saved() {
    let tpl = template();
    assert!(!tpl.contains("remote_terminal"));
    let s = parse(&tpl).unwrap();
    assert!(s.remote_terminal);
    assert_eq!(s.terminal_shell, None);

    let mut doc: DocumentMut = tpl.parse().unwrap();
    put_remote_terminal(&mut doc, false);
    let text = doc.to_string();
    let note = remote_terminal_note();
    let note = note.lines().next().unwrap();
    let at = |s: &str| text.find(s).unwrap_or_else(|| panic!("missing {s:?}"));
    assert!(at(note) < at("remote_terminal = false"));
    assert!(!parse(&text).unwrap().remote_terminal);
    put_remote_terminal(&mut doc, true);
    assert_eq!(doc.to_string().matches("remote_terminal = ").count(), 1);

    put_remote_terminal(&mut doc, false);
    let again = regenerate(Some(&doc.to_string())).unwrap().to_string();
    assert!(!parse(&again).unwrap().remote_terminal);

    // 顶层的设置要写在表之前
    let shell = format!("terminal_shell = '\"C:\\Git\\bin\\bash.exe\" --login'\n{tpl}");
    assert_eq!(
        parse(&shell).unwrap().terminal_shell.as_deref(),
        Some("\"C:\\Git\\bin\\bash.exe\" --login")
    );
}

/// 不自动睡眠默认关（模板里没有这一项）；在菜单里打开时记下，带一段说明，之后只改值；
/// 文件被删掉重新生成时接着用
#[test]
fn prevent_sleep_is_saved() {
    let tpl = template();
    assert!(!tpl.contains("prevent_sleep"));
    assert!(!parse(&tpl).unwrap().prevent_sleep);

    let mut doc: DocumentMut = tpl.parse().unwrap();
    put_prevent_sleep(&mut doc, true);
    let text = doc.to_string();
    let note = prevent_sleep_note();
    let note = note.lines().next().unwrap();
    let at = |s: &str| text.find(s).unwrap_or_else(|| panic!("missing {s:?}"));
    assert!(at(note) < at("prevent_sleep = true"));
    assert!(at("prevent_sleep = true") < at("[[relays]]"));
    assert!(parse(&text).unwrap().prevent_sleep);

    put_prevent_sleep(&mut doc, false);
    let text = doc.to_string();
    assert_eq!(text.matches(note).count(), 1);
    assert_eq!(text.matches("prevent_sleep = ").count(), 1);
    assert!(!parse(&text).unwrap().prevent_sleep);

    put_prevent_sleep(&mut doc, true);
    let again = regenerate(Some(&doc.to_string())).unwrap().to_string();
    assert!(parse(&again).unwrap().prevent_sleep);
}

/// 远程控制时暂停隔空投送默认关（模板里没有这一项）；在菜单里打开时记下，带一段说明，之后只改值；
/// 文件被删掉重新生成时接着用
#[test]
fn pause_awdl_is_saved() {
    let tpl = template();
    assert!(!tpl.contains("pause_awdl"));
    assert!(!parse(&tpl).unwrap().pause_awdl);

    let mut doc: DocumentMut = tpl.parse().unwrap();
    put_pause_awdl(&mut doc, true);
    let text = doc.to_string();
    let note = pause_awdl_note();
    let note = note.lines().next().unwrap();
    let at = |s: &str| text.find(s).unwrap_or_else(|| panic!("missing {s:?}"));
    assert!(at(note) < at("pause_awdl = true"));
    assert!(at("pause_awdl = true") < at("[[relays]]"));
    assert!(parse(&text).unwrap().pause_awdl);

    put_pause_awdl(&mut doc, false);
    let text = doc.to_string();
    assert_eq!(text.matches(note).count(), 1);
    assert_eq!(text.matches("pause_awdl = ").count(), 1);
    assert!(!parse(&text).unwrap().pause_awdl);

    put_pause_awdl(&mut doc, true);
    let again = regenerate(Some(&doc.to_string())).unwrap().to_string();
    assert!(parse(&again).unwrap().pause_awdl);
}

/// 更新的设置默认是正式版、自动检查（模板里没有）；切换时记下，带说明，之后只改值；
/// 文件被删掉重新生成时接着用；拒绝认不出来的通道和加速源
#[test]
fn update_settings_are_saved() {
    use airhand_updater::Channel;
    let tpl = template();
    assert!(!tpl.contains("update_channel") && !tpl.contains("check_updates"));
    let s = parse(&tpl).unwrap();
    assert_eq!((s.update_channel, s.check_updates), (Channel::Stable, true));
    assert!(s.update_proxy.is_empty());

    let mut doc: DocumentMut = tpl.parse().unwrap();
    put_update_channel(&mut doc, Channel::Prerelease);
    put_update_proxy(&mut doc, "https://example.org/gh/");
    put_check_updates(&mut doc, false);
    let text = doc.to_string();
    let at = |s: &str| text.find(s).unwrap_or_else(|| panic!("missing {s:?}"));
    assert!(
        at(update_channel_note().lines().next().unwrap()) < at("update_channel = \"prerelease\"")
    );
    assert!(at("check_updates = false") < at("[[relays]]"));
    let s = parse(&text).unwrap();
    assert_eq!(
        (s.update_channel, s.check_updates),
        (Channel::Prerelease, false)
    );

    put_update_channel(&mut doc, Channel::Stable);
    let text = doc.to_string();
    assert_eq!(text.matches("update_channel = ").count(), 1);
    assert_eq!(parse(&text).unwrap().update_channel, Channel::Stable);

    put_update_channel(&mut doc, Channel::Prerelease);
    let again = parse(&regenerate(Some(&doc.to_string())).unwrap().to_string()).unwrap();
    assert_eq!(again.update_proxy, "https://example.org/gh/");
    assert_eq!(
        (again.update_channel, again.check_updates),
        (Channel::Prerelease, false)
    );

    assert!(parse(&format!("update_channel = 'beta'\n{tpl}")).is_err());
    assert!(parse(&format!("update_proxy = 'http://example.org'\n{tpl}")).is_err());
}

/// 被控端的身份、配对码、配对过的控制端：保存之后读得回来，文件被删掉重新生成时接着用
#[test]
fn security_state_roundtrip_and_survives_regeneration() {
    with_file(ONE, |file| {
        let one = relay("one:4433");
        let two = relay("two:4433");
        let a = one.choice.server.as_str();
        let b = two.choice.server.as_str();
        change(b, None, Some(&two)).unwrap();
        // Identical numeric codes and peer public keys must not merge entries.
        let code = |n| Reclaim {
            code: 123_456,
            secret: [n; 16],
        };
        let state = |n| PairingState {
            code: format!("48291{n}"),
            locked: n == 1,
            paired: vec![Paired {
                key: "cd".repeat(32),
                name: format!("DESIGN-PC-{n}"),
                since: 1_762_597_230_000,
            }],
        };
        for (server, n) in [(b, 2), (a, 1)] {
            save_security(server, &[n; 32], &state(n)).unwrap();
            save_code(server, Some(code(n))).unwrap();
        }
        assert!(save_security(a, &[2; 32], &state(2)).is_err());
        let first = store(&one);
        first.try_save(a, [7; 32]).unwrap();
        let disabled = HostRelay {
            enabled: false,
            ..one.clone()
        };
        change(a, Some(&one), Some(&disabled)).unwrap();
        let stale_writes = || {
            let before = read_text().unwrap();
            assert!(save_code(a, None).is_err());
            assert!(save_security(a, &[1; 32], &state(3)).is_err());
            assert!(first.try_save(a, [7; 32]).is_err());
            assert_eq!(read_text().unwrap(), before);
        };
        stale_writes();
        std::fs::remove_file(file).unwrap();
        save_lock_on_end(true).unwrap();
        let entries = saved();
        assert_eq!(entries.len(), 2);
        for (entry, relay, n) in [(&entries[0], &disabled, 1), (&entries[1], &two, 2)] {
            assert_eq!(&entry.relay, relay);
            assert_eq!(entry.code, Some(code(n)));
            assert_eq!(entry.security.key, Some([n; 32]));
            assert_eq!(entry.security.pairing, state(n));
        }
        change(a, Some(&disabled), Some(&one)).unwrap();
        assert_eq!(store(&one).load(a), Some([7; 32]));
        save_code(a, None).unwrap();
        let next = PairingState {
            code: "731205".into(),
            ..Default::default()
        };
        save_security(a, &[1; 32], &next).unwrap();
        let entries = saved();
        assert_eq!(entries[0].code, None);
        assert_eq!(entries[0].security.pairing, next);
        assert_eq!(entries[0].security.key, Some([1; 32]));
        change(a, Some(&one), None).unwrap();
        stale_writes();
        assert_eq!(saved()[0].code, Some(code(2)));
        assert_eq!(saved()[0].security.pairing, state(2));
        change(a, None, Some(&one)).unwrap();
        let entries = saved();
        assert_eq!(entries[1].security.key, None);
        assert_eq!(entries[1].security.pairing, PairingState::default());
        assert_eq!(store(&one).load(a), None);
    });
}

#[test]
fn host_edits_preserve_unknown_fields_without_interpreting_them() {
    let input = r#"
autostart = false
future_pref = { mode = "unknown" }
[[extension]]
name = "unknown"
[future_table]
flags = [true, false]
[[relays]]
# 我的服务器
server = "original:4433"
fingerprint = ""
enabled = true
future_relay = 1
[relays.code]
future_code = 2
[relays.host]
future_host = 3
[[relays.paired]]
key = "abababababababababababababababababababababababababababababababab"
future_peer = 4
"#;
    with_file(input, |_| {
        let server = "original:4433";
        let mut state = saved().remove(0).security.pairing;
        state.code = "482913".into();
        save_security(server, &[9; 32], &state).unwrap();
        save_code(server, None).unwrap();
        save_lock_on_end(true).unwrap();
        let new = relay("extra:4433");
        change(&new.choice.server, None, Some(&new)).unwrap();
        let restored = regenerate(Some(&read_text().unwrap())).unwrap();
        assert!(restored.to_string().contains("# 我的服务器"));
        assert!(parse(&restored.to_string()).unwrap().lock_on_end);
        let original: DocumentMut = input.parse().unwrap();
        for key in ["future_pref", "future_table", "extension"] {
            assert_eq!(restored[key].to_string(), original[key].to_string());
        }
        let t = &restored["relays"][0];
        assert_eq!(t["future_relay"].as_integer(), Some(1));
        assert_eq!(t["code"]["future_code"].as_integer(), Some(2));
        assert_eq!(t["host"]["future_host"].as_integer(), Some(3));
        assert_eq!(t["paired"][0]["future_peer"].as_integer(), Some(4));
    });
}

/// 文件被删掉后重新生成：保留服务器设置、控制码、开机自动启动
#[test]
fn regenerate_keeps_state() {
    let code = Reclaim {
        code: 654_321,
        secret: [9; 16],
    };
    let before = format!(
        r#"{ONE}[relays.code]
code = 654321
secret = "{}"
"#,
        secret::seal_reclaim("one:4433", &code.secret).unwrap()
    );

    assert!(validate_host(&before.replace("one:4433", "other:4433")).is_err());
    let after = regenerate(Some(&before)).unwrap().to_string();
    let (settings, hosts) = validate_host(&after).unwrap();
    let entries = hosts.relays;
    assert!(!settings.autostart);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].relay, relay("one:4433"));
    assert_eq!(entries[0].code, Some(code));
    assert!(after.lines().next().unwrap().starts_with("# Airhand"));

    // 仅首次创建使用默认配置，不把损坏的内容替换成默认配置。
    assert_eq!(regenerate(None).unwrap().to_string(), template());
    assert!(regenerate(Some("[[relays")).is_err());
}

/// macOS / Linux 的模板里没有 autostart（macOS 上有没有它表示是否已经按默认打开过登录时自动启动）。
/// 加上时带一段说明，排在文件开头的说明后面、[[relays]] 的说明前面；之后只改值
#[test]
#[cfg(not(windows))]
fn autostart_goes_after_the_header() {
    let tpl = template();
    let mut doc: DocumentMut = tpl.parse().unwrap();
    assert!(!doc.contains_key("autostart"));
    put_autostart(&mut doc, true);
    let text = doc.to_string();
    let note = autostart_note();
    let note = note.lines().next().unwrap();
    let first_line = tpl.lines().next().unwrap();
    let code_note = tpl
        .lines()
        .rev()
        .skip_while(|l| !l.starts_with("[[relays]]"))
        .skip(1)
        .take_while(|l| l.starts_with('#'))
        .last()
        .unwrap();
    let at = |s: &str| text.find(s).unwrap_or_else(|| panic!("missing {s:?}"));
    assert!(text.starts_with(first_line), "开头的说明不在第一行了");
    assert!(at(first_line) < at(note));
    assert!(at(note) < at("autostart = true"));
    assert!(at("autostart = true") < at(code_note));
    assert!(at(code_note) < at("[[relays]]"));
    // 空行隔开，不和前后的说明挤在一起
    assert!(text.contains(&format!("\n\n{note}")));
    assert!(text.contains(&format!("autostart = true\n\n{code_note}")));
    // 模板里原有的说明一行都不少
    for line in tpl.lines().filter(|l| !l.is_empty()) {
        assert!(text.contains(line), "少了 {line:?}");
    }
    assert!(parse(&text).unwrap().autostart);

    // 再改只改值，说明只有一份
    put_autostart(&mut doc, false);
    let text = doc.to_string();
    assert_eq!(text.matches(note).count(), 1);
    assert!(!parse(&text).unwrap().autostart);

    // 用户自己写了顶层设置：加在它后面，开头的说明不动
    let mine = tpl.replacen("\n\n", "\nlock_on_end = true\n\n", 1);
    let mut doc: DocumentMut = mine.parse().unwrap();
    put_autostart(&mut doc, true);
    let text = doc.to_string();
    assert!(text.starts_with(first_line));
    assert!(text.find("lock_on_end = ").unwrap() < text.find("autostart = true").unwrap());
    let s = parse(&text).unwrap();
    assert!(s.autostart);
    assert!(s.lock_on_end);
}

/// 真正的文件：
/// * 没有时按默认配置生成（macOS / Linux：目录 700、文件 600），保存的控制码读得回来；
/// * 运行中文件或目录被删掉后，恢复控制码以及手动编辑的字段。
#[test]
fn file_lifecycle() {
    use std::time::Instant;
    let _guard = file_test();
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("airhand");
    let file = dir.join(FILE_NAME);
    TEST_PATH.with(|p| *p.borrow_mut() = Some(file.clone()));
    let wait_for = |what: &str, ok: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ok() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    #[cfg(unix)]
    let mode = |p: &Path| {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p).unwrap().permissions().mode() & 0o777
    };

    // 第一次运行：目录和文件都没有
    ensure_file().unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), template());
    #[cfg(unix)]
    {
        assert_eq!(mode(&file), 0o600);
        assert_eq!(mode(&dir), 0o700);
    }

    let extension = "[extension]\nname = \"PC-482913\"\n";
    std::fs::write(&file, format!("{}{extension}", template())).unwrap();
    let code = Reclaim {
        code: 654_321,
        secret: [3; 16],
    };
    let server = ServerChoice::new(DEFAULT_SERVER, DEFAULT_SERVER_FP)
        .unwrap()
        .server;
    save_code(&server, Some(code)).unwrap();
    #[cfg(windows)]
    save_autostart(false).unwrap();
    let saved = read_text().unwrap();
    assert!(saved.contains(extension));
    assert_eq!(validate_host(&saved).unwrap().1.relays[0].code, Some(code));

    // A failed in-place edit must not evict the last good recovery snapshot.
    std::fs::write(&file, " \r\n").unwrap();
    keep_file();
    std::thread::sleep(KEEP_CHECK * 4);
    assert_eq!(read_text().as_deref(), Some(" \r\n"));
    assert_eq!(last().as_deref(), Some(saved.as_str()));
    std::fs::remove_file(&file).unwrap();
    wait_for("the file to be recreated", &|| file.exists());
    let text = read_text().unwrap();
    assert!(text.starts_with("# Airhand"));
    assert_eq!(validate_host(&text).unwrap().1.relays[0].code, Some(code));
    #[cfg(windows)]
    assert!(!parse(&text).unwrap().autostart);
    assert!(text.contains(extension));

    // 手动给设备起了个名字，然后整个目录被删掉
    let edited = text.replace(
        "name = \"PC-482913\"",
        "name = \"PC-482913\"\nalias = \"书房\"",
    );
    assert_ne!(edited, text);
    std::fs::write(&file, edited).unwrap();
    wait_for("the edit to be noticed", &|| {
        last().as_deref().is_some_and(|t| t.contains("书房"))
    });
    std::fs::remove_dir_all(&dir).unwrap();
    wait_for("the directory to be recreated", &|| file.exists());
    let saved = read_text().unwrap();
    assert!(saved.contains(&format!("{extension}alias = \"书房\"")));
    assert_eq!(validate_host(&saved).unwrap().1.relays[0].code, Some(code));
    #[cfg(unix)]
    {
        assert_eq!(mode(&file), 0o600);
        assert_eq!(mode(&dir), 0o700);
    }

    STOP_KEEPING.store(true, std::sync::atomic::Ordering::Relaxed);
    std::thread::sleep(KEEP_CHECK * 4);
    TEST_PATH.with(|p| *p.borrow_mut() = None);
    root.close().unwrap();
}

/// 被控端服务器地址：host:port，端口 1~65535，IPv6 写在方括号里。
#[test]
fn server_address_rules() {
    for ok in [
        "relay.example.com:4433",
        "127.0.0.1:1",
        "[2001:db8::1]:65535",
    ] {
        assert!(ServerChoice::new(ok, "").is_ok(), "{ok}");
    }
    for bad in [
        "",
        "relay.example.com",
        ":4433",
        "relay:",
        "relay:0",
        "relay:65536",
        "relay:+443",
        "relay:44a",
        "re lay:4433",
        "中转.example:4433",
        "2001:db8::1:4433",
        "[2001:db8::1:4433",
    ] {
        assert!(ServerChoice::new(bad, "").is_err(), "{bad}");
    }
    // 填的时候带了空白、指纹带冒号和大写：整理之后再用
    let c = ServerChoice::new(" RELAY.:04433 \n", &["AB"; 32].join(":")).unwrap();
    assert_eq!(c.server, "relay:4433");
    assert_eq!(c.fingerprint, "ab".repeat(32));
    assert_eq!(
        ServerChoice::new("relay:4433", " ").unwrap().fingerprint,
        ""
    );
    assert!(ServerChoice::new("relay:4433", "abcd").is_err());
    assert!(ServerChoice::new("relay:4433", "::").is_err());
    assert!(ServerChoice::new("relay", "").is_err());
}

#[test]
fn no_legacy_or_ambiguous_relay_records() {
    for legacy in [
        "server = 'old:4433'",
        "server_fp = ''",
        "[server_trust]\nserver = 'old:4433'\nfp = 'DO_NOT_LOG'",
        "[code]\ncode = 123456\nsecret = 'DO_NOT_LOG'",
        "[host]\nkey = 'DO_NOT_LOG'",
        "[[paired]]\nkey = 'DO_NOT_LOG'",
    ] {
        let error = checked_document(&format!("{EMPTY}{legacy}")).unwrap_err();
        assert!(!format!("{error:#}").contains("DO_NOT_LOG"));
    }
    let peer = format!("[[relays.paired]]\nkey = '{}'\n", "ab".repeat(32));
    for bad in [
        ONE.replace("server = 'one:4433'\n", ""),
        ONE.replace("fingerprint = ''\n", ""),
        ONE.replace("enabled = true\n", ""),
        ONE.replace("enabled = true", "enabled = 'true'"),
        ONE.replace("one:4433", "ONE:4433"),
        ONE.replace("fingerprint = ''", "fingerprint = 'DO_NOT_LOG'"),
        format!("{ONE}tofu = false"),
        format!("{ONE}tofu = 'DO_NOT_LOG'"),
        format!("{ONE}{}", ONE.split_once('\n').unwrap().1),
        format!("{ONE}{peer}{peer}"),
    ] {
        let error = checked_document(&bad).unwrap_err();
        assert!(!format!("{error:#}").contains("DO_NOT_LOG"));
    }
}

#[test]
fn relay_changes_require_the_opened_address_and_settings() {
    with_file(ONE, |_| {
        let one = relay("one:4433");
        let two = relay("two:4433");
        let server = one.choice.server.as_str();
        let mut invalid = one.clone();
        invalid.choice.fingerprint = "invalid".into();
        assert!(matches!(&relay_link(&invalid.choice).trust, Trust::Pinned(fp) if *fp == [0; 32]));
        assert!(change(server, Some(&one), Some(&invalid)).is_err());
        assert!(change(server, None, Some(&one)).is_err());
        assert!(change(server, Some(&one), Some(&two)).is_err());
        assert!(change(server, Some(&two), None).is_err());
        assert!(change("TWO:4433", None, Some(&two)).is_err());
        assert_eq!(read_text().unwrap(), ONE);

        // Another address was added while the first editor was open.
        change(&two.choice.server, None, Some(&two)).unwrap();
        let disabled = HostRelay {
            enabled: false,
            ..one.clone()
        };
        change(server, Some(&one), Some(&disabled)).unwrap();
        assert!(change(server, Some(&one), None).is_err());
        assert!(change(server, Some(&one), Some(&one)).is_err());
        let entries = saved();
        assert_eq!(entries[0].relay, disabled);
        assert_eq!(entries[1].relay, two);
        let request = RelayChange {
            server: server.to_owned(),
            expected: Some(disabled),
            replacement: None,
        };
        let json = serde_json::to_string(&request).unwrap();
        assert_eq!(serde_json::from_str::<RelayChange>(&json).unwrap(), request);
    });
}

#[test]
fn concurrent_editors_cannot_both_replace_the_same_snapshot() {
    with_file(ONE, |file| {
        let ready = std::sync::Barrier::new(2);
        let replace = |pin: &str| {
            TEST_PATH.with(|p| *p.borrow_mut() = Some(file.to_owned()));
            let original = relay("one:4433");
            let mut next = original.clone();
            next.choice.fingerprint = pin.repeat(32);
            ready.wait();
            change("one:4433", Some(&original), Some(&next)).is_ok()
        };
        let (first, second) = std::thread::scope(|scope| {
            let a = scope.spawn(|| replace("aa"));
            let b = scope.spawn(|| replace("bb"));
            (a.join().unwrap(), b.join().unwrap())
        });
        assert_ne!(first, second);
        let winner = if first { "aa" } else { "bb" };
        assert_eq!(saved()[0].relay.choice.fingerprint, winner.repeat(32));
    });
}

#[test]
fn relay_limit_includes_disabled_entries() {
    with_file(EMPTY, |_| {
        for i in 0..airhand_profile::MAX_RELAYS {
            let mut next = relay(&format!("host{i}:4433"));
            next.enabled = false;
            change(&next.choice.server, None, Some(&next)).unwrap();
        }
        let full = read_text().unwrap();
        let extra = relay("one:4433");
        assert!(change(&extra.choice.server, None, Some(&extra)).is_err());
        assert_eq!(read_text().unwrap(), full);
        assert!(checked_document(&format!("{full}{}", ONE.split_once('\n').unwrap().1)).is_err());
    });
}

#[cfg(target_os = "linux")]
#[test]
fn linux_hw_encoder_config_roundtrip() {
    let s = parse("relays = []\nhw_encoder = \"nvenc\"\nvaapi_device = \"/dev/dri/renderD128\"\n")
        .unwrap();
    assert_eq!(s.hw_encoder, HwEncoderPref::Nvenc);
    assert_eq!(s.vaapi_device.as_deref(), Some("/dev/dri/renderD128"));

    let s = parse("relays = []\nhw_encoder = \"VAAPI\"\n").unwrap();
    assert_eq!(s.hw_encoder, HwEncoderPref::Vaapi);

    let s = parse("relays = []\nhw_encoder = \"software\"\n").unwrap();
    assert_eq!(s.hw_encoder, HwEncoderPref::Software);

    let s = parse("relays = []\nhw_encoder = \"invalid\"\n").unwrap();
    assert_eq!(s.hw_encoder, HwEncoderPref::Auto);

    let regen = regenerate(Some(
        "relays = []\nhw_encoder = \"vaapi\"\nvaapi_device = \"/dev/dri/renderD128\"\n",
    ))
    .unwrap()
    .to_string();
    assert!(
        regen.starts_with("# Airhand"),
        "regenerated config must keep the file header banner first:\n{regen}"
    );
    let parsed = parse(&regen).unwrap();
    assert_eq!(parsed.hw_encoder, HwEncoderPref::Vaapi);
    assert_eq!(parsed.vaapi_device.as_deref(), Some("/dev/dri/renderD128"));
}
