//! 直连 socket 池和候选地址收集。
//!
//! 主 socket 是连中转的那一个（服务器已经观察过它的公网映射）；此外，我们为每块活动
//! 网卡（包括 VPN/PPP）再绑定一个独立 UDP socket，并在主网卡上多开几个本地端口。每个
//! socket 都有自己的 quinn endpoint、自己的 STUN 映射和打洞 listener；所有 socket 共享
//! 同一个 listener 注册表，所以从任意一个 socket 收到 peer-reflexive 打洞包都会立即
//! 被上层看到。

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};

use airhand_proto::session::{
    CandidateKind, DirectCandidate, DirectOffer, MAX_DIRECT_ADDRS, MAX_DIRECT_CANDIDATES, NatType,
};
use anyhow::{Context, Result};
use quinn::{Endpoint, ServerConfig};
use tokio::task::JoinSet;
use tracing::{debug, warn};

use super::interfaces::{self, InterfaceAddr};
use super::socket::{self, ListenerRegistry, Listening, Punch, Token};
use super::stun::{self, StunConfig, StunObservation};

/// 每个服务器连接最多额外开几个 UDP socket（每个都有自己的端口和 NAT 映射）。
pub(crate) const MAX_EXTRA_SOCKETS: usize = 6;
/// 同一个网卡上额外开几个端口，用于对称 NAT 的端口预测/随机探测。
const EXTRA_PORTS_PER_PRIMARY: usize = 2;
/// 每个本地 socket 最多同时问几个 STUN 服务器。
const MAX_STUN_PROBES_PER_SOCKET: usize = 4;

const PRIORITY_RELAY_OBSERVED: u32 = 10_000;
const PRIORITY_ALT_FAMILY: u32 = 9_500;
const PRIORITY_SERVER_REFLEXIVE: u32 = 9_000;
const PRIORITY_HOST: u32 = 8_000;

pub(crate) struct SocketSlot {
    pub index: u8,
    pub interface: Option<String>,
    pub local: SocketAddr,
    pub endpoint: Endpoint,
    pub punch: Punch,
}

/// 一个本地候选组（一个 socket/网卡的 STUN 探测结果和 NAT 类型）。
#[derive(Debug, Clone)]
pub(super) struct CandidateGroup {
    pub index: u8,
    pub local: SocketAddr,
    pub interface: Option<String>,
    pub nat: NatType,
    pub observations: Vec<StunObservation>,
}

/// 一次候选收集的完整结果。
pub(super) struct CandidateSet {
    /// 新端使用的完整候选列表（已按优先级排序）。
    pub candidates: Vec<DirectCandidate>,
    /// 旧端兼容的地址列表（最多 [`MAX_DIRECT_ADDRS`] 个）。
    pub addrs: Vec<SocketAddr>,
    /// 整体 NAT 类型（选最适合打洞的组）。
    pub nat: NatType,
    /// 地址族位图：bit 0 IPv4，bit 1 IPv6。
    pub families: u8,
    /// 各本地 socket/网卡的 NAT 分析。
    pub groups: Vec<CandidateGroup>,
    /// 本次 STUN 探测成功的数量（不含中转观察）。
    pub stun_successes: usize,
    /// STUN 全部失败，疑似 UDP 防火墙。
    pub firewall_blocked: bool,
}

pub(crate) struct DirectPool {
    slots: Vec<SocketSlot>,
    stun: StunConfig,
    /// 中转/主 socket 在 loopback 上（测试或本机中继）：不要枚举真实网卡或访问公网 STUN。
    loopback: bool,
}

