//! Shared per-user profile edits across console windows.

use super::*;
use std::sync::Barrier;

#[test]
fn reconnect_reads_the_latest_route_only_for_the_same_authenticated_target() {
    use RoutePolicy::{Auto, PreferDirect, RelayOnly};

    let dir = TempDir::new().unwrap();
    let mut app = open(&dir);
    app.set_server("relay:4433", &"11".repeat(32)).unwrap();
    let mut target = device("123456");
    target.connection.route = Some(Auto);
    app.save_devices(vec![target.clone()]).unwrap();
    let route = |d: &Device| app.reconnect_route(d, Auto);

    let mut editor = open(&dir);
    editor.set_server("other:1", &"22".repeat(32)).unwrap();
    editor.set_default_route(RelayOnly).unwrap();
    let mut saved = target.clone();
    saved.resume = Some([9; 16]);
    saved.connection.route = Some(PreferDirect);
    editor.save_devices(vec![saved.clone()]).unwrap();
    assert_eq!(route(&target), PreferDirect);
    assert_eq!(app.server, "relay:4433");
    assert_eq!(app.fingerprint, "11".repeat(32));
    assert_eq!(app.devices, [target.clone()]);
    assert_eq!(app.route, Auto);

    let mut other = target.clone();
    other.server = "other:1".into();
    assert_eq!(route(&other), RelayOnly);
    assert_eq!(route(&device("654321")), RelayOnly);
    saved.connection.route = None;
    editor.save_devices(vec![saved.clone()]).unwrap();
    assert_eq!(route(&target), RelayOnly);
    editor.save_devices(Vec::new()).unwrap();
    assert_eq!(route(&target), RelayOnly);

    // A backup may re-add the target without credentials; it can then be
    // paired with a different host while the original session is still open.
    saved.resume = None;
    saved.host_key = None;
    saved.connection.route = Some(PreferDirect);
    editor.save_devices(vec![saved.clone()]).unwrap();
    assert_eq!(route(&saved), RelayOnly);
    assert_eq!(route(&target), RelayOnly);
    saved.host_key = Some("cd".repeat(32));
    editor.save_devices(vec![saved.clone()]).unwrap();
    assert_eq!(route(&target), RelayOnly);
    assert_eq!(route(&saved), PreferDirect);
}

#[test]
fn relay_edits_and_quick_switches_share_one_persisted_revision() {
    let dir = TempDir::new().unwrap();
    let mut viewer = open(&dir);
    let seed = viewer.relays[0].clone();
    let mut editor = open(&dir);
    let home = Relay::new("Home", "home:4433", &"ab".repeat(32)).unwrap();
    editor.edit_relay(None, Some(home.clone())).unwrap();
    assert_eq!(editor.relay_revision, 1);
    assert!(viewer.edit_relay(Some(&seed), None).is_err());
    assert!(viewer.use_relay(&seed.server).is_err());
    assert!(viewer.relay_settings().is_err());
    assert!(viewer.refresh().unwrap());
    assert_eq!(viewer.relays, [seed.clone(), home.clone()]);
    assert_eq!(viewer.server, home.server);
    assert!(viewer.link().unwrap().pinned());
    viewer.use_relay(&seed.server).unwrap();
    assert_eq!(viewer.relay_revision, 2);
    assert_eq!(open(&dir).server, seed.server);
    assert!(!viewer.refresh().unwrap());
    assert!(editor.edit_relay(Some(&home), None).is_err());
    assert!(editor.refresh().unwrap());
    assert_eq!(editor.server, seed.server);
    editor.use_relay(" HOME:04433 ").unwrap();
    assert_eq!(editor.relay_revision, 3);
    assert_eq!(open(&dir).server, home.server);
    // Returning to the same selection is a no-op, not a conflicting write.
    editor.use_relay("home:4433").unwrap();
    assert_eq!(editor.relay_revision, 3);
    assert!(viewer.refresh().unwrap());
    let renamed = Relay {
        name: "Lab".into(),
        ..home.clone()
    };
    editor
        .edit_relay(Some(&home), Some(renamed.clone()))
        .unwrap();
    assert!(viewer.refresh().unwrap());
    // A refresh does not reauthorize a stale editor's original entry.
    assert!(viewer.edit_relay(Some(&home), None).is_err());
    viewer.edit_relay(Some(&renamed), None).unwrap();
    assert_eq!(viewer.server, seed.server);
    assert_eq!(viewer.fingerprint, seed.fingerprint);
    assert!(editor.link_for(&home.server).is_err());
    assert!(editor.refresh().unwrap());
    assert_eq!(editor.relays, [seed]);
    assert_eq!(
        editor.store.expected(&home.server).unwrap(),
        Some([0xab; 32])
    );
}

