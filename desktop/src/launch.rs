//! Launching a saved device never edits (or reads) the quick-connect form.
//! A session owns a snapshot, not an index into the recency-sorted device list.
use crate::ui::tr;
use crate::video_quality::negotiated;
pub use airhand_link::controller::policy::oriented;
use airhand_link::controller::{ConnectOptions, SessionInfo};
use airhand_link::{Problem, lan};
use airhand_profile::{Device, SessionDefaults, devices::ConnectionPreferences};
use airhand_proto::handshake::{ExtensionPosition, ExtensionResolution, RoutePolicy, SessionMode};
use airhand_proto::session::{Platform, QualitySettings, StreamView};

pub fn shortcut_modes() -> [(airhand_profile::ShortcutMode, &'static str); 3] {
    use airhand_profile::ShortcutMode::*;
    [
        (Off, tr("不接管", "Off")),
        (Fullscreen, tr("仅全屏", "Fullscreen")),
        (Focused, tr("画面聚焦时", "Focused")),
    ]
}

/// Saved devices have an OS label rather than the live session's platform.
/// Linux hosts can send just a distribution's PRETTY_NAME.
pub fn device_platform(os: &str) -> Option<Platform> {
    let os = os.to_ascii_lowercase();
    let has_word = |names: &[&str]| {
        os.split(|c: char| !c.is_ascii_alphabetic())
            .any(|word| names.contains(&word))
    };
    if has_word(&["ios", "ipad", "ipados", "iphone"]) {
        Some(Platform::Ios)
    } else if os.contains("android") {
        Some(Platform::Android)
    } else if [
        "linux", "ubuntu", "debian", "fedora", "centos", "red hat", "suse", "manjaro", "nixos",
        "pop!_os", "deepin", "kylin", "统信", "麒麟",
    ]
    .iter()
    .any(|name| os.contains(name))
        || has_word(&["arch", "mint", "uos", "rhel"])
    {
        Some(Platform::Linux)
    } else if has_word(&["mac", "macos", "macintosh", "darwin", "apple", "osx"])
        || os.contains("os x")
    {
        Some(Platform::Mac)
    } else if has_word(&["windows", "win"]) {
        Some(Platform::Windows)
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionMode {
    Control,
    Watch,
    Files,
    Terminal,
    Application,
    Extend,
}

impl ConnectionMode {
    pub const ALL: [Self; 6] = [
        Self::Control,
        Self::Watch,
        Self::Files,
        Self::Terminal,
        Self::Application,
        Self::Extend,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::Control => tr("远程控制", "Control"),
            Self::Watch => tr("仅观看", "View only"),
            Self::Files => tr("文件传输", "Files"),
            Self::Terminal => tr("终端", "Terminal"),
            Self::Application => tr("远程应用", "Remote app"),
            Self::Extend => tr("扩展屏", "Extend display"),
        }
    }

    pub fn has_audio(self) -> bool {
        matches!(self, Self::Control | Self::Watch | Self::Extend)
    }

    pub fn has_video(self) -> bool {
        !matches!(self, Self::Files | Self::Terminal)
    }

    /// Snapshot once, including when a known address was entered manually.
    /// A viewer may request control later; the access gate still starts closed.
    pub fn session_defaults(self, device: &Device, defaults: SessionDefaults) -> SessionDefaults {
        if matches!(self, Self::Control | Self::Watch) {
            device.session.resolve(defaults)
        } else {
            SessionDefaults {
                clipboard_sync: false,
                ..Default::default()
            }
        }
    }

    /// Saved OS names are only a hint for the menu. Unknown hosts (and the
    /// manual form) keep every action; the authenticated host decides support.
    pub fn offered(self, os: &str) -> bool {
        if self == Self::Files {
            return cfg!(any(windows, target_os = "macos"))
                && matches!(
                    device_platform(os),
                    None | Some(Platform::Windows | Platform::Mac)
                );
        }
        match device_platform(os) {
            Some(Platform::Ios) => self == Self::Watch,
            Some(Platform::Android) => matches!(self, Self::Control | Self::Watch),
            Some(Platform::Linux) => !matches!(self, Self::Application | Self::Extend),
            Some(Platform::Mac) => self != Self::Application,
            _ => true,
        }
    }
}

pub fn custom_size(width: &str, height: &str) -> Option<ExtensionResolution> {
    fn pixels(text: &str) -> Option<u32> {
        let text = text.trim();
        if !text.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        text.parse().ok()
    }
    let size = ExtensionResolution {
        width: pixels(width)?,
        height: pixels(height)?,
    };
    size.valid().then_some(size)
}

#[derive(Clone)]
pub struct SessionLaunch {
    pub device: Device,
    /// Resolved preferences for this window only. Never persist this over the
    /// device's sparse overrides, including after reconnecting.
    pub session: SessionDefaults,
    /// Last confirmed selection. Never persist transient stream generations.
    pub view: Vec<StreamView>,
    pub mode: ConnectionMode,
    pub route: RoutePolicy,
    /// This window's requested size. Never use the ordinary desktop's virtual
    /// display settings as an extension size or persist the local monitor size.
    pub extension_override: Option<ExtensionResolution>,
}

pub fn find_device<'a>(list: &'a [Device], server: &str, code: &str) -> Option<&'a Device> {
    list.iter().find(|d| d.matches_target(server, code))
}