impl DirectPool {
    /// 创建直连池。`main_endpoint`/`main_punch` 是连中转的 endpoint；`server_config`
    /// 只有被控端传（所有额外 endpoint 都装同一张直连证书）。
    pub(crate) fn new(
        main_endpoint: Endpoint,
        main_punch: Punch,
        server_config: Option<ServerConfig>,
        stun: StunConfig,
        max_extra: usize,
        relay_remote: SocketAddr,
    ) -> Result<Self> {
        let main_local = super::canonical(
            main_endpoint
                .local_addr()
                .context("can't read the main UDP socket address")?,
        );
        let relay_remote = super::canonical(relay_remote);
        let loopback = relay_remote.ip().is_loopback() || main_local.ip().is_loopback();
        let registry = main_punch.registry();
        if let Some(cfg) = &server_config {
            main_endpoint.set_server_config(Some(cfg.clone()));
        }

        let mut slots = vec![SocketSlot {
            index: 0,
            interface: None,
            local: main_local,
            endpoint: main_endpoint,
            punch: main_punch,
        }];

        // 测试里通常绑定 loopback；不要为它枚举真实网卡或开额外 socket。
        let active = if loopback {
            Vec::new()
        } else {
            interfaces::active_blocking()
        };
        let allow_extra = max_extra > 0 && !loopback && !active.is_empty();
        if allow_extra {
            let mut used = 0usize;
            let primary = active
                .iter()
                .find(|a| !a.is_p2p && a.ip.is_ipv4())
                .or_else(|| active.iter().find(|a| a.ip.is_ipv4()))
                .or_else(|| active.iter().find(|a| !a.is_p2p))
                .or_else(|| active.first());

            // 先在主网卡上多开几个端口，给对称 NAT 的端口预测/随机探测更多本地映射；
            // 这样即使机器上有很多虚拟网卡，也不会把额外的本地端口名额全部挤掉。
            if let Some(iface) = primary {
                for _ in 0..EXTRA_PORTS_PER_PRIMARY {
                    if used >= max_extra {
                        break;
                    }
                    match add_slot(
                        slots.len() as u8,
                        Some(iface.name.clone()),
                        SocketAddr::new(iface.ip, 0),
                        registry.clone(),
                        server_config.as_ref(),
                    ) {
                        Ok(slot) => {
                            debug!(
                                index = slot.index,
                                interface = %iface.name,
                                local = %slot.local,
                                "opened extra local port for symmetric NAT traversal"
                            );
                            slots.push(slot);
                            used += 1;
                        }
                        Err(e) => {
                            debug!("can't open extra local port: {e:#}");
                            break;
                        }
                    }
                }
            }

            // 再为其余活动网卡各开一个独立 socket；VPN/PPP 优先，避免被一堆虚拟网卡挤掉。
            let main_ip = main_local.ip().to_canonical();
            let mut others: Vec<&InterfaceAddr> = active
                .iter()
                .filter(|iface| primary.is_none_or(|p| p.ip != iface.ip))
                .filter(|iface| main_ip.is_unspecified() || iface.ip != main_ip)
                .collect();
            others.sort_by_key(|a| (!a.is_p2p, a.ip.is_ipv6(), a.name.clone(), a.ip));
            for iface in others {
                if used >= max_extra {
                    break;
                }
                match add_slot(
                    slots.len() as u8,
                    Some(iface.name.clone()),
                    SocketAddr::new(iface.ip, 0),
                    registry.clone(),
                    server_config.as_ref(),
                ) {
                    Ok(slot) => {
                        debug!(
                            index = slot.index,
                            interface = %iface.name,
                            local = %slot.local,
                            "opened extra direct-path UDP socket"
                        );
                        slots.push(slot);
                        used += 1;
                    }
                    Err(e) => debug!(
                        interface = %iface.name,
                        ip = %iface.ip,
                        "can't bind an extra direct-path UDP socket: {e:#}"
                    ),
                }
            }
        }

        Ok(Self {
            slots,
            stun,
            loopback,
        })
    }

    pub(super) fn slots(&self) -> &[SocketSlot] {
        &self.slots
    }

    pub(super) fn main_endpoint(&self) -> &Endpoint {
        &self.slots[0].endpoint
    }

    pub(super) fn main_punch(&self) -> &Punch {
        &self.slots[0].punch
    }

    /// 在共享注册表上登记本轮 listener；从任意一个 socket 收到的匹配 token 都会通知它。
    pub(super) fn listen_with(&self, token: Token, remote_addrs: &[SocketAddr]) -> Listening {
        self.slots[0].punch.listen_with(token, remote_addrs)
    }

    /// 从所有本地 socket 向 `to` 发打洞包，尽可能打开每个本地端口上的 NAT 映射。
    pub(super) fn send_all(&self, to: SocketAddr, token: Option<Token>) {
        for slot in &self.slots {
            if !family_compatible(slot.local, to) {
                continue;
            }
            slot.punch.send(to, token);
        }
    }