#[test]
fn concurrent_first_opens_and_competing_device_edits_are_serialized() {
    let dir = TempDir::new().unwrap();
    let barrier = Barrier::new(2);
    let (mut a, mut b) = std::thread::scope(|scope| {
        let other = scope.spawn(|| {
            barrier.wait();
            open(&dir)
        });
        barrier.wait();
        (open(&dir), other.join().unwrap())
    });
    assert_eq!(a.identity.public(), b.identity.public());
    assert!(a.devices.is_empty() && b.devices.is_empty());
    std::thread::scope(|scope| {
        let other = scope.spawn(|| {
            barrier.wait();
            b.save_devices(vec![device("123456")]).is_ok()
        });
        barrier.wait();
        let won = a.save_devices(vec![device("654321")]).is_ok();
        assert_ne!(won, other.join().unwrap());
    });
    a.refresh().unwrap();
    b.refresh().unwrap();
    assert_eq!(a.devices, b.devices);
    assert_eq!(a.devices, open(&dir).devices);
}

#[test]
fn refreshed_windows_preserve_device_preferences_and_cannot_change_host_keys() {
    let dir = TempDir::new().unwrap();
    let mut first = open(&dir);
    let mut second = open(&dir);
    let mut old = device("123456");
    old.connection.sound = false;
    old.connection.route = Some(airhand_proto::handshake::RoutePolicy::RelayOnly);
    first.save_devices(vec![old.clone()]).unwrap();
    assert!(second.save_devices(Vec::new()).is_err());
    assert!(second.refresh().unwrap());
    assert!(!second.refresh().unwrap());
    let mut change = second.devices[0].clone();
    change.server = " RELAY:04433 ".into();
    change.alias = Some("updated".into());
    second
        .save_devices(vec![change.clone(), device("654321")])
        .unwrap();
    assert!(first.save_devices(Vec::new()).is_err());
    assert!(first.refresh().unwrap());
    assert!(first.devices[0].connection == old.connection);
    assert_eq!(first.devices[0].alias, change.alias);
    assert!(first.devices[1].connection == devices::ConnectionPreferences::default());
    for key in [None, Some("de".repeat(32))] {
        change.host_key = key;
        assert!(second.save_devices(vec![change.clone()]).is_err());
    }
    assert_eq!(open(&dir).devices, first.devices);
}

#[test]
fn session_defaults_and_sparse_device_choices_survive_concurrent_windows() {
    let dir = TempDir::new().unwrap();
    let mut editor = open(&dir);
    let mut stale = open(&dir);
    let mut d = device("123456");
    d.session.clipboard_sync = Some(true);
    d.session.mouse = Some(MouseMode::Desktop);
    editor.save_devices(vec![d.clone()]).unwrap();
    let defaults = SessionDefaults {
        clipboard_sync: false,
        auto_fullscreen: true,
        mouse: MouseMode::Game,
        shortcuts: ShortcutMode::Fullscreen,
    };
    editor.set_session_defaults(defaults).unwrap();
    assert!(
        stale
            .set_session_defaults(SessionDefaults::default())
            .is_err()
    );
    assert!(stale.refresh().unwrap());
    assert_eq!(stale.session_defaults, defaults);
    let effective = stale.devices[0].session.resolve(stale.session_defaults);
    assert_eq!(
        effective,
        SessionDefaults {
            clipboard_sync: true,
            mouse: MouseMode::Desktop,
            ..defaults
        }
    );
    d.session = SessionOverrides::default();
    editor.save_devices(vec![d]).unwrap();
    assert!(stale.refresh().unwrap());
    assert_eq!(
        stale.devices[0].session.resolve(stale.session_defaults),
        defaults
    );
    editor
        .set_session_defaults(SessionDefaults::default())
        .unwrap();
    assert!(stale.refresh().unwrap());
    assert_eq!(stale.session_defaults, SessionDefaults::default());
}

#[test]
fn default_route_refreshes_independently_and_rejects_stale_writes() {
    let dir = TempDir::new().unwrap();
    let mut a = open(&dir);
    let mut b = open(&dir);
    assert_eq!(a.route, RoutePolicy::Auto);
    a.set_default_route(RoutePolicy::RelayOnly).unwrap();
    assert!(b.set_default_route(RoutePolicy::PreferDirect).is_err());
    assert_eq!(b.route, RoutePolicy::Auto);
    b.set_server("relay:1", "").unwrap();
    assert!(b.refresh().unwrap());
    assert_eq!(b.route, RoutePolicy::RelayOnly);
    assert!(!b.refresh().unwrap());
    b.set_default_route(RoutePolicy::PreferDirect).unwrap();
    let again = open(&dir);
    assert_eq!(again.route, RoutePolicy::PreferDirect);
    assert_eq!(again.server, "relay:1");
    assert!(a.refresh().unwrap());
    assert_eq!(a.route, again.route);
}

