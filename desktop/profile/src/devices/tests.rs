use super::*;
use airhand_proto::session::Codec;

fn device(code: &str, last_used: i64) -> Device {
    Device {
        connection: ConnectionPreferences::default(),
        session: Default::default(),
        server: "a:4433".into(),
        code: code.into(),
        alias: None,
        name: format!("PC-{code}"),
        os: "Windows 11".into(),
        resume: Some([7; 16]),
        last_used,
        quality: Some(QualitySettings {
            fps: 60,
            bitrate_kbps: 8000,
            max_short: 1080,
            adaptive: true,
            codec: Codec::H265,
            draw_cursor: false,
            video_paused: false,
            riv_video_mask: 0,
        }),
        mouse: Some("game".into()),
        swap_ctrl_command: true,
        auto_privacy: true,
        auto_host_mute: true,
        view_style: Some(ViewStyle::Native),
        virtual_layout: vec![],
        virtual_display: Some(VirtualDisplaySettings {
            width: 2560,
            height: 1440,
            follow: false,
            scale: 125,
        }),
        host_key: Some("ab".repeat(32)),
    }
}

#[test]
fn virtual_layout_is_persisted_or_rejected_as_a_whole() {
    let mut d = device("482913", 1_762_597_230_000);
    let a = VirtualMonitor {
        settings: d.virtual_display.unwrap(),
        position: ExtensionPosition::Left,
    };
    let b = VirtualMonitor {
        settings: VirtualDisplaySettings {
            width: 1080,
            height: 1920,
            ..a.settings
        },
        position: ExtensionPosition::Above,
    };
    d.virtual_layout = vec![a, b];
    let json = serde_json::to_value(&d).unwrap();
    assert_eq!(json["virtualLayout"][1]["position"], "above");
    assert_eq!(serde_json::from_value::<Device>(json).unwrap(), d);
    d.virtual_layout.push(VirtualMonitor {
        settings: Default::default(),
        ..b
    });
    assert!(checked(vec![d]).unwrap()[0].virtual_layout.is_empty());
}

#[test]
fn same_code_on_two_servers_keeps_both_devices() {
    let a = device("123456", 1);
    let b = Device {
        server: "b:4433".into(),
        last_used: 2,
        ..a.clone()
    };
    assert_eq!(
        checked(vec![a.clone(), b.clone(), a.clone()]).unwrap(),
        vec![b, a]
    );
}

#[test]
fn lan_targets_are_canonical_and_cannot_carry_relay_credentials() {
    let mut local = Device {
        server: lan::NAMESPACE.into(),
        resume: None,
        name: String::new(),
        ..device("FD42:0::A", 20)
    };
    local.connection.route = Some(RoutePolicy::RelayOnly);
    local.connection.sound = false;
    assert!(!local.valid_target());
    let mut other_port = local.clone();
    other_port.code = "[fd42::a]:5555".into();
    other_port.host_key = Some("cd".repeat(32));
    let mut duplicate = local.clone();
    duplicate.code = "[fd42::a]:4434".into();
    duplicate.last_used = 1;
    let list = checked(vec![duplicate.clone(), local.clone(), other_port]).unwrap();
    assert_eq!(list.len(), 2);
    let stored = &list[0];
    assert!(stored.is_lan() && stored.valid_target());
    assert_eq!(stored.code, "[fd42::a]:4434");
    assert_eq!(stored.title(), stored.code);
    assert!(stored.matches_session_code(&duplicate.code));
    assert!(!stored.matches_session_code(&list[1].code));
    assert_eq!(stored.connection.route, None);
    assert!(!stored.connection.sound);
    assert!(!format!("{stored:?}").contains("fd42"));
    duplicate.host_key = list[1].host_key.clone();
    assert!(checked(vec![local.clone(), duplicate]).is_err());
    for code in ["123456", "example.org:4434", "8.8.8.8:4434", "10.0.0.1:0"] {
        local.code = code.into();
        assert!(checked(vec![local.clone()]).is_err());
    }
    local.code = "10.0.0.1:4434".into();
    local.resume = Some([1; 16]);
    assert!(!local.valid_target());
    assert!(checked(vec![local.clone()]).is_err());
    local.server = "relay:4433".into();
    assert!(!local.valid_target());
    assert!(checked(vec![local]).is_err());
}