    /// 收集本轮所有候选并分析 NAT。
    pub(super) async fn gather_candidates(
        &self,
        relay_observed: SocketAddr,
        relay_remote: SocketAddr,
        round: u32,
    ) -> CandidateSet {
        let relay_observed = super::canonical(relay_observed);
        let relay_remote = super::canonical(relay_remote);
        let active = if self.loopback {
            Vec::new()
        } else {
            interfaces::active().await
        };
        // 即使枚举不到网卡，主 socket 仍然可以做 STUN；不要因此关闭 NAT 分析。
        let use_stun = !self.stun.servers.is_empty() && !self.loopback;
        // 中转域名同时有 IPv4/IPv6 时，复用主 socket 观察另一地址族；与 DNS 解析并行。
        let alt_family = self.main_punch().mapped(self.main_endpoint());
        let (servers, alt_family) = if use_stun {
            tokio::join!(self.stun.resolve(), alt_family)
        } else {
            (Vec::new(), alt_family.await)
        };

        // 所有 socket 的 STUN 探测并行进行，避免多网卡时按 socket 串行等超时。
        let mut probes: JoinSet<(usize, Option<StunObservation>)> = JoinSet::new();
        for (pos, slot) in self.slots.iter().enumerate() {
            for server in select_stun_servers(slot.local, &servers, MAX_STUN_PROBES_PER_SOCKET) {
                let punch = slot.punch.clone();
                let socket = slot.index;
                let timeout = self.stun.timeout;
                probes.spawn(
                    async move { (pos, stun::probe(&punch, socket, server, timeout).await) },
                );
            }
        }
        let mut per_slot: Vec<Vec<StunObservation>> = vec![Vec::new(); self.slots.len()];
        let mut stun_successes = 0usize;
        while let Some(done) = probes.join_next().await {
            if let Ok((pos, Some(obs))) = done {
                stun_successes += 1;
                per_slot[pos].push(obs);
            }
        }

        let mut groups = Vec::with_capacity(self.slots.len());
        let mut candidates: Vec<DirectCandidate> = Vec::new();

        for (pos, slot) in self.slots.iter().enumerate() {
            let local_for_nat = self.local_for_nat(slot, &active, relay_observed);
            let mut observations = Vec::new();

            if slot.index == 0 {
                // 中转服务器本身就是第一个观察点；它看到的地址在旧端里也是首选。
                observations.push(StunObservation {
                    socket: 0,
                    local: local_for_nat,
                    server: relay_remote,
                    mapped: relay_observed,
                    rtt_ms: 0,
                });
                candidates.push(DirectCandidate {
                    addr: relay_observed,
                    kind: CandidateKind::ServerReflexive,
                    priority: PRIORITY_RELAY_OBSERVED,
                    group: 0,
                });
                if let Some(other) = alt_family
                    && other != relay_observed
                {
                    observations.push(StunObservation {
                        socket: 0,
                        local: local_for_nat,
                        server: relay_remote,
                        mapped: other,
                        rtt_ms: 0,
                    });
                    candidates.push(DirectCandidate {
                        addr: other,
                        kind: CandidateKind::ServerReflexive,
                        priority: PRIORITY_ALT_FAMILY,
                        group: 0,
                    });
                }
            }

            for mut obs in per_slot[pos].drain(..) {
                obs.local = local_for_nat;
                let priority = PRIORITY_SERVER_REFLEXIVE.saturating_sub(obs.rtt_ms.min(500));
                candidates.push(DirectCandidate {
                    addr: obs.mapped,
                    kind: CandidateKind::ServerReflexive,
                    priority,
                    group: slot.index,
                });
                observations.push(obs);
            }

            // 本机网卡地址（host candidate）。主 socket 绑定在通配地址上，所以用同一个本地
            // 端口补出每块活动网卡（以及路由选出的出口）的地址。
            if slot.index == 0 && slot.local.ip().is_unspecified() {
                let mut host_ips: Vec<IpAddr> = active
                    .iter()
                    .filter(|iface| {
                        family_compatible(slot.local, SocketAddr::new(iface.ip, slot.local.port()))
                    })
                    .map(|iface| iface.ip)
                    .collect();
                if !self.loopback {
                    for to in [relay_remote, super::PUBLIC_V4, super::PUBLIC_V6] {
                        if to.is_ipv6() && slot.local.is_ipv4() {
                            continue;
                        }
                        if let Some(ip) = super::route_ip(to)
                            && !host_ips.contains(&ip)
                        {
                            host_ips.push(ip);
                        }
                    }
                }
                for ip in host_ips {
                    candidates.push(DirectCandidate {
                        addr: SocketAddr::new(ip, slot.local.port()),
                        kind: CandidateKind::Host,
                        priority: PRIORITY_HOST,
                        group: 0,
                    });
                }
            } else if super::usable_ip(slot.local.ip()) {
                candidates.push(DirectCandidate {
                    addr: slot.local,
                    kind: CandidateKind::Host,
                    priority: PRIORITY_HOST,
                    group: slot.index,
                });
            }

            let nat = stun::classify_nat(&observations, local_for_nat);
            groups.push(CandidateGroup {
                index: slot.index,
                local: local_for_nat,
                interface: slot.interface.clone(),
                nat,
                observations,
            });
        }

        for group in &groups {
            debug!(
                group = group.index,
                interface = ?group.interface,
                local = %group.local,
                observations = group.observations.len(),
                nat = ?group.nat,
                "direct path candidate group"
            );
        }

        // 同一地址取优先级最高的候选。
        let mut by_addr: HashMap<SocketAddr, DirectCandidate> = HashMap::new();
        for candidate in candidates {
            let addr = super::canonical(candidate.addr);
            if addr.port() == 0 || !super::usable_ip(addr.ip()) {
                continue;
            }
            let candidate = DirectCandidate { addr, ..candidate };
            by_addr
                .entry(addr)
                .and_modify(|old| {
                    if candidate.priority > old.priority {
                        *old = candidate;
                    }
                })
                .or_insert(candidate);
        }
        let mut all_candidates: Vec<DirectCandidate> = by_addr.into_values().collect();
        all_candidates.sort_by_key(|c| {
            (
                std::cmp::Reverse(c.priority),
                c.addr.is_ipv6(),
                c.addr.ip(),
                c.addr.port(),
            )
        });

        // 旧端只认识 addrs：在截断到 32 个新候选之前先构造，保证旧端的局域网 host
        // 候选不会被大量 srflx 候选挤掉。
        let mut addrs = Vec::new();
        if all_candidates.iter().any(|c| c.addr == relay_observed) {
            addrs.push(relay_observed);
        }
        for c in &all_candidates {
            if c.kind == CandidateKind::ServerReflexive
                && !addrs.contains(&c.addr)
                && addrs.len() < 5
            {
                addrs.push(c.addr);
            }
        }
        for c in &all_candidates {
            if c.kind == CandidateKind::Host && !addrs.contains(&c.addr) && addrs.len() < 7 {
                addrs.push(c.addr);
            }
        }
        for c in &all_candidates {
            if !addrs.contains(&c.addr) {
                addrs.push(c.addr);
                if addrs.len() >= MAX_DIRECT_ADDRS {
                    break;
                }
            }
        }
        addrs.truncate(MAX_DIRECT_ADDRS);

        let families = all_candidates
            .iter()
            .fold(0u8, |bits, c| bits | if c.addr.is_ipv4() { 1 } else { 2 });
        let mut candidates = all_candidates;
        candidates.truncate(MAX_DIRECT_CANDIDATES);
        let mut nat = stun::overall_nat(&groups.iter().map(|g| g.nat).collect::<Vec<_>>());
        let mut firewall_blocked = false;
        if use_stun && stun_successes == 0 {
            let active_ips: Vec<IpAddr> = active.iter().map(|a| a.ip).collect();
            let udp_ok = if active_ips.is_empty() {
                stun::firewall_probe(&self.stun.firewall_targets, self.stun.firewall_timeout).await
            } else {
                stun::firewall_probe_from(
                    &active_ips,
                    &self.stun.firewall_targets,
                    self.stun.firewall_timeout,
                )
                .await
            };
            firewall_blocked = !udp_ok;
            if udp_ok {
                debug!(
                    round,
                    "STUN probes failed but the UDP firewall probe succeeded; keeping NAT as unknown"
                );
            } else {
                warn!(
                    round,
                    "all STUN and UDP firewall probes failed; UDP egress looks blocked"
                );
                nat = NatType::Blocked;
            }
        }
        debug!(
            round,
            candidates = candidates.len(),
            groups = groups.len(),
            stun_successes,
            firewall_blocked,
            nat = ?nat,
            "direct path candidates gathered"
        );

        CandidateSet {
            candidates,
            addrs,
            nat,
            families,
            groups,
            stun_successes,
            firewall_blocked,
        }
    }

