//! 用活动网卡补全直连候选。系统访问中转或公网时选择的出口可能全在 VPN 上。

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, SocketAddr};

use airhand_proto::session::MAX_DIRECT_ADDRS;
use if_addrs::Interface;
use tracing::debug;

/// 系统枚举可能阻塞。枚举失败时照样发中转观察到的地址和路由选出的地址。
pub(super) async fn add(out: &mut Vec<SocketAddr>, local: SocketAddr, round: u32) {
    let interfaces = tokio::task::spawn_blocking(if_addrs::get_if_addrs)
        .await
        .map_err(std::io::Error::other)
        .and_then(|r| r);
    match interfaces {
        Ok(interfaces) => append(out, local, round, &interfaces),
        Err(e) => debug!(%e, "couldn't enumerate network interfaces for the direct path"),
    }
}

fn container_bridge(iface: &Interface) -> bool {
    let name = iface.name.as_str();
    // OrbStack 的 IPv4 地址本身无法识别；由同名网桥的 IPv6 前缀识别两者。
    if name.starts_with("bridge") {
        return matches!(iface.ip(), IpAddr::V6(ip) if ip.segments()[..3] == [0xfd07, 0xb51a, 0xcc66]);
    }
    let hex = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit());
    matches!(
        name,
        "docker0" | "docker_gwbridge" | "vEthernet (DockerNAT)"
    ) || name
        .strip_prefix("br-")
        .is_some_and(|id| id.len() == 12 && hex(id))
        || name.strip_prefix("veth").is_some_and(hex)
}

fn append(out: &mut Vec<SocketAddr>, local: SocketAddr, round: u32, interfaces: &[Interface]) {
    let containers: BTreeSet<_> = interfaces
        .iter()
        .filter(|iface| iface.is_oper_up() && container_bridge(iface))
        .map(|iface| &iface.name)
        .collect();
    let mut by_interface: BTreeMap<_, BTreeSet<SocketAddr>> = BTreeMap::new();
    for iface in interfaces.iter().filter(|i| i.is_oper_up()) {
        let ip = iface.ip().to_canonical();
        if ip.is_loopback() || !super::usable_ip(ip) || (ip.is_ipv6() && local.is_ipv4()) {
            continue;
        }
        by_interface
            .entry((
                containers.contains(&iface.name),
                iface.is_p2p(),
                &iface.name,
            ))
            .or_default()
            .insert(SocketAddr::new(ip, local.port()));
    }

    // 容器网桥排最后。其它接口仍然先各取一个地址，再取第二个，避免别名挤掉 VPN。
    let mut extra = Vec::new();
    for ((container, tunnel, _), addrs) in by_interface {
        for (ordinal, addr) in addrs.into_iter().enumerate() {
            extra.push((container, ordinal, tunnel, addr));
        }
    }
    extra.sort_unstable();
    let mut seen: BTreeSet<_> = out.iter().copied().collect();
    extra.retain(|&(.., addr)| seen.insert(addr));

    let room = MAX_DIRECT_ADDRS - out.len();
    if extra.len() > room {
        // 重试时继续轮换所有地址，不永久丢弃容器网络。跨过末尾时仍让本轮的容器地址排最后。
        let skip = u64::from(round.saturating_sub(1)) * room as u64 % extra.len() as u64;
        extra.rotate_left(skip as usize);
        extra.truncate(room);
    }
    extra.sort_by_key(|&(container, _, tunnel, _)| (container, tunnel));
    out.extend(extra.into_iter().map(|(.., addr)| addr));
}

#[cfg(test)]
mod tests {
    use super::*;
    use if_addrs::{IfAddr, IfOperStatus, Ifv4Addr, Ifv6Addr};
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    fn iface(name: &str, ip: &str) -> Interface {
        let addr = match ip.parse().unwrap() {
            IpAddr::V4(ip) => IfAddr::V4(Ifv4Addr {
                ip,
                netmask: Ipv4Addr::UNSPECIFIED,
                prefixlen: 0,
                broadcast: None,
            }),
            IpAddr::V6(ip) => IfAddr::V6(Ifv6Addr {
                ip,
                netmask: Ipv6Addr::UNSPECIFIED,
                prefixlen: 0,
                broadcast: None,
            }),
        };
        Interface {
            name: name.to_owned(),
            addr,
            index: None,
            oper_status: IfOperStatus::Up,
            is_p2p: false,
            #[cfg(windows)]
            adapter_name: name.to_owned(),
        }
    }

    #[test]
    fn a_vpn_default_route_still_offers_the_other_lan_interfaces() {
        let observed = "203.0.113.10:43000".parse().unwrap();
        let vpn = "10.8.0.2:5000".parse().unwrap();
        let mut out = vec![observed, vpn];
        let mut tunnel = iface("vpn", "10.8.0.2");
        tunnel.is_p2p = true;
        let interfaces = [
            tunnel,
            iface("ethernet", "192.168.50.4"),
            iface("ethernet", "::ffff:192.168.50.4"),
            iface("wifi", "fd00::4"),
            iface("wan", "203.0.113.10"),
        ];
        append(&mut out, "[::]:5000".parse().unwrap(), 1, &interfaces);
        assert_eq!(out[..2], [observed, vpn]);
        assert_eq!(out.len(), 5);
        for a in ["192.168.50.4:5000", "[fd00::4]:5000", "203.0.113.10:5000"] {
            assert!(out.contains(&a.parse().unwrap()));
        }
    }