#[test]
fn profile_roundtrip_and_unknown_mouse_modes() {
    let mut d = device("482913", 1_762_597_230_000);
    d.alias = Some("设计部".into());
    d.quality.as_mut().unwrap().codec = Codec::AV1High;
    d.connection.sound = false;
    let json = serde_json::to_value(&d).unwrap();
    assert_eq!(json["autoPrivacy"], true);
    assert_eq!(json["autoHostMute"], true);
    assert_eq!(json["connection"]["sound"], false);
    assert_eq!(serde_json::from_value::<Device>(json).unwrap(), d);
    for m in ["auto", "warp"] {
        let other = Device {
            mouse: Some(m.into()),
            ..d.clone()
        };
        assert_eq!(checked(vec![other]).unwrap()[0].mouse, None);
    }
}

#[test]
fn new_connections_follow_the_window_but_existing_fixed_caps_roundtrip() {
    let d = device("123456", 0);
    assert!(d.connection.auto_resolution);
    let mut json = serde_json::to_value(&d).unwrap();
    assert_eq!(json["connection"]["autoResolution"], true);
    json["connection"]
        .as_object_mut()
        .unwrap()
        .remove("autoResolution");
    let saved: Device = serde_json::from_value(json.clone()).unwrap();
    assert!(!saved.connection.auto_resolution);
    assert_eq!(saved.quality, d.quality);
    assert_eq!(serde_json::to_value(saved).unwrap(), json);
}

#[test]
fn stored_devices_require_explicit_credentials_and_connection_settings() {
    let d = device("123456", 0);
    for field in ["server", "hostKey", "resume", "connection", "virtualLayout"] {
        let mut json = serde_json::to_value(&d).unwrap();
        json.as_object_mut().unwrap().remove(field);
        assert!(serde_json::from_value::<Device>(json).is_err(), "{field}");
    }
    let unpaired = Device {
        host_key: None,
        resume: None,
        ..d
    };
    let json = serde_json::to_value(&unpaired).unwrap();
    assert_eq!(serde_json::from_value::<Device>(json).unwrap(), unpaired);
}

#[test]
fn display_preferences_roundtrip_and_ignore_bad_or_default_settings() {
    let mut d = device("123456", 0);
    d.view_style = Some(ViewStyle::LocalFit);
    let follow = VirtualDisplaySettings {
        width: 1440,
        height: 2560,
        follow: true,
        scale: 1,
    };
    d.virtual_display = Some(follow);
    let json = serde_json::to_value(&d).unwrap();
    assert_eq!(json["viewStyle"], "localFit");
    assert_eq!(json["virtualDisplay"]["scale"], 1);
    assert_eq!(serde_json::from_value::<Device>(json).unwrap(), d);
    assert_eq!(checked(vec![d.clone()]).unwrap(), [d.clone()]);

    // 只设置 Windows 缩放也要保留；两项都跟随主屏才是默认。
    d.virtual_display = Some(VirtualDisplaySettings {
        scale: 150,
        ..Default::default()
    });
    assert_eq!(checked(vec![d.clone()]).unwrap(), [d.clone()]);
    d.virtual_display = Some(VirtualDisplaySettings::default());
    assert!(
        checked(vec![d.clone()]).unwrap()[0]
            .virtual_display
            .is_none()
    );

    d.virtual_display = Some(VirtualDisplaySettings {
        scale: 120,
        ..follow
    });
    let list = checked(vec![d]).unwrap();
    assert_eq!(list[0].virtual_display, None);
}

#[test]
fn display_style_has_only_two_choices() {
    for style in [ViewStyle::LocalFit, ViewStyle::Native] {
        let value = serde_json::to_value(style).unwrap();
        assert!(value.is_string());
        assert_eq!(serde_json::from_value::<ViewStyle>(value).unwrap(), style);
    }
    assert!(serde_json::from_str::<ViewStyle>("\"zoom\"").is_err());
}

#[test]
fn checked_dedups_sorts_and_caps_without_hiding_invalid_credentials() {
    let mut list: Vec<Device> = (0..60)
        .map(|i| device(&format!("{}", 100_000 + i), i))
        .collect();
    list.push(device("100059", 1_000));
    let out = checked(list.clone()).unwrap();
    assert_eq!(out.len(), MAX_DEVICES);
    assert_eq!(out[0].code, "100059");
    assert_eq!(out[0].last_used, 1_000);
    let mut conflict = device("100059", 0);
    conflict.server = " A:04433 ".into();
    conflict.host_key = None;
    for bad in [device("012345", 5), device("12345", 5), conflict] {
        list.push(bad);
        assert!(checked(list.clone()).is_err());
        list.pop();
    }
}