/// Quick connect accepts a pasted address directly. An incomplete or invalid
/// address must never be interpreted as a control code on the selected relay.
pub fn manual_server<'a>(selected: &'a str, raw: &str) -> &'a str {
    if selected.is_empty() || raw.contains(['.', ':', '[', ']']) {
        lan::NAMESPACE
    } else {
        selected
    }
}

pub fn manual_key<'a>(selected: &'a str, raw: &str) -> Option<(&'a str, String)> {
    let server = manual_server(selected, raw);
    let code = if server == lan::NAMESPACE {
        lan::parse_address(raw).ok()?.to_string()
    } else {
        airhand_proto::parse_code(raw)?.to_string()
    };
    Some((server, code))
}

pub fn manual_target(
    devices: &[Device],
    server: &str,
    raw: &str,
    quality: QualitySettings,
    mut preferences: ConnectionPreferences,
) -> Result<Device, Problem> {
    let (server, code) = manual_key(server, raw).ok_or(Problem::InvalidCode)?;
    if server == lan::NAMESPACE {
        preferences.route = None;
    }
    // Even a manually typed address must respect a known device's pinned identity.
    let mut target = find_device(devices, server, &code)
        .cloned()
        .unwrap_or_else(|| Device {
            server: server.into(),
            code,
            ..Default::default()
        });
    if !target.valid_target() {
        return Err(Problem::InvalidCode);
    }
    target.quality = Some(quality);
    target.connection = preferences;
    Ok(target)
}

impl SessionLaunch {
    /// Consume on the first decoded picture, even in the background. Never
    /// steal focus later, toggle off an existing fullscreen or re-enter on retry.
    pub fn take_fullscreen(&mut self, foreground: bool, fullscreen: bool) -> bool {
        std::mem::take(&mut self.session.auto_fullscreen) && foreground && !fullscreen
    }

    /// Control is the default action, not part of the device's name.
    pub fn title(&self) -> String {
        let device = self.device.title();
        match self.mode {
            ConnectionMode::Control => device,
            mode => format!("{device} · {}", mode.title()),
        }
    }

    pub fn window_title(&self) -> String {
        format!("{} — Airhand", self.title())
    }

    pub fn audio_enabled(&self) -> bool {
        self.mode.has_audio() && self.device.connection.sound
    }

    fn extension_size(&self) -> ExtensionResolution {
        self.extension_override
            .unwrap_or_else(|| self.device.connection.extension.resolution())
    }

