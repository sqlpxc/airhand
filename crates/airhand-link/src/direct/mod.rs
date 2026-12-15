//! 直连：在中转之外再打通一条两端之间的路（协议见 `airhand_proto` 的"直连"）。
//!
//! * [`Punch`]（`socket`）：连中转的那个 UDP socket 也用来打洞（同一个本地端口，NAT 映射可能不同）；
//! * `tls`：直连的 QUIC 配置和证书。两端各有一张临时生成的自签名证书，指纹在加密的控制通道上交换
//!   （`DirectOffer::cert`），TLS 双向认证只认它：握手完成时就知道对面是谁，中间人冒充不了任何一边
//!   （和 WebRTC 把 DTLS 证书的指纹放进信令里一样）；
//! * 直连上对方的流和数据报由 [`crate::lanes::accept_direct`] 交给会话，和中转上来的放在一起合并（`crate::merge`）；
//! * 本端往哪条路发由会话的 [`Paths`] 决定：直连通了接上去（控制通道每一帧、Ping / Pong / 确认两条路都发），
//!   断了拿下来；
//! * 候选地址两种地址族都给（[`candidates`]）：同一 socket 可以通过同一中转的 A、AAAA 两个地址分别观察映射。中转走 IPv4 时
//!   两端也能用公网 IPv6 直连：IPv6 一般没有 NAT，打洞只是让两边的防火墙放行，IPv4 打不通（对称 NAT、运营商级 NAT）时往往通；
//! * 画面、声音走哪条路由被控端决定（[`Paths::media`]，`select` 里的规则）：它在两条路上各发探测
//!   （`HostDatagram::Probe`），控制端从同一条路弹回来（见 [`crate::controller::HostReceiver`]）；
//! * [`host`]：被控端这边（[`DirectHub`]：一条服务器连接上接受直连；每个会话一个任务：发候选地址、打洞、换路）；
//!   [`controller`]：控制端这边（回答候选地址、发起连接、弹回探测）。
//!
//! 直连断了（换了网络、NAT 的映射变了）会话照常在中转上继续：控制通道中转上本来就有完整的一份，
//! 画面由被控端改回中转、编一个关键帧。之后被控端再发一轮候选地址，通了就接着用。

pub mod controller;
pub mod host;
mod interfaces;
pub mod select;
mod socket;
pub(crate) mod tls;

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::num::{NonZeroU16, NonZeroU32};

use airhand_proto::Role;
use airhand_proto::session::MAX_DIRECT_ADDRS;
use quinn::{Connection, Endpoint};

pub use crate::lanes::Via;
pub use crate::paths::Paths;
pub use host::{DirectHub, HostLink};
pub use socket::Punch;
pub(crate) use socket::bind;

/// 两个角色各有一条到中转的连接，同时运行时不能抢同一个 UDP 端口。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DirectConfig {
    /// macOS：两个角色共用的首选网络接口名。每次重连重新查索引。
    pub interface: Option<String>,
    pub host: Option<PortMapping>,
    pub controller: Option<PortMapping>,
}

/// 一个角色这次连接所用的 UDP 设置。固定端口占用时，仍在选定接口上试自动端口。
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Binding {
    pub mapping: Option<PortMapping>,
    pub interface: Option<NonZeroU32>,
}

impl DirectConfig {
    pub(crate) async fn binding(&self, role: Role) -> Binding {
        let mapping = match role {
            Role::Host => self.host,
            Role::Controller => self.controller,
            Role::Observe | Role::Unknown(_) => None,
        };
        let mut binding = Binding {
            mapping,
            interface: None,
        };
        if cfg!(target_os = "macos")
            && let Some(name) = &self.interface
        {
            match interfaces::index(name).await {
                Ok(index) => binding.interface = Some(index),
                Err(e) => {
                    tracing::warn!(interface = %name, "interface unavailable, using automatic routing and ports: {e}");
                    return Binding::default();
                }
            }
        }
        binding
    }
}

/// 管理员已设置的 UDP 转发。省略外部地址时假定公网端口与本机相同。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortMapping {
    local_port: NonZeroU16,
    public_addr: Option<SocketAddr>,
}

impl PortMapping {
    /// 只接受没有区域标识的单播地址。与从操作系统取得的候选一样，把 IPv4 映射地址规整成 IPv4。
    pub fn new(port: u16, public_addr: Option<SocketAddr>) -> Option<Self> {
        let local_port = NonZeroU16::new(port)?;
        // canonical 会丢掉作用域，须在规整地址之前检查。
        if matches!(public_addr, Some(SocketAddr::V6(v)) if v.scope_id() != 0) {
            return None;
        }
        let public_addr = public_addr.map(canonical);
        if let Some(addr) = public_addr
            && (addr.port() == 0
                || !usable_ip(addr.ip())
                || addr.ip().is_loopback()
                || matches!(addr.ip(), IpAddr::V4(ip) if ip.is_link_local()))
        {
            return None;
        }
        Some(Self {
            local_port,
            public_addr,
        })
    }

