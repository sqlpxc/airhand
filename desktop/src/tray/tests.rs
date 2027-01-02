//! Pure menu snapshots only: no icon registration, system queries or actions.

use super::*;
use airhand_host::config::HostRelay;
use airhand_host::i18n::{self, Lang};
use airhand_host::status::{Controller, Permissions, RelayStatus, ServiceStatus};
use airhand_proto::signal::Peer;
use airhand_updater::UpdateProblem;

fn state() -> AppStatus {
    // Select an in-process language before tr! can consult the user's profile.
    i18n::set(Lang::En);
    AppStatus::default()
}

fn events(model: &Model) -> Vec<Event> {
    model.rows.iter().filter_map(Row::event).collect()
}

fn relay(server: &str, code: u32) -> RelayStatus {
    let mut r = RelayStatus::new(HostRelay {
        choice: ServerChoice::new(server, "").unwrap(),
        enabled: true,
    });
    r.code = Some(code);
    r
}

#[test]
fn lan_is_online_without_a_relay_and_never_exposes_addresses_or_pairing_on_hover() {
    let mut st = state();
    st.host.lan.settings.enabled = true;
    st.host.lan.server = ServerState::Connected;
    st.host.lan.addresses = vec!["192.168.1.2:4434".parse().unwrap()];
    st.host.lan.pairing = Some("123456".into());
    let model = Model::host(&st);
    assert!(model.online);
    assert!(model.tooltip.contains("LAN"));
    assert!(!model.tooltip.contains("192.") && !model.tooltip.contains("123"));
    assert!(
        !events(&model)
            .iter()
            .any(|event| matches!(event, Event::CopyCode(_)))
    );
    st.host.lan.settings.enabled = false;
    assert!(!Model::host(&st).online);
}

#[test]
fn background_shells_have_a_non_destructive_route_from_the_tray() {
    let mut st = state();
    st.host
        .terminals
        .push(airhand_link::host::terminal::LocalTerm {
            number: 42,
            name: "private-device".into(),
            relay: "a.example:443".into(),
            attached: false,
        });
    let model = Model::host(&st);
    assert!(!model.tooltip.contains("private-device"));
    assert!(matches!(
        events(&model).as_slice(),
        [
            Event::Open,
            Event::Navigate(Destination::Local),
            Event::Navigate(Destination::LocalTerminals),
            Event::Action(Action::KickAll)
        ]
    ));
    st.service = Some(ServiceStatus {
        connected: false,
        running: false,
        elsewhere: false,
        autostart: false,
    });
    assert!(
        !events(&Model::host(&st))
            .iter()
            .any(|event| { matches!(event, Event::Navigate(Destination::LocalTerminals)) })
    );
}

#[test]
fn only_a_live_host_can_offer_its_code_and_controllers() {
    let mut st = state();
    let server = "a.example:443";
    st.host.relays.push(relay(server, 123456));
    let connecting = Model::host(&st);
    assert!(!connecting.online);
    assert!(matches!(
        &events(&connecting)[..],
        [Event::Open, Event::Navigate(Destination::Local)]
    ));

    st.host.relays[0].server = ServerState::Connected;
    st.host.controllers.push(Controller {
        relay: server.into(),
        session_id: 1,
        peer: Peer {
            name: "guest".into(),
            ip: [127, 0, 0, 1].into(),
        },
        safety: None,
        terminal: false,
        files: false,
        application: false,
        extension: false,
        view_only: true,
    });
    let online = Model::host(&st);
    assert!(online.online && online.tooltip.contains("123 456"));
    assert!(matches!(
        &events(&online)[..],
        [
            Event::Open,
            Event::Navigate(Destination::Local),
            Event::CopyCode(code),
            Event::Action(Action::KickAll)
        ] if code.choice.server == server && code.current(&st).as_deref() == Some("123456")
    ));
    st.host.controllers[0].view_only = false;
    assert_ne!(online.tooltip, Model::host(&st).tooltip);
    let control = Model::host(&st).tooltip;
    st.host.controllers[0].files = true;
    assert_ne!(control, Model::host(&st).tooltip);
    st.host.controllers[0].files = false;

    st.host.lock_on_end = Some(true);
    st.service = Some(ServiceStatus {
        connected: false,
        running: false,
        elsewhere: false,
        autostart: true,
    });
    let mut stale = Model::host(&st);
    preferences(&mut stale.rows, &st, None);
    assert!(!stale.online && !stale.tooltip.contains("123 456"));
    assert!(
        events(&online)
            .iter()
            .any(|event| { matches!(event, Event::CopyCode(code) if code.current(&st).is_none()) })
    );
    assert!(matches!(
        &events(&stale)[..],
        [
            Event::Open,
            Event::Navigate(Destination::Local),
            Event::Action(Action::StartService)
        ]
    ));
    #[cfg(windows)]
    assert!(matches!(stale.rows.last(), Some(Check(_, true, None))));
}