    fn local_for_nat(
        &self,
        slot: &SocketSlot,
        active: &[InterfaceAddr],
        relay_observed: SocketAddr,
    ) -> SocketAddr {
        if self.loopback || !slot.local.ip().is_unspecified() {
            return super::canonical(slot.local);
        }
        // 主 socket 是通配地址：优先取与中转观察地址同族的本地地址，避免拿 IPv6
        // 本地地址去比较 IPv4 的 STUN 映射。
        let want_v4 = if slot.index == 0 {
            relay_observed.is_ipv4()
        } else {
            slot.local.is_ipv4()
        };
        active
            .iter()
            .find(|a| a.ip.is_ipv4() == want_v4)
            .map(|a| SocketAddr::new(a.ip, slot.local.port()))
            .unwrap_or(slot.local)
    }
}

/// 为一个本地 socket 选择最多 `limit` 个同地址族的 STUN 服务器。
/// 双栈 socket 交替选择 IPv4/IPv6，避免 DNS 顺序把另一种地址族全部挤掉。
fn select_stun_servers(local: SocketAddr, servers: &[SocketAddr], limit: usize) -> Vec<SocketAddr> {
    if limit == 0 {
        return Vec::new();
    }
    let mut v4 = Vec::new();
    let mut v6 = Vec::new();
    for &server in servers {
        let server = super::canonical(server);
        if !family_compatible(local, server) {
            continue;
        }
        let list = if server.is_ipv4() { &mut v4 } else { &mut v6 };
        if !list.contains(&server) {
            list.push(server);
        }
    }
    let mut out = Vec::with_capacity(limit.min(v4.len() + v6.len()));
    let dual = local.is_ipv6() && local.ip().is_unspecified();
    if dual {
        let mut i = 0;
        while out.len() < limit && (i < v4.len() || i < v6.len()) {
            if let Some(&server) = v4.get(i) {
                out.push(server);
                if out.len() >= limit {
                    break;
                }
            }
            if let Some(&server) = v6.get(i) {
                out.push(server);
            }
            i += 1;
        }
    } else {
        let list = if local.is_ipv4() { &v4 } else { &v6 };
        out.extend(list.iter().copied().take(limit));
    }
    out
}