#[test]
fn relay_reload_rejects_stale_writers_and_retains_pins_across_tofu_and_aba() {
    let dir = TempDir::new().unwrap();
    let mut a = open(&dir);
    let mut b = open(&dir);
    a.set_server("office:1", &"aa".repeat(32)).unwrap();
    assert!(b.set_server("different:1", "").is_err());
    assert!(b.refresh().unwrap());
    assert_eq!(b.server, "office:1");
    assert_eq!(b.remembered().unwrap(), None);
    assert!(b.link().unwrap().pinned());
    a.set_server("OFFICE:1", "").unwrap();
    assert!(b.refresh().unwrap());
    assert_eq!(b.remembered().unwrap(), Some("aa".repeat(32)));
    a.set_server("elsewhere:1", "").unwrap();
    a.use_relay("office:1").unwrap();
    assert!(b.set_server("office:1", &"cc".repeat(32)).is_err());
    assert_eq!(open(&dir).remembered().unwrap(), Some("aa".repeat(32)));
    a.set_server("office:1", &"bb".repeat(32)).unwrap();
    a.use_relay("elsewhere:1").unwrap();
    assert!(b.refresh().unwrap());
    assert_eq!(tofu(&b).load("office:1"), Some([0xbb; 32]));
}

#[test]
fn links_for_unselected_peers_share_canonical_trust_without_switching() {
    let dir = TempDir::new().unwrap();
    let mut a = open(&dir);
    a.set_server("office:4433", "").unwrap();
    a.set_server("[2001:DB8:0:0:0:0:0:1]:5555", &"aa".repeat(32))
        .unwrap();
    let mut b = open(&dir);
    let link = a.link_for(" OFFICE:04433 ").unwrap();
    assert_eq!(link.server, "office:4433");
    assert_eq!(a.server, "[2001:db8::1]:5555");
    assert_eq!(open(&dir).server, a.server);
    let Trust::FirstUse(store) = &link.trust else {
        panic!("expected TOFU")
    };
    store.try_save("OfFiCe:04433", [6; 32]).unwrap();
    b.use_relay("office:4433").unwrap();
    assert_eq!(b.remembered().unwrap(), Some("06".repeat(32)));
    // A UI snapshot alone cannot replace a stored pin.
    b.fingerprint = "07".repeat(32);
    assert!(b.link().is_err());
    b.use_relay("office:4433").unwrap();
    let ipv6 = b.link_for("[2001:DB8::1]:5555").unwrap();
    assert!(matches!(ipv6.trust, Trust::Pinned(fp) if fp == [0xaa; 32]));
    assert_eq!(ipv6.server, "[2001:db8::1]:5555");
    assert_eq!(b.server, "office:4433");
    assert_eq!(open(&dir).server, b.server);
    assert_eq!(tofu(&b).load(&ipv6.server), Some([0xaa; 32]));
    assert_eq!(tofu(&b).load("office:4433"), Some([6; 32]));
}

#[test]
fn refresh_fails_closed_on_identity_or_host_key_swap_and_forgotten_trust() {
    let dir = TempDir::new().unwrap();
    let mut a = open(&dir);
    a.set_server("relay:4433", "").unwrap();
    a.save_devices(vec![device("123456")]).unwrap();
    let old = tofu(&a);
    old.save(&a.server, [7; 32]);
    let mut b = open(&dir);
    b.save_devices(Vec::new()).unwrap();
    let mut replacement = device("123456");
    replacement.host_key = Some("ee".repeat(32));
    b.save_devices(vec![replacement]).unwrap();
    assert!(a.refresh().is_err());
    assert_eq!(a.devices[0].host_key, Some("ab".repeat(32)));
    b.save_devices(Vec::new()).unwrap();
    assert!(a.refresh().unwrap()); // an explicit removal is allowed
    b.store
        .edit(|s| {
            s.remembered.remove("relay:4433");
            Ok(())
        })
        .unwrap();
    assert!(a.refresh().is_err());
    assert!(a.remembered().is_err());
    assert_eq!(
        a.reconnect_route(&device("123456"), RoutePolicy::RelayOnly),
        RoutePolicy::RelayOnly
    );
    assert_eq!(old.load(&a.server), Some([0; 32]));
    b.store
        .edit(|s| {
            s.remembered.insert("relay:4433".into(), [7; 32]);
            s.key = *Identity::generate().private();
            Ok(())
        })
        .unwrap();
    assert!(a.refresh().is_err());
    assert_eq!(
        a.reconnect_route(&device("123456"), RoutePolicy::PreferDirect),
        RoutePolicy::PreferDirect
    );
    assert!(a.save_devices(vec![device("654321")]).is_err());
    assert!(a.set_server("another:1", "").is_err());
    assert!(a.link().is_err());
    assert_ne!(a.identity.public(), open(&dir).identity.public());
}