#[test]
fn a_long_list_offers_every_copy_target_without_a_partial_tooltip() {
    let mut st = state();
    for i in 0..8 {
        let mut r = relay(&format!("relay-{i}.example:443"), 234567);
        r.server = ServerState::Connected;
        st.host.relays.push(r);
    }
    let model = Model::host(&st);
    assert!(!model.tooltip.contains("234 567"));
    let copies = events(&model)
        .into_iter()
        .filter(|e| matches!(e, Event::CopyCode(_)))
        .count();
    assert_eq!(copies, st.host.relays.len());
}

#[test]
fn copy_targets_survive_reordering_but_not_rotation_repinning_or_disconnect() {
    let mut st = state();
    let a = "a.example:443";
    let b = "b.example:443";
    let disabled = "disabled.example:443";
    st.host.relays = vec![relay(disabled, 111111), relay(a, 234567), relay(b, 234567)];
    for r in &mut st.host.relays {
        r.server = ServerState::Connected;
    }
    st.host.relays[0].relay.enabled = false;
    st.host.relays[0].pairing_locked = true;
    st.host.relays[2].pairing_locked = true;
    let model = Model::host(&st);
    assert!(model.online);
    assert!(!model.tooltip.contains(a) && !model.tooltip.contains(b));
    assert!(!model.tooltip.contains("234 567"));
    assert!(!model.tooltip.contains(disabled) && !model.tooltip.contains("111 111"));
    let actions = events(&model);
    let [
        Event::Open,
        Event::Navigate(Destination::Local),
        Event::CopyCode(first),
        Event::CopyCode(second),
        Event::Navigate(Destination::Local),
    ] = &actions[..]
    else {
        panic!("expected two copy actions and one pairing warning");
    };
    assert_eq!(first.choice.server, a);
    assert_eq!(second.choice.server, b);
    st.host.relays.reverse();
    assert_eq!(first.current(&st).as_deref(), Some("234567"));
    assert_eq!(second.current(&st).as_deref(), Some("234567"));

    st.host.relays[0].code = Some(345678);
    assert!(second.current(&st).is_none());
    assert!(first.current(&st).is_some());
    st.host.relays[0].code = Some(234567);
    st.host.relays[0].relay.choice.fingerprint = "ab".repeat(32);
    assert!(second.current(&st).is_none());
    st.host.relays[0].relay.choice.fingerprint.clear();
    st.host.relays[0].server = ServerState::Connecting;
    assert!(second.current(&st).is_none());
    st.host.relays[1].relay.enabled = false;
    assert!(first.current(&st).is_none());
    st.host.relays.clear();
    assert!(first.current(&st).is_none());
    let empty = Model::host(&st);
    assert!(!empty.online);
    assert!(empty.tooltip.contains("→"));
    assert!(matches!(
        &events(&empty)[..],
        [Event::Open, Event::Navigate(Destination::Local)]
    ));
}