    /// Called only for an On report. A rejected or pending UI request is not
    /// a new default, and this snapshot is local to the session window.
    pub fn confirm_extension(
        &mut self,
        landscape: Option<bool>,
        position: Option<ExtensionPosition>,
    ) {
        if self.mode != ConnectionMode::Extend {
            return;
        }
        let (size, position) = airhand_link::controller::policy::confirmed_extension(
            self.extension_size(),
            self.device.connection.position,
            landscape,
            position,
        );
        if landscape.is_some() {
            self.extension_override = Some(size);
        }
        self.device.connection.position = position;
    }

    pub fn options(&self, pairing: Option<String>) -> ConnectOptions {
        let device = &self.device;
        let mut options = ConnectOptions {
            route: if device.is_lan() {
                RoutePolicy::Auto
            } else {
                self.route
            },
            resume: device.resume,
            host_key: device.host_key.clone(),
            pairing,
            audio: self.audio_enabled(),
            privacy: self.mode == ConnectionMode::Control && device.auto_privacy,
            mode: match self.mode {
                ConnectionMode::Control => SessionMode::Desktop,
                ConnectionMode::Watch => SessionMode::ViewOnly,
                ConnectionMode::Files => SessionMode::Files,
                ConnectionMode::Terminal => SessionMode::Terminal,
                ConnectionMode::Application => SessionMode::Application,
                ConnectionMode::Extend => SessionMode::Extension {
                    size: self.extension_size(),
                    position: device.connection.position,
                },
            },
            ..Default::default()
        };
        if self.mode != ConnectionMode::Files {
            let saved = device.quality.unwrap_or_default();
            let (codec, riv_video_mask) = negotiated(saved.codec);
            options.settings = QualitySettings {
                codec,
                riv_video_mask,
                draw_cursor: false,
                video_paused: false,
                ..saved
            }
            .sanitized();
            options.view.clone_from(&self.view);
        }
        options
    }
}

/// The service is scoped to the requested namespace. A response may only
/// supply credentials for that exact target; LAN has no relay grant.
pub fn check_session(device: &Device, info: &SessionInfo) -> Result<(), Problem> {
    if !device.matches_session_code(&info.code) || device.is_lan() != info.resume.is_none() {
        return Err(Problem::InvalidCode);
    }
    if device
        .host_key
        .as_ref()
        .is_some_and(|k| k != &info.host_key)
    {
        return Err(Problem::HostKeyChanged);
    }
    Ok(())
}