    #[test]
    fn container_bridges_come_after_lan_and_tunnels_but_still_rotate_in() {
        let mut vpn = iface("utun4", "fd00::2");
        vpn.is_p2p = true;
        let mut interfaces = [
            iface("bridge100", "fd07:b51a:cc66::1"),
            iface("bridge100", "192.168.1.1"),
            iface("docker0", "172.17.0.1"),
            iface("br-012345abcdef", "172.18.0.1"),
            iface("vethabc1234", "10.0.0.1"),
            iface("vEthernet (DockerNAT)", "10.0.0.2"),
            iface("br-lan", "192.168.50.4"),
            iface("bridge0", "192.168.50.5"),
            vpn,
        ];
        let observed = "203.0.113.7:45000".parse().unwrap();
        let local = "[::]:5000".parse().unwrap();
        let mut first = vec![observed];
        append(&mut first, local, 1, &interfaces);
        assert_eq!(first.len(), MAX_DIRECT_ADDRS);
        assert_eq!(first[0], observed);
        assert_eq!(first[1].ip(), interfaces[6].ip());
        assert_eq!(first[2].ip(), interfaces[7].ip());
        assert_eq!(first[3].ip(), interfaces[8].ip());
        interfaces.reverse();
        let mut next = vec![observed];
        append(&mut next, local, 2, &interfaces);
        assert_eq!(next[..4], first[..4]);
        let offered: BTreeSet<_> = first.iter().chain(&next).map(SocketAddr::ip).collect();
        assert!(interfaces.iter().all(|i| offered.contains(&i.ip())));
    }

    #[test]
    fn ordinary_aliases_cannot_crowd_out_the_first_tunnel_address() {
        let mut vpn = iface("utun4", "fd00::2");
        vpn.is_p2p = true;
        let mut interfaces: Vec<_> = (1..=10)
            .map(|i| iface("eth0", &format!("192.168.50.{i}")))
            .collect();
        interfaces.push(vpn);
        interfaces.push(iface("docker0", "172.17.0.1"));
        let mut out = Vec::new();
        append(&mut out, "[::]:5000".parse().unwrap(), 1, &interfaces);
        assert_eq!(out.last(), Some(&"[fd00::2]:5000".parse().unwrap()));
        assert!(!out.contains(&"172.17.0.1:5000".parse().unwrap()));
    }

    #[test]
    fn a_container_alias_does_not_demote_a_real_interface() {
        let interfaces = [
            iface("docker0", "192.168.5.1"),
            iface("wan", "192.168.5.1"),
            iface("docker_gwbridge", "172.18.0.1"),
            iface("veth-office", "192.168.5.2"),
        ];
        let mut out = Vec::new();
        append(&mut out, "0.0.0.0:5000".parse().unwrap(), 1, &interfaces);
        let ips: Vec<_> = out.iter().map(SocketAddr::ip).collect();
        assert_eq!(
            ips,
            [interfaces[1].ip(), interfaces[3].ip(), interfaces[2].ip()]
        );
    }

    #[test]
    fn filters_inactive_interfaces_and_unusable_addresses_for_the_socket() {
        let mut down = iface("offline", "192.168.1.4");
        down.oper_status = IfOperStatus::Down;
        let mut interfaces = vec![down];
        for ip in [
            "0.0.0.0",
            "127.0.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "ff02::1",
            "fe80::1",
            "169.254.1.2",
            "fd00::2",
        ] {
            interfaces.push(iface("ethernet", ip));
        }
        let mut out = Vec::new();
        append(&mut out, "0.0.0.0:5000".parse().unwrap(), 1, &interfaces);
        let v4 = "169.254.1.2:5000".parse().unwrap();
        assert_eq!(out, [v4]);
        out.clear();
        append(&mut out, "[::]:5000".parse().unwrap(), 1, &interfaces);
        assert_eq!(out, [v4, "[fd00::2]:5000".parse().unwrap()]);
    }

    #[test]
    fn retries_rotate_overflow_without_filling_the_first_offer_with_aliases() {
        let mut interfaces: Vec<_> = (1..=12)
            .map(|n| iface("virtual", &format!("10.0.0.{n}")))
            .collect();
        let lan = "192.168.1.4:5000".parse().unwrap();
        interfaces.push(iface("ethernet", "192.168.1.4"));
        let observed = "203.0.113.7:45000".parse().unwrap();
        let route = "10.8.0.1:5000".parse().unwrap();
        let mut offered = BTreeSet::new();
        for round in 1..=3 {
            let mut out = vec![observed, route];
            append(&mut out, "[::]:5000".parse().unwrap(), round, &interfaces);
            assert_eq!(out.len(), MAX_DIRECT_ADDRS);
            assert_eq!(out[..2], [observed, route]);
            if round == 1 {
                assert!(out.contains(&lan));
            }
            offered.extend(out);
            interfaces.reverse();
        }
        assert_eq!(offered.len(), interfaces.len() + 2);
    }
}
