use super::*;

fn wifi() -> Network {
    Network {
        identity: "adapter/network/connection".into(),
        name: "Home".into(),
        interface: "WLAN".into(),
        ip: "192.168.1.20".parse().unwrap(),
        subnet: "192.168.1.0/24".into(),
        profile: Profile::Public,
        policy: Policy::Enabled,
    }
}

fn grant() -> Change {
    Change {
        expected: wifi(),
        port: 4434,
        allow: true,
    }
}

fn address(port: u16) -> SocketAddr {
    SocketAddr::new(wifi().ip, port)
}

#[derive(Default)]
struct Fake {
    network: Option<Network>,
    installed: Option<(Network, u16)>,
    read_error: bool,
    remove_error: bool,
}

impl Rules for Fake {
    fn networks(&self) -> Result<Vec<Network>> {
        ensure!(!self.read_error, "network list unavailable");
        Ok(self.network.clone().into_iter().collect())
    }

    fn remove(&mut self) -> Result<()> {
        ensure!(!self.remove_error, "cannot remove rule");
        self.installed = None;
        Ok(())
    }

    fn install(&mut self, network: &Network, port: u16) -> Result<()> {
        assert!(self.installed.is_none(), "old rule must be removed first");
        self.installed = Some((network.clone(), port));
        Ok(())
    }

    fn present(&self, network: &Network, port: u16) -> Result<bool> {
        Ok(self.installed == Some((network.clone(), port)))
    }
}

fn approved() -> (Manager, Fake) {
    let mut manager = Manager::default();
    let mut rules = Fake {
        network: Some(wifi()),
        ..Default::default()
    };
    let (status, result) = manager.update(&mut rules, true, &[address(4434)], Some(&grant()));
    assert!(result.unwrap());
    assert_eq!(status.unwrap().allowed, Some(address(4434)));
    assert_eq!(rules.installed, Some((wifi(), 4434)));
    (manager, rules)
}

#[test]
fn remote_scope_preserves_on_link_prefixes_within_allowed_ranges() {
    for (ip, prefix, expected) in [
        ("192.168.1.20", 24, "192.168.1.0/24"),
        ("172.20.21.1", 20, "172.20.16.0/20"),
        ("10.1.2.7", 31, "10.1.2.6/31"),
        ("100.64.0.0", 10, "100.64.0.0/10"),
        ("100.101.102.103", 24, "100.101.102.0/24"),
        ("100.127.255.255", 31, "100.127.255.254/31"),
        ("fd00:1::7", 64, "fd00:1::/64"),
    ] {
        assert_eq!(
            subnet(ip.parse().unwrap(), prefix).as_deref(),
            Some(expected)
        );
    }
    for (ip, prefix) in [
        ("10.0.0.1", 0),
        ("10.0.0.1", 7),
        ("172.16.1.2", 11),
        ("192.168.1.1", 15),
        ("192.168.1.1", 32),
        ("192.168.1.1", 255),
        ("100.63.255.255", 32),
        ("100.128.0.0", 32),
        ("100.64.0.1", 9),
        ("100.64.0.1", 33),
        ("8.8.8.8", 24),
        ("127.0.0.1", 8),
        ("fd00::1", 6),
        ("fd00::1", 128),
        ("fe80::1", 64),
        ("::ffff:192.168.1.2", 120),
    ] {
        assert!(subnet(ip.parse().unwrap(), prefix).is_none());
    }
}

#[test]
fn cgnat_host_route_requires_explicit_approval_on_the_bound_adapter() {
    let ip = "100.101.102.103".parse().unwrap();
    let vpn = Network {
        identity: "vpn/network/connection".into(),
        name: "Mesh".into(),
        interface: "VPN".into(),
        ip,
        subnet: subnet(ip, 32).unwrap(),
        ..wifi()
    };
    assert_eq!(vpn.subnet, "100.64.0.0/10");
    let mut rules = Fake {
        network: Some(vpn.clone()),
        ..Default::default()
    };
    let mut manager = Manager::default();
    let bound = [SocketAddr::new(ip, 4434)];
    let change = Change {
        expected: vpn.clone(),
        ..grant()
    };
    assert!(manager.update(&mut rules, true, &bound, None).1.unwrap());
    assert!(rules.installed.is_none());
    assert!(
        !manager
            .update(&mut rules, true, &[address(4434)], Some(&change))
            .1
            .unwrap()
    );
    assert!(rules.installed.is_none());
    assert!(
        manager
            .update(&mut rules, true, &bound, Some(&change))
            .1
            .unwrap()
    );
    assert_eq!(rules.installed, Some((vpn, 4434)));
    rules.network.as_mut().unwrap().identity = "other/network/connection".into();
    assert!(manager.update(&mut rules, true, &bound, None).1.unwrap());
    assert!(rules.installed.is_none());
}