    pub fn local_port(self) -> u16 {
        self.local_port.get()
    }

    fn candidate(self, observed: SocketAddr, local: SocketAddr) -> Option<SocketAddr> {
        if local.port() != self.local_port.get() {
            return None;
        }
        let addr = canonical(
            self.public_addr
                .unwrap_or_else(|| SocketAddr::new(observed.ip(), self.local_port.get())),
        );
        (addr.port() != 0 && usable_ip(addr.ip()) && (addr.is_ipv4() || local.is_ipv6()))
            .then_some(addr)
    }
}

/// 问路由用的公网地址（[`route_ip`]：UDP 的 connect 不发包，哪个公网地址都行）
const PUBLIC_V4: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 53);
const PUBLIC_V6: SocketAddr = SocketAddr::new(
    IpAddr::V6(Ipv6Addr::new(0x2606, 0x4700, 0x4700, 0, 0, 0, 0, 0x1111)),
    53,
);

/// 每轮交换的候选地址包含中转看到的地址、系统选出的出口地址，以及其他活动网卡上的地址。
/// 中转观察到的保留 NAT 映射端口，所有本地地址用同一个 QUIC socket 的端口。
pub(crate) async fn candidates(
    endpoint: &Endpoint,
    punch: &Punch,
    relay: &Connection,
    observed: SocketAddr,
    round: u32,
) -> (Vec<SocketAddr>, u8) {
    let mut out = vec![canonical(observed)];
    let mut families = if out[0].is_ipv4() { 1 } else { 2 };
    let Ok(local) = endpoint.local_addr() else {
        return (out, families);
    };
    // 两个映射都保留中转看到的端口，不让虚拟网卡或同 IP 的本地端口挤掉它们。
    if let Some(other) = punch.mapped(endpoint).await
        && other.is_ipv4() != out[0].is_ipv4()
    {
        out.push(other);
        families = 3;
    }
    let binding = punch.binding();
    add_mappings(&mut out, binding.mapping, local);
    // 默认路由查出的源地址可能属于另一块网卡。
    if binding.interface.is_none() {
        for to in [canonical(relay.remote_address()), PUBLIC_V4, PUBLIC_V6] {
            if to.is_ipv6() && local.is_ipv4() {
                continue;
            }
            if let Some(ip) = route_ip(to) {
                let a = SocketAddr::new(ip, local.port());
                if !out.contains(&a) {
                    out.push(a);
                }
            }
        }
    }
    out.truncate(MAX_DIRECT_ADDRS);
    interfaces::add(&mut out, local, round, binding.interface).await;
    (out, families)
}

/// 两个地址族的实际观察值都排在手动候选之前。手动候选不计入诊断的观察结果。
fn add_mappings(out: &mut Vec<SocketAddr>, mapping: Option<PortMapping>, local: SocketAddr) {
    let Some(mapping) = mapping else { return };
    for i in 0..out.len() {
        if let Some(addr) = mapping.candidate(out[i], local)
            && !out.contains(&addr)
        {
            out.push(addr);
        }
    }
}

/// 往 `to` 去时本机用哪个地址：UDP 的 connect 不发包，只是选好路由。没有路由、只有链路本地地址时为 `None`
fn route_ip(to: SocketAddr) -> Option<IpAddr> {
    let bind: SocketAddr = if to.is_ipv4() {
        (Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        (Ipv6Addr::UNSPECIFIED, 0).into()
    };
    let s = std::net::UdpSocket::bind(bind).ok()?;
    s.connect(to).ok()?;
    let ip = s.local_addr().ok()?.ip();
    usable_ip(ip).then_some(ip)
}

/// 可用的单播地址。IPv6 链路本地地址需要接收端自己的网卡作用域，不能直接交换。
pub(crate) fn usable_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => !(ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast()),
        IpAddr::V6(ip) => !(ip.is_unspecified() || ip.is_multicast() || ip.is_unicast_link_local()),
    }
}

/// IPv4 映射的 IPv6 地址（双栈的 socket 看到的 IPv4 对端）写成 IPv4
pub(crate) fn canonical(a: SocketAddr) -> SocketAddr {
    SocketAddr::new(a.ip().to_canonical(), a.port())
}