fn add_slot(
    index: u8,
    interface: Option<String>,
    bind: SocketAddr,
    registry: ListenerRegistry,
    server_config: Option<&ServerConfig>,
) -> Result<SocketSlot> {
    let (endpoint, punch) =
        socket::bind_at(bind, registry).with_context(|| format!("bind {bind}"))?;
    if let Some(cfg) = server_config {
        endpoint.set_server_config(Some(cfg.clone()));
    }
    let local = endpoint
        .local_addr()
        .context("can't read extra UDP socket address")?;
    Ok(SocketSlot {
        index,
        interface,
        local,
        endpoint,
        punch,
    })
}

fn family_compatible(local: SocketAddr, remote: SocketAddr) -> bool {
    if local.is_ipv4() {
        remote.is_ipv4()
    } else if local.ip().is_unspecified() {
        // 双栈 socket：IPv4 写成 v4-mapped，两个地址族都能发
        true
    } else {
        remote.is_ipv6()
    }
}

/// 把对端的 `DirectOffer` 转成候选列表；旧端只有 `addrs`，按私网/公网粗略标记。
pub(super) fn offer_candidates(offer: &DirectOffer) -> Vec<DirectCandidate> {
    if let Some(candidates) = &offer.candidates
        && !candidates.is_empty()
    {
        let mut out: Vec<DirectCandidate> = Vec::new();
        for c in candidates {
            let addr = super::canonical(c.addr);
            if addr.port() == 0 || !super::usable_ip(addr.ip()) {
                continue;
            }
            let candidate = DirectCandidate { addr, ..*c };
            if let Some(existing) = out.iter_mut().find(|x| x.addr == addr) {
                if candidate.priority > existing.priority {
                    *existing = candidate;
                }
            } else {
                out.push(candidate);
            }
            if out.len() >= MAX_DIRECT_CANDIDATES {
                break;
            }
        }
        if !out.is_empty() {
            return out;
        }
    }
    let mut out = Vec::new();
    for addr in offer.addrs.iter().take(MAX_DIRECT_ADDRS) {
        let addr = super::canonical(*addr);
        if addr.port() == 0 || !super::usable_ip(addr.ip()) {
            continue;
        }
        if out.iter().any(|x: &DirectCandidate| x.addr == addr) {
            continue;
        }
        let kind = if super::is_private_host_ip(addr.ip()) {
            CandidateKind::Host
        } else {
            CandidateKind::ServerReflexive
        };
        out.push(DirectCandidate {
            addr,
            kind,
            priority: 5_000,
            group: 0,
        });
        if out.len() >= MAX_DIRECT_CANDIDATES {
            break;
        }
    }
    out
}