pub fn remember_device(
    list: &[Device],
    device: &Device,
    info: &SessionInfo,
    now: i64,
) -> Vec<Device> {
    // Do not overwrite an alias or defaults edited while the handshake was running.
    let mut updated = find_device(list, &device.server, &device.code)
        .unwrap_or(device)
        .clone();
    updated.name.clone_from(&info.host_name);
    updated.os.clone_from(&info.host_os);
    updated.resume = info.resume;
    updated.host_key = Some(info.host_key.clone());
    updated.last_used = now;
    std::iter::once(updated)
        .chain(list.iter().filter(|d| !d.same_target(device)).cloned())
        .take(airhand_profile::devices::MAX_DEVICES)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video_quality::{QualityEdit, fallback};
    use airhand_proto::session::Codec;

    fn launch() -> SessionLaunch {
        SessionLaunch {
            session: SessionDefaults::default(),
            view: Vec::new(),
            device: Device {
                code: "123456".into(),
                server: "a:1".into(),
                auto_privacy: true,
                resume: Some([7; 16]),
                host_key: Some("12".repeat(32)),
                ..Default::default()
            },
            mode: ConnectionMode::Control,
            route: RoutePolicy::Auto,
            extension_override: None,
        }
    }

    #[test]
    fn fullscreen_is_a_single_foreground_opportunity() {
        for (foreground, fullscreen, expect) in [
            (true, false, true),
            (true, true, false),
            (false, false, false),
        ] {
            let mut l = launch();
            assert!(!l.take_fullscreen(true, false));
            l.session.auto_fullscreen = true;
            assert_eq!(l.take_fullscreen(foreground, fullscreen), expect);
            assert!(!l.take_fullscreen(true, false));
        }
    }

    #[test]
    fn quick_connect_uses_scoped_overrides_without_flattening_them_into_defaults() {
        use airhand_profile::{MouseMode, ShortcutMode};
        let defaults = SessionDefaults {
            clipboard_sync: false,
            auto_fullscreen: true,
            mouse: MouseMode::Game,
            shortcuts: ShortcutMode::Fullscreen,
        };
        let mut saved = launch().device;
        saved.session.mouse = Some(MouseMode::Auto);
        saved.session.auto_fullscreen = Some(false);
        let quick = |server| {
            manual_target(
                std::slice::from_ref(&saved),
                server,
                "123456",
                Default::default(),
                Default::default(),
            )
            .unwrap()
        };
        let known = quick("a:1");
        assert_eq!(known.session, saved.session);
        for mode in [ConnectionMode::Control, ConnectionMode::Watch] {
            assert_eq!(
                mode.session_defaults(&known, defaults),
                SessionDefaults {
                    auto_fullscreen: false,
                    mouse: MouseMode::Auto,
                    ..defaults
                }
            );
            assert_eq!(mode.session_defaults(&quick("b:1"), defaults), defaults);
        }
        for mode in [
            ConnectionMode::Application,
            ConnectionMode::Extend,
            ConnectionMode::Terminal,
            ConnectionMode::Files,
        ] {
            let settings = mode.session_defaults(&quick("b:1"), defaults);
            assert!(!settings.auto_fullscreen && !settings.clipboard_sync);
            assert_eq!(settings.mouse, MouseMode::Auto);
        }
    }

    #[test]
    fn control_titles_only_name_the_device_and_other_modes_stay_identifiable() {
        let mut session = launch();
        session.device.name = "Office".into();
        assert_eq!(session.title(), "Office");
        assert_eq!(session.window_title(), "Office — Airhand");
        session.mode = ConnectionMode::Watch;
        assert_eq!(
            session.title(),
            format!("Office · {}", ConnectionMode::Watch.title())
        );
    }

    #[test]
    fn custom_size_uses_protocol_limits_and_only_overrides_extension_handshakes() {
        assert!(custom_size("320", "320").is_some());
        assert!(custom_size("8192", "4320").is_some());
        for (w, h) in [
            ("8192", "4321"),
            ("319", "720"),
            ("+320", "640"),
            ("1920", "1080.5"),
            ("", "720"),
            ("500", "8193"),
        ] {
            assert_eq!(custom_size(w, h), None);
        }
        let wide = custom_size(" 2560 ", "1080").unwrap();
        let portrait = oriented(wide, false);
        assert_eq!((portrait.width, portrait.height), (1080, 2560));
        assert_eq!(oriented(portrait, true), wide);
        let mut req = launch();
        req.extension_override = Some(portrait);
        assert_eq!(req.options(None).mode, SessionMode::Desktop);
        req.mode = ConnectionMode::Extend;
        assert!(
            matches!(req.options(None).mode, SessionMode::Extension { size, .. } if size == portrait)
        );
        assert_eq!(req.device.connection.extension.resolution().height, 1080);
    }

    #[test]
    fn extension_size_is_not_the_video_resolution_limit() {
        use airhand_profile::devices::ExtensionSize;
        let mut req = launch();
        req.mode = ConnectionMode::Extend;
        req.device.connection.extension = ExtensionSize::Portrait;
        req.device.connection.position = ExtensionPosition::Above;
        req.device.quality = Some(QualitySettings {
            max_short: 720,
            ..QualitySettings::default()
        });
        let opts = req.options(None);
        assert_eq!(
            opts.mode,
            SessionMode::Extension {
                size: ExtensionResolution {
                    width: 1080,
                    height: 1920
                },
                position: ExtensionPosition::Above,
            }
        );
        assert_eq!(opts.settings.max_short, 720);
        assert!(!opts.privacy);
    }

    #[test]
    fn reconnect_uses_confirmed_extension_without_changing_the_saved_device() {
        let mut req = launch();
        let original = req.device.clone();
        req.confirm_extension(Some(false), Some(ExtensionPosition::Above));
        assert!(req.device.connection == original.connection);
        assert!(req.extension_override.is_none());

        req.mode = ConnectionMode::Extend;
        req.confirm_extension(None, Some(ExtensionPosition::Left));
        assert!(req.extension_override.is_none());
        req.extension_override = custom_size("2560", "1080");
        req.confirm_extension(Some(false), None);
        req.confirm_extension(None, Some(ExtensionPosition::Below));
        req.confirm_extension(None, None);
        let opts = req.options(None);
        assert_eq!(
            opts.mode,
            SessionMode::Extension {
                size: custom_size("1080", "2560").unwrap(),
                position: ExtensionPosition::Below,
            }
        );
        assert_eq!(opts.resume, original.resume);
        assert_eq!(opts.host_key, original.host_key);
        assert_eq!(original.connection.position, ExtensionPosition::Right);
        assert!(req.device.connection.extension == original.connection.extension);
    }

    #[test]
    fn every_device_action_has_a_distinct_non_conflicting_handshake() {
        let mut launch = launch();
        for mode in ConnectionMode::ALL {
            launch.mode = mode;
            let o = launch.options(None);
            assert_eq!(o.privacy, mode == ConnectionMode::Control);
            assert_eq!(
                o.mode == SessionMode::ViewOnly,
                mode == ConnectionMode::Watch
            );
            assert_eq!(
                o.mode == SessionMode::Application,
                mode == ConnectionMode::Application
            );
            assert_eq!(
                matches!(o.mode, SessionMode::Extension { .. }),
                mode == ConnectionMode::Extend
            );
            assert_eq!(
                o.mode == SessionMode::Terminal,
                mode == ConnectionMode::Terminal
            );
            assert_eq!(o.mode == SessionMode::Files, mode == ConnectionMode::Files);
            assert_eq!(
                o.audio,
                !matches!(
                    o.mode,
                    SessionMode::Terminal | SessionMode::Application | SessionMode::Files
                )
            );
            let mut muted = launch.clone();
            muted.device.connection.sound = false;
            assert!(!muted.options(None).audio);
            assert_eq!(o.resume, Some([7; 16]));
        }
    }

    #[test]
    fn saved_device_platform_recognizes_host_labels_and_version_aliases() {
        for (os, platform) in [
            ("Windows 11 Pro 24H2", Platform::Windows),
            ("Win32", Platform::Windows),
            ("macOS 15.3.1", Platform::Mac),
            ("Mac OS X", Platform::Mac),
            ("Darwin 24.0", Platform::Mac),
            ("iOS 18.1", Platform::Ios),
            ("iPadOS 18", Platform::Ios),
            ("Apple iPhone", Platform::Ios),
            ("ANDROID 15", Platform::Android),
            ("Linux", Platform::Linux),
            ("Ubuntu 24.04.1 LTS", Platform::Linux),
            ("Pop!_OS 22.04", Platform::Linux),
            ("统信 UOS", Platform::Linux),
        ] {
            assert_eq!(device_platform(os), Some(platform), "{os}");
        }
        for os in ["", "unknown", "FreeBSD", "BIOS", "Darwinian", "Twin"] {
            assert_eq!(device_platform(os), None, "{os}");
        }
    }

    #[test]
    fn saved_device_actions_reflect_the_host_platform() {
        for mode in ConnectionMode::ALL {
            let supported =
                mode != ConnectionMode::Files || cfg!(any(windows, target_os = "macos"));
            assert_eq!(mode.offered(""), supported);
            assert_eq!(mode.offered("Windows 11"), supported);
        }
        assert_eq!(
            ConnectionMode::Files.offered("macOS 14"),
            cfg!(any(windows, target_os = "macos"))
        );
        for os in ["Android", "iOS 19", "Debian Linux"] {
            assert!(!ConnectionMode::Files.offered(os));
        }
        assert!(!ConnectionMode::Application.offered("macOS 14"));
        assert!(ConnectionMode::Extend.offered("macOS 14"));
        assert!(!ConnectionMode::Terminal.offered("Android 15"));
        assert!(!ConnectionMode::Control.offered("iPadOS 18"));
        assert!(ConnectionMode::Watch.offered("iPadOS 18"));
        assert!(!ConnectionMode::Extend.offered("ubuntu 24.04"));
        assert!(ConnectionMode::Terminal.offered("Ubuntu 24.04 LTS"));
        assert!(!ConnectionMode::Extend.offered("Fedora 42"));
        assert!(!ConnectionMode::Application.offered("Darwin"));
        assert!(ConnectionMode::Control.offered("Pop!_OS"));
    }

    #[test]
    fn file_mode_never_inherits_media_or_clipboard_from_an_active_desktop() {
        let mut l = launch();
        l.view = vec![StreamView::display(2)];
        l.device.connection.sound = true;
        l.device.session.clipboard_sync = Some(true);
        l.mode = ConnectionMode::Files;
        let defaults = l
            .mode
            .session_defaults(&l.device, SessionDefaults::default());
        assert!(!defaults.auto_fullscreen && !defaults.clipboard_sync);
        let options = l.options(None);
        assert!(!l.mode.has_video());
        assert!(!options.audio && !options.privacy && options.view.is_empty());
        assert_eq!(options.mode, SessionMode::Files);
        assert_eq!(options.host_key, l.device.host_key);
        assert_eq!(options.resume, l.device.resume);
    }

    #[test]
    fn manual_profile_does_not_leak_between_devices_or_relays() {
        let mut saved = launch();
        saved.device.quality = Some(QualitySettings {
            fps: 120,
            codec: Codec::H265,
            ..QualitySettings::default()
        });
        saved.device.connection.sound = false;
        let list = vec![saved.device.clone()];
        let submit = |server, code| {
            manual_target(
                &list,
                server,
                code,
                QualitySettings::default(),
                ConnectionPreferences::default(),
            )
        };
        let manual = submit("a:1", "123 456").unwrap();
        assert_eq!(manual.host_key, saved.device.host_key);
        assert!(manual.connection.sound);
        assert!(!list[0].connection.sound);
        assert!(!saved.options(None).audio);
        assert_eq!(manual.quality.unwrap().fps, QualitySettings::default().fps);
        assert_eq!(saved.options(None).settings.fps, 120);
        assert_eq!(
            saved.options(None).settings.codec,
            negotiated(Codec::H265).0
        );
        assert_eq!(list[0].quality.unwrap().codec, Codec::H265);
        let other = submit("b:1", "123456").unwrap();
        assert!(other.resume.is_none() && other.host_key.is_none() && !other.auto_privacy);
        assert!(submit("a:1", "0").is_err());
    }

    #[test]
    fn pasted_addresses_select_canonical_lan_targets_even_without_a_relay() {
        let relay = launch().device;
        let local = Device {
            server: lan::NAMESPACE.into(),
            code: "[fd12::9]:4434".into(),
            host_key: Some("45".repeat(32)),
            alias: Some("Studio".into()),
            ..Default::default()
        };
        let devices = [relay.clone(), local.clone()];
        let submit = |selected, raw| {
            manual_target(
                &devices,
                selected,
                raw,
                QualitySettings::default(),
                ConnectionPreferences {
                    sound: false,
                    route: Some(RoutePolicy::RelayOnly),
                    ..Default::default()
                },
            )
        };
        for selected in ["", "a:1", "another:5555"] {
            let saved = submit(selected, " \t[FD12:0::9]:4434\r\n").unwrap();
            assert!(saved.same_target(&local));
            assert_eq!(saved.title(), "Studio");
            assert_eq!(saved.host_key, local.host_key);
            assert_eq!(saved.connection.route, None);
            assert!(!saved.connection.sound);
            assert_eq!(saved.resume, None);
            assert!(submit(selected, "FD12::9").unwrap().same_target(&local));
            let first = submit(selected, "[fd12::9]:5555").unwrap();
            assert!(first.is_lan());
            assert!(first.host_key.is_none() && first.resume.is_none());
            assert_eq!(first.title(), "[fd12::9]:5555");
            assert_eq!(
                submit(selected, " 192.168.4.20 \n").unwrap().code,
                "192.168.4.20:4434"
            );
            let vpn = submit(selected, "100.101.102.103").unwrap();
            assert!(vpn.is_lan());
            assert_eq!(vpn.code, "100.101.102.103:4434");
            for bad in [
                "host.local:4434",
                "1.1.1.1",
                "100.63.255.255",
                "100.128.0.0",
                "10.0.0.5:0",
                "10.0.0.5:65536",
                "https://10.0.0.5",
                "123.456",
                "123:456",
                "10.1.2.3:4434\n123456",
                "[fe80::1]:4434",
            ] {
                assert!(submit(selected, bad).is_err(), "{bad}");
            }
        }
        assert!(submit("", "123456").is_err());
        let brokered = submit("a:1", "123 456").unwrap();
        assert_eq!(brokered.host_key, relay.host_key);
        assert_eq!(brokered.resume, relay.resume);
        assert_eq!(brokered.connection.route, Some(RoutePolicy::RelayOnly));
    }

    #[test]
    fn all_lan_modes_keep_identity_and_pairing_but_ignore_relay_only_policy() {
        let mut session = launch();
        session.route = RoutePolicy::RelayOnly;
        session.device.server = lan::NAMESPACE.into();
        session.device.code = "172.16.10.2:8800".into();
        session.device.resume = None;
        for mode in ConnectionMode::ALL {
            session.mode = mode;
            let mut brokered = launch();
            brokered.mode = mode;
            let first = session.options(Some("123456".into()));
            let retry = session.options(None);
            assert_eq!(first.pairing.as_deref(), Some("123456"));
            assert!(retry.pairing.is_none());
            for options in [first, retry] {
                assert_eq!(options.mode, brokered.options(None).mode);
                assert_eq!(options.route, RoutePolicy::Auto);
                assert_eq!(options.resume, None);
                assert_eq!(options.host_key, session.device.host_key);
                assert_eq!(options.audio, mode.has_audio());
                assert_eq!(options.privacy, mode == ConnectionMode::Control);
            }
        }
    }

    #[test]
    fn riv_negotiates_fresh_capabilities_and_falls_back_without_editing_preferences() {
        let mut saved = launch();
        saved.device.quality = Some(QualitySettings {
            codec: Codec::Riv,
            riv_video_mask: 0xff,
            ..QualitySettings::default()
        });
        let mut q = saved.options(None).settings;
        assert_eq!(q.codec, Codec::Riv);
        assert_eq!(q.riv_video_mask, airhand_player::riv_video_mask());
        assert!(!fallback(&mut q, Codec::H265));
        assert!(fallback(&mut q, Codec::Riv));
        assert_eq!((q.codec, q.riv_video_mask), (Codec::Riv, 0));
        assert!(fallback(&mut q, Codec::Riv));
        assert_eq!(q.codec, Codec::H264);
        assert_eq!(saved.device.quality.unwrap().codec, Codec::Riv);
        for codec in [Codec::AV1, Codec::AV1High] {
            QualityEdit::Codec(codec).apply(saved.device.quality.as_mut().unwrap());
            let q = saved.options(None).settings;
            assert_eq!((q.codec, q.riv_video_mask), (codec, 0));
        }
    }
}