#[test]
fn only_missing_permissions_have_shortcuts() {
    let mut st = state();
    for (screen, input) in [(false, false), (false, true), (true, false), (true, true)] {
        st.missing_permissions = (screen || input).then_some(Permissions { screen, input });
        let mut shortcuts = (false, false);
        for event in events(&Model::host(&st)) {
            if let Event::Action(Action::OpenPermission { pane }) = event {
                match pane {
                    PermissionPane::Screen => shortcuts.0 = true,
                    PermissionPane::Input => shortcuts.1 = true,
                }
            }
        }
        assert_eq!(shortcuts, (screen, input));
    }
    st.host.view_only = Some(true);
    st.missing_permissions = Some(Permissions {
        screen: false,
        input: true,
    });
    assert!(matches!(
        &events(&Model::host(&st))[..],
        [Event::Open, Event::Navigate(Destination::Local)]
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn linux_login_item_tracks_the_installed_package_only() {
    let mut st = state();
    let mut rows = Vec::new();
    preferences(&mut rows, &st, None);
    assert!(rows.is_empty());
    st.linux_autostart = Some(status::AutostartView {
        on: false,
        enabled: true,
        note: None,
    });
    preferences(&mut rows, &st, None);
    assert!(matches!(
        &rows[..],
        [Check(_, false, Some(Action::SetAutostart { on: true }))]
    ));
    rows.clear();
    st.linux_autostart = Some(status::AutostartView {
        on: false,
        enabled: false,
        note: Some("unavailable"),
    });
    preferences(&mut rows, &st, None);
    assert!(matches!(
        &rows[..],
        [Check(_, false, None), Button(_, Event::Navigate(_))]
    ));
}

#[cfg(windows)]
#[test]
fn user_autostart_is_available_without_a_service() {
    let mut st = state();
    st.user_autostart = Some(false);
    let mut rows = Vec::new();
    preferences(&mut rows, &st, None);
    assert!(matches!(
        &rows[..],
        [Check(_, false, Some(Action::SetAutostart { on: true }))]
    ));
}

#[cfg(windows)]
#[test]
fn tray_keeps_settings_and_quit_available_even_if_the_service_is_down() {
    let mut st = state();
    for service in [
        None,
        Some(ServiceStatus {
            connected: false,
            running: false,
            elsewhere: false,
            autostart: true,
        }),
    ] {
        st.service = service;
        let actions = events(&Model::new(&st, &UpdateStatus::default()));
        assert!(
            actions
                .iter()
                .any(|e| matches!(e, Event::Navigate(Destination::Settings)))
        );
        assert_eq!(
            actions.iter().filter(|e| matches!(e, Event::Quit)).count(),
            1
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn open_at_login_can_request_approval_only_after_installation() {
    use airhand_host::login_item::State;
    let mut st = state();
    let mut rows = Vec::new();
    st.login_item = Some(State::NotInstalled);
    preferences(&mut rows, &st, None);
    assert!(matches!(&rows[..], [Check(_, false, None)]));
    rows.clear();
    st.login_item = Some(State::NeedsApproval);
    preferences(&mut rows, &st, None);
    assert!(matches!(
        &rows[..],
        [Check(_, false, Some(Action::SetAutostart { on: true }))]
    ));
}

#[test]
fn checks_reflect_applied_settings_not_the_relay_or_a_pending_request() {
    let mut st = state();
    st.host.lock_on_end = Some(false);
    let mut rows = Vec::new();
    let mut awdl = AwdlView {
        on: true,
        busy: true,
        paused: false,
        problem: None,
    };
    preferences(&mut rows, &st, Some(awdl.clone()));
    assert!(matches!(
        &rows[..],
        [
            Check(_, false, Some(Action::SetLockOnEnd { on: true })),
            Check(_, true, None),
            Label(_)
        ]
    ));
    rows.clear();
    awdl.busy = false;
    awdl.problem = Some("missing");
    preferences(&mut rows, &st, Some(awdl));
    assert!(matches!(
        rows[1].event(),
        Some(Event::Action(Action::SetPauseAwdl { on: false }))
    ));
    assert!(matches!(
        rows[2].event(),
        Some(Event::Action(Action::RepairAwdl))
    ));
}

#[test]
fn updates_are_actionable_only_when_available_or_retryable() {
    i18n::set(Lang::En);
    let mut update = UpdateStatus::default();
    let release = Release {
        version: "1.2.3".into(),
        prerelease: false,
        page: String::new(),
        asset: Default::default(),
    };
    update.state = UpdateState::Available {
        release: release.clone(),
    };
    assert!(update_row(&update).is_none());
    update.enabled = true;
    assert!(matches!(
        update_row(&update),
        Some(Button(_, Event::Install { expected, manual: true })) if expected == release
    ));
    update.can_install = true;
    let saved = update_row(&update).unwrap();
    let mut replacement = release.clone();
    replacement.asset.sha256 = Some([42; 32]);
    update.state = UpdateState::Available {
        release: replacement.clone(),
    };
    assert_ne!(saved.target(), update_row(&update).unwrap().target());
    assert!(matches!(
        saved.event(),
        Some(Event::Install { expected, manual: false }) if expected == release
    ));
    assert!(matches!(
        update_row(&update),
        Some(Button(_, Event::Install { expected, manual: false })) if expected == replacement
    ));
    for (received, total, pct) in [(1, 0, "0%"), (1, 3, "33%"), (u64::MAX, 1, "100%")] {
        update.state = UpdateState::Downloading {
            release: release.clone(),
            received,
            total,
        };
        assert!(matches!(update_row(&update), Some(Label(text)) if text.ends_with(pct)));
    }
    update.state = UpdateState::Installing {
        release: release.clone(),
    };
    assert!(matches!(update_row(&update), Some(Label(_))));
    update.state = UpdateState::Failed {
        problem: UpdateProblem::NoPermission,
        release: Some(release.clone()),
    };
    assert!(matches!(
        update_row(&update),
        Some(Button(_, Event::Install { expected, manual: true })) if expected == release
    ));
    update.state = UpdateState::Failed {
        problem: UpdateProblem::Declined,
        release: Some(release.clone()),
    };
    assert!(matches!(
        update_row(&update),
        Some(Button(_, Event::Install { expected, manual: false })) if expected == release
    ));
}

#[test]
fn offline_icon_is_a_dimmed_copy_of_the_embedded_icon() {
    let icons = Icons::load(Ok).unwrap();
    assert_ne!(icons.online, icons.offline);
    assert_eq!(icons.online.dimensions(), icons.offline.dimensions());
    for (src, dst) in icons.online.pixels().zip(icons.offline.pixels()) {
        assert!(dst[0] == dst[1] && dst[1] == dst[2] && dst[3] <= src[3]);
    }
}