/// 过滤出本端可以尝试直连的候选（端口非 0、地址可用；TURN relay 候选不用于 P2P）。
pub(super) fn usable_candidates(candidates: &[DirectCandidate]) -> Vec<DirectCandidate> {
    candidates
        .iter()
        .copied()
        .filter(|c| {
            c.kind != CandidateKind::Relay && c.addr.port() != 0 && super::usable_ip(c.addr.ip())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use airhand_proto::session::DIRECT_CAP_ALL;

    #[test]
    fn stun_servers_are_selected_by_socket_family() {
        let servers: Vec<SocketAddr> = vec![
            "[2001:db8::1]:3478".parse().unwrap(),
            "[2001:db8::2]:3478".parse().unwrap(),
            "203.0.113.1:3478".parse().unwrap(),
            "203.0.113.2:3478".parse().unwrap(),
        ];
        let v4 = select_stun_servers("192.168.1.2:5000".parse().unwrap(), &servers, 4);
        assert_eq!(v4.len(), 2);
        assert!(v4.iter().all(|s| s.is_ipv4()));
        let v6 = select_stun_servers("[2001:db8::2]:5000".parse().unwrap(), &servers, 4);
        assert_eq!(v6.len(), 2);
        assert!(v6.iter().all(|s| s.is_ipv6()));
        let dual = select_stun_servers("[::]:5000".parse().unwrap(), &servers, 4);
        assert_eq!(dual.len(), 4);
        assert!(dual.iter().any(|s| s.is_ipv4()));
        assert!(dual.iter().any(|s| s.is_ipv6()));
    }

    #[test]
    fn offer_candidates_uses_extended_fields_and_falls_back_to_legacy_addrs() {
        let offer = DirectOffer {
            round: 1,
            addrs: vec!["203.0.113.9:5000".parse().unwrap()],
            cert: [0; 32],
            punch: None,
            observed: Some(1),
            nat: Some(NatType::RandomSymmetric),
            candidates: Some(vec![
                DirectCandidate {
                    addr: "203.0.113.9:5000".parse().unwrap(),
                    kind: CandidateKind::ServerReflexive,
                    priority: 9_000,
                    group: 0,
                },
                DirectCandidate {
                    addr: "[::ffff:203.0.113.9]:5000".parse().unwrap(),
                    kind: CandidateKind::Host,
                    priority: 8_000,
                    group: 0,
                },
            ]),
            capabilities: Some(DIRECT_CAP_ALL),
        };
        let got = offer_candidates(&offer);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].kind, CandidateKind::ServerReflexive);
        assert_eq!(got[0].priority, 9_000);

        let legacy = DirectOffer {
            candidates: None,
            nat: None,
            capabilities: None,
            addrs: vec![
                "203.0.113.9:5000".parse().unwrap(),
                "192.168.1.20:5000".parse().unwrap(),
            ],
            ..offer
        };
        let got = offer_candidates(&legacy);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].kind, CandidateKind::ServerReflexive);
        assert_eq!(got[1].kind, CandidateKind::Host);
    }
}