#[test]
fn no_implicit_consent_or_tray_supplied_scope() {
    let mut manager = Manager::default();
    let mut rules = Fake {
        network: Some(wifi()),
        ..Default::default()
    };
    let addresses = [address(4434), "172.20.16.1:4434".parse().unwrap()];
    for profile in [Profile::Public, Profile::Private, Profile::Domain] {
        rules.network.as_mut().unwrap().profile = profile;
        assert!(
            manager
                .update(&mut rules, true, &addresses, None)
                .1
                .unwrap()
        );
        assert!(rules.installed.is_none());
    }
    rules.network = Some(wifi());
    let mut forged = grant();
    forged.expected.subnet = "*".into();
    for change in [
        forged,
        Change {
            port: 9999,
            ..grant()
        },
        Change {
            expected: Network {
                interface: "Ethernet".into(),
                ..wifi()
            },
            ..grant()
        },
        Change {
            expected: Network {
                profile: Profile::Private,
                ..wifi()
            },
            ..grant()
        },
    ] {
        assert!(
            !manager
                .update(&mut rules, true, &addresses, Some(&change))
                .1
                .unwrap()
        );
        assert!(rules.installed.is_none());
    }
    for policy in [Policy::Disabled, Policy::Restricted] {
        let expected = Network { policy, ..wifi() };
        rules.network = Some(expected.clone());
        let change = Change {
            expected,
            ..grant()
        };
        assert!(
            !manager
                .update(&mut rules, true, &addresses, Some(&change))
                .1
                .unwrap()
        );
        assert!(rules.installed.is_none());
    }
}

#[test]
fn network_changes_drop_consent_even_for_identical_ssid_ip_and_profile() {
    for network in [
        None,
        Some(Network {
            identity: "adapter/other/connection".into(),
            ..wifi()
        }),
        Some(Network {
            profile: Profile::Private,
            ..wifi()
        }),
        Some(Network {
            subnet: "192.168.0.0/23".into(),
            ..wifi()
        }),
    ] {
        let (mut manager, mut rules) = approved();
        rules.network = network;
        assert!(
            manager
                .update(&mut rules, true, &[address(4434)], None)
                .1
                .unwrap()
        );
        assert!(rules.installed.is_none());
        rules.network = Some(wifi());
        assert!(
            manager
                .update(&mut rules, true, &[address(4434)], None)
                .1
                .unwrap()
        );
        assert!(rules.installed.is_none());
    }
}

#[test]
fn follows_only_bound_ports_and_revokes_on_stop_or_manual_removal() {
    let (mut manager, mut rules) = approved();
    assert!(manager.update(&mut rules, true, &[], None).1.unwrap());
    assert!(rules.installed.is_none());
    assert!(
        manager
            .update(&mut rules, true, &[address(5555)], None)
            .1
            .unwrap()
    );
    assert_eq!(rules.installed, Some((wifi(), 5555)));
    let revoke = Change {
        allow: false,
        port: 5555,
        ..grant()
    };
    assert!(
        manager
            .update(&mut rules, true, &[address(5555)], Some(&revoke))
            .1
            .unwrap()
    );
    assert!(rules.installed.is_none());
    let (mut manager, mut rules) = approved();
    assert!(manager.update(&mut rules, false, &[], None).0.is_none());
    assert!(rules.installed.is_none());
    assert!(
        manager
            .update(&mut rules, true, &[address(4434)], None)
            .1
            .unwrap()
    );
    assert!(rules.installed.is_none());
    let (mut manager, mut rules) = approved();
    rules.installed = None; // Administrator removed it outside Airhand.
    for _ in 0..2 {
        assert!(
            manager
                .update(&mut rules, true, &[address(4434)], None)
                .1
                .unwrap()
        );
        assert!(rules.installed.is_none());
    }
}

#[test]
fn lost_network_snapshot_revokes_and_failed_cleanup_is_retried_when_off() {
    let (mut manager, mut rules) = approved();
    rules.read_error = true;
    let (status, result) = manager.update(&mut rules, true, &[address(4434)], None);
    assert!(result.is_err() && status.unwrap().failed);
    assert!(rules.installed.is_none());
    let (mut manager, mut rules) = approved();
    rules.remove_error = true;
    let (status, result) = manager.update(&mut rules, false, &[], None);
    assert!(result.is_err() && status.unwrap().failed);
    rules.remove_error = false;
    assert!(manager.update(&mut rules, false, &[], None).1.unwrap());
    assert!(rules.installed.is_none());
}