/// 对方的候选地址里本端用得上的：本端的 socket 说得了的地址族（双栈的两种都行，只有 IPv4 的只要 IPv4），
/// 不是 0.0.0.0、组播、广播，最多 [`MAX_DIRECT_ADDRS`] 个
pub(crate) fn usable(theirs: &[SocketAddr], endpoint: &Endpoint) -> Vec<SocketAddr> {
    let Ok(local) = endpoint.local_addr() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for &addr in theirs.iter().take(MAX_DIRECT_ADDRS) {
        let a = canonical(addr);
        if (a.is_ipv4() || local.is_ipv6())
            && a.port() != 0
            && usable_ip(a.ip())
            && !out.contains(&a)
        {
            out.push(a);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_missing_interface_does_not_advertise_stale_mappings_on_macos() {
        let cfg = DirectConfig {
            interface: Some("airhand-missing-interface".into()),
            host: PortMapping::new(40001, None),
            controller: PortMapping::new(40002, None),
        };
        for (role, port) in [(Role::Host, cfg.host), (Role::Controller, cfg.controller)] {
            let binding = cfg.binding(role).await;
            assert_eq!(binding.interface, None);
            if cfg!(target_os = "macos") {
                assert_eq!(binding.mapping, None);
            } else {
                assert_eq!(binding.mapping, port);
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn interface_also_applies_to_automatic_ports() {
        let cfg = DirectConfig {
            interface: Some("lo0".into()),
            ..Default::default()
        };
        let index = interfaces::index("lo0").await.unwrap();
        for role in [Role::Host, Role::Controller] {
            let binding = cfg.binding(role).await;
            assert_eq!(binding.interface, Some(index));
            assert_eq!(binding.mapping, None);
        }
    }

    #[test]
    fn forwarded_candidates_preserve_both_observations_and_deduplicate() {
        let local = "[::]:40000".parse().unwrap();
        let v4 = "192.0.2.1:41001".parse().unwrap();
        let v6 = "[2001:db8::1]:41002".parse().unwrap();
        let mapped = "[2001:db8::1]:40000".parse().unwrap();
        let mut addrs = vec![v6, v4];
        add_mappings(&mut addrs, PortMapping::new(40000, None), local);
        assert_eq!(addrs, [v6, v4, mapped, "192.0.2.1:40000".parse().unwrap()]);

        let mut explicit = vec![v4, v6];
        add_mappings(&mut explicit, PortMapping::new(40000, Some(mapped)), local);
        assert_eq!(explicit, [v4, v6, mapped]);
        add_mappings(&mut explicit, PortMapping::new(40000, Some(v6)), local);
        assert_eq!(explicit, [v4, v6, mapped]);
    }

    #[test]
    fn mapping_uses_the_bound_port_and_keeps_address_families_compatible() {
        let seen = "203.0.113.1:45000".parse().unwrap();
        let local = "0.0.0.0:42001".parse().unwrap();
        let mapping = PortMapping::new(42001, None).unwrap();
        assert_eq!(
            mapping.candidate(seen, local),
            Some("203.0.113.1:42001".parse().unwrap())
        );
        assert_eq!(
            mapping.candidate(seen, "0.0.0.0:42002".parse().unwrap()),
            None
        );
        let public = "[2001:db8::1]:42003".parse().unwrap();
        let v6 = PortMapping::new(42001, Some(public)).unwrap();
        assert_eq!(v6.candidate(seen, local), None);
        assert_eq!(
            v6.candidate(seen, "[::]:42001".parse().unwrap()),
            Some(public)
        );
        assert!(PortMapping::new(0, None).is_none());
        let v4 =
            PortMapping::new(42001, Some("[::ffff:192.0.2.1]:42003".parse().unwrap())).unwrap();
        assert_eq!(
            v4.candidate(seen, local),
            Some("192.0.2.1:42003".parse().unwrap())
        );
        for addr in [
            "0.0.0.0:1",
            "[::1]:80",
            "192.0.2.1:0",
            "224.0.0.1:42",
            "[fe80::1%2]:10",
            "[2001:db8::1%2]:10",
            "[::ffff:127.0.0.1]:42",
        ] {
            assert!(PortMapping::new(42001, Some(addr.parse().unwrap())).is_none());
        }
    }

    #[test]
    fn mapped_addresses_are_canonical() {
        let mapped: SocketAddr = "[::ffff:203.0.113.9]:5000".parse().unwrap();
        assert_eq!(canonical(mapped), "203.0.113.9:5000".parse().unwrap());
        let v6: SocketAddr = "[2001:db8::1]:5000".parse().unwrap();
        assert_eq!(canonical(v6), v6);
    }
}
