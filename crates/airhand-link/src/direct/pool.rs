//! 直连 socket 池和候选地址收集。
//!
//! 主 socket 是连中转的那一个（服务器已经观察过它的公网映射）；此外，我们为每块活动
//! 网卡（包括 VPN/PPP）再绑定一个独立 UDP socket，并在主网卡上多开几个本地端口。每个
//! socket 都有自己的 quinn endpoint、自己的 STUN 映射和打洞 listener；所有 socket 共享
//! 同一个 listener 注册表，所以从任意一个 socket 收到 peer-reflexive 打洞包都会立即
//! 被上层看到。
//!
//! NAT 分析按“网卡 + 地址族”分组：同一块网卡上多个本地端口的 STUN 观测合并统计，
//! 双栈主 socket 的 IPv4/IPv6 分别分类，不再汇总成一个全局 NAT 类型。

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
#[cfg(feature = "test-hooks")]
use std::sync::Mutex;

use airhand_proto::session::{
    CandidateGroupNat, CandidateKind, DirectCandidate, DirectOffer, MAX_DIRECT_ADDRS,
    MAX_DIRECT_CANDIDATES, NatType,
};
use anyhow::{Context, Result};
use quinn::{Endpoint, ServerConfig};
use tokio::task::JoinSet;
use tracing::{debug, warn};

use super::interfaces::{self, InterfaceAddr};
use super::socket::{self, ListenerRegistry, Listening, Punch, Token};
#[cfg(feature = "test-hooks")]
use super::socket::test_net::{NatMode, NatNet};
use super::stun::{self, StunConfig, StunObservation};

/// 每个服务器连接最多额外开几个 UDP socket（每个都有自己的端口和 NAT 映射）。
pub(crate) const MAX_EXTRA_SOCKETS: usize = 6;
/// 同一个网卡上额外开几个端口，用于对称 NAT 的端口预测/随机探测。
const EXTRA_PORTS_PER_PRIMARY: usize = 2;
/// 每个本地 socket 最多同时问几个 STUN 服务器。
const MAX_STUN_PROBES_PER_SOCKET: usize = 4;
/// 检查/提高 fd 软限制时给应用其它文件描述符预留的数量。
const FD_RESERVE: u64 = 128;

const PRIORITY_RELAY_OBSERVED: u32 = 10_000;
const PRIORITY_ALT_FAMILY: u32 = 9_500;
const PRIORITY_SERVER_REFLEXIVE: u32 = 9_000;
const PRIORITY_HOST: u32 = 8_000;

pub(crate) struct SocketSlot {
    pub index: u16,
    pub interface: Option<String>,
    pub local: SocketAddr,
    pub endpoint: Endpoint,
    pub punch: Punch,
}

/// 一个本地候选组（网卡 + 地址族）的 STUN 探测结果和 NAT 类型。
#[derive(Debug, Clone)]
pub(super) struct CandidateGroup {
    pub index: u8,
    pub family: u8,
    pub local: SocketAddr,
    /// 绑定额外本地端口时使用的本网卡同族地址（端口为 0）。
    pub bind: SocketAddr,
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
    /// 整体 NAT 类型（兼容旧端字段；组级分析看 [`CandidateSet::groups`]）。
    pub nat: NatType,
    /// 地址族位图：bit 0 IPv4，bit 1 IPv6。
    pub families: u8,
    /// 各候选组（网卡 + 地址族）的 NAT 分析。
    pub groups: Vec<CandidateGroup>,
    /// 候选地址 -> 公告它的本地 socket 编号。
    pub slot_for_addr: HashMap<SocketAddr, u16>,
    /// 本次 STUN 探测成功的数量（不含中转观察）。
    pub stun_successes: usize,
    /// STUN 全部失败，疑似 UDP 防火墙。
    pub firewall_blocked: bool,
}

impl CandidateSet {
    pub(super) fn group_nats(&self) -> Vec<CandidateGroupNat> {
        self.groups
            .iter()
            .map(|g| CandidateGroupNat {
                group: g.index,
                family: g.family,
                nat: g.nat,
            })
            .collect()
    }

    pub(super) fn group_bind_map(&self) -> HashMap<u8, SocketAddr> {
        self.groups
            .iter()
            .map(|g| (g.index, g.bind))
            .collect()
    }
}

/// 一个可用的本地 socket（基础 slot 或本轮动态额外端口）。
#[derive(Clone)]
pub(crate) struct SlotRef {
    pub index: u16,
    pub local: SocketAddr,
    pub endpoint: Endpoint,
    pub punch: Punch,
    /// 动态额外端口在连接建立后需要由连接任务持有，直到连接关闭。
    pub keep: Option<Arc<RoundSlot>>,
}

/// 本轮动态绑定的额外打洞端口。
pub(crate) struct RoundSlot {
    pub index: u16,
    pub local: SocketAddr,
    pub endpoint: Endpoint,
    pub punch: Punch,
}

#[cfg(feature = "test-hooks")]
#[derive(Clone)]
struct TestNetConfig {
    net: NatNet,
    mode: NatMode,
    public_ips: Vec<IpAddr>,
}

/// 本轮动态额外端口集合。没有连接使用的 slot 随它一起释放；已建立连接的 slot
/// 由连接任务持有的 `Arc<RoundSlot>` 延长生命周期。
pub(crate) struct RoundPunchSlots {
    slots: Vec<Arc<RoundSlot>>,
}

impl RoundPunchSlots {
    pub(crate) fn empty() -> Self {
        Self { slots: Vec::new() }
    }

    pub(crate) fn bind(pool: &DirectPool, bind: SocketAddr, requested: usize) -> Self {
        let limit = effective_extra_port_limit(requested);
        if limit == 0 {
            return Self::empty();
        }
        let start = pool.slots.len() as u16;
        let bind = SocketAddr::new(bind.ip(), 0);
        let mut slots = Vec::with_capacity(limit);
        for i in 0..limit {
            let index = start.saturating_add(i as u16);
            match socket::bind_at(bind, pool.registry.clone(), index) {
                Ok((endpoint, punch)) => {
                    if let Some(cfg) = &pool.server_config {
                        endpoint.set_server_config(Some(cfg.clone()));
                    }
                    #[cfg(feature = "test-hooks")]
                    if let Some(cfg) = pool.test_net.lock().unwrap().clone() {
                        let _ = punch.attach_test_net(
                            &cfg.net,
                            cfg.mode,
                            cfg.public_ips.clone(),
                            None,
                        );
                    }
                    let local = endpoint.local_addr().unwrap_or(bind);
                    slots.push(Arc::new(RoundSlot {
                        index,
                        local,
                        endpoint,
                        punch,
                    }));
                }
                Err(e) => {
                    debug!(
                        index,
                        %bind,
                        "can't bind an extra round punch socket: {e:#}"
                    );
                    continue;
                }
            }
        }
        debug!(
            requested,
            fd_limit = limit,
            bound = slots.len(),
            %bind,
            "extra round punch sockets ready"
        );
        Self { slots }
    }

    pub(crate) fn slots(&self) -> &[Arc<RoundSlot>] {
        &self.slots
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.slots.len()
    }

    pub(crate) fn slot_refs(&self) -> Vec<SlotRef> {
        self.slots
            .iter()
            .map(|s| SlotRef {
                index: s.index,
                local: s.local,
                endpoint: s.endpoint.clone(),
                punch: s.punch.clone(),
                keep: Some(s.clone()),
            })
            .collect()
    }
}

pub(crate) struct DirectPool {
    slots: Vec<SocketSlot>,
    registry: ListenerRegistry,
    server_config: Option<ServerConfig>,
    stun: StunConfig,
    /// 中转/主 socket 在 loopback 上（测试或本机中继）：不要枚举真实网卡或访问公网 STUN。
    loopback: bool,
    #[cfg(feature = "test-hooks")]
    forced_nat: Mutex<Option<NatType>>,
    #[cfg(feature = "test-hooks")]
    forced_group_nats: Mutex<HashMap<(Option<String>, u8), NatType>>,
    #[cfg(feature = "test-hooks")]
    test_net: Mutex<Option<TestNetConfig>>,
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
                        slots.len() as u16,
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
                    slots.len() as u16,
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
            registry,
            server_config,
            stun,
            loopback,
            #[cfg(feature = "test-hooks")]
            forced_nat: Mutex::new(None),
            #[cfg(feature = "test-hooks")]
            forced_group_nats: Mutex::new(HashMap::new()),
            #[cfg(feature = "test-hooks")]
            test_net: Mutex::new(None),
        })
    }

    pub(super) fn slots(&self) -> &[SocketSlot] {
        &self.slots
    }

    pub(crate) fn slot_refs(&self) -> Vec<SlotRef> {
        self.slots
            .iter()
            .map(|s| SlotRef {
                index: s.index,
                local: s.local,
                endpoint: s.endpoint.clone(),
                punch: s.punch.clone(),
                keep: None,
            })
            .collect()
    }

    pub(super) fn main_endpoint(&self) -> &Endpoint {
        &self.slots[0].endpoint
    }

    pub(super) fn main_punch(&self) -> &Punch {
        &self.slots[0].punch
    }

    /// 在共享注册表上登记本轮 listener；从任意一个 socket 收到的匹配 token 都会通知它。
    pub(super) fn listen_with(
        &self,
        token: Token,
        remote_addrs: &[SocketAddr],
        peer_token: Option<Token>,
    ) -> Listening {
        self.slots[0]
            .punch
            .listen_with(token, remote_addrs, peer_token)
    }

    /// 测试钩子：强制所有候选组的 NAT 类型。
    #[cfg(feature = "test-hooks")]
    #[allow(dead_code)]
    pub(crate) fn set_test_nat(&self, nat: NatType) {
        *self.forced_nat.lock().unwrap() = Some(nat);
    }

    /// 测试钩子：按（网卡名, 地址族）注入 NAT 类型。`interface` 为 `None` 匹配主 socket 组。
    #[cfg(feature = "test-hooks")]
    #[allow(dead_code)]
    pub(crate) fn set_test_group_nat(&self, interface: Option<&str>, family: u8, nat: NatType) {
        self.forced_group_nats
            .lock()
            .unwrap()
            .insert((interface.map(str::to_owned), family), nat);
    }

    /// 测试钩子：把池里的 socket 接到用户态 NAT 网络，后续本轮动态额外端口也会自动接入。
    /// 返回各基础 socket 的虚拟公网地址。
    #[cfg(feature = "test-hooks")]
    #[allow(dead_code)]
    pub(crate) fn set_test_net(
        &self,
        net: NatNet,
        mode: NatMode,
        public_ips: Vec<IpAddr>,
        preferred_port: Option<u16>,
    ) -> Vec<SocketAddr> {
        let mut out = Vec::new();
        for slot in &self.slots {
            let preferred = if slot.index == 0 {
                preferred_port
            } else {
                None
            };
            let public = slot
                .punch
                .attach_test_net(&net, mode, public_ips.clone(), preferred)
                .unwrap_or(slot.local);
            out.push(public);
        }
        *self.test_net.lock().unwrap() = Some(TestNetConfig {
            net,
            mode,
            public_ips,
        });
        out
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
                let socket = slot.index as u8;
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

        let mut groups: Vec<CandidateGroup> = Vec::new();
        let mut group_map: HashMap<(Option<String>, u8), usize> = HashMap::new();
        let mut candidate_slots: Vec<(DirectCandidate, u16)> = Vec::new();


        for (pos, slot) in self.slots.iter().enumerate() {
            let local_for_nat = self.local_for_nat(slot, &active, relay_observed);
            let slot_iface: Option<String> = slot.interface.clone().or_else(|| {
                if self.loopback {
                    None
                } else {
                    active
                        .iter()
                        .find(|a| a.ip == local_for_nat.ip())
                        .map(|a| a.name.clone())
                }
            });

            let mut observations: Vec<(StunObservation, u32)> = Vec::new();
            if slot.index == 0 {
                observations.push((
                    StunObservation {
                        socket: 0,
                        local: local_for_nat,
                        server: relay_remote,
                        mapped: relay_observed,
                        rtt_ms: 0,
                    },
                    PRIORITY_RELAY_OBSERVED,
                ));
                if let Some(other) = alt_family
                    && other != relay_observed
                {
                    observations.push((
                        StunObservation {
                            socket: 0,
                            local: local_for_nat,
                            server: relay_remote,
                            mapped: other,
                            rtt_ms: 0,
                        },
                        PRIORITY_ALT_FAMILY,
                    ));
                }
            }
            for mut obs in per_slot[pos].drain(..) {
                obs.local = local_for_nat;
                let priority = PRIORITY_SERVER_REFLEXIVE.saturating_sub(obs.rtt_ms.min(500));
                observations.push((obs, priority));
            }

            for (obs, priority) in observations {
                let family = family_of(obs.mapped);
                let bind_ip = bind_ip_for_family(
                    slot.local,
                    slot_iface.as_deref(),
                    local_for_nat,
                    family,
                    &active,
                    self.loopback,
                );
                let group = ensure_group(&mut groups, &mut group_map, slot_iface.clone(), family, bind_ip, local_for_nat);
                groups[group as usize].observations.push(obs);
                let addr = super::canonical(obs.mapped);
                candidate_slots.push((
                    DirectCandidate {
                        addr,
                        kind: CandidateKind::ServerReflexive,
                        priority,
                        group,
                    },
                    slot.index,
                ));
            }

            // 本机网卡地址（host candidate）。主 socket 绑定在通配地址上，所以用同一个本地
            // 端口补出每块活动网卡（以及路由选出的出口）的地址。
            if slot.index == 0 && slot.local.ip().is_unspecified() {
                let mut host_ips: Vec<(IpAddr, Option<String>)> = active
                    .iter()
                    .filter(|iface| {
                        family_compatible(slot.local, SocketAddr::new(iface.ip, slot.local.port()))
                    })
                    .map(|iface| (iface.ip, Some(iface.name.clone())))
                    .collect();
                if !self.loopback {
                    for to in [relay_remote, super::PUBLIC_V4, super::PUBLIC_V6] {
                        if to.is_ipv6() && slot.local.is_ipv4() {
                            continue;
                        }
                        if let Some(ip) = super::route_ip(to)
                            && !host_ips.iter().any(|(x, _)| *x == ip)
                        {
                            let iface = active
                                .iter()
                                .find(|a| a.ip == ip)
                                .map(|a| a.name.clone());
                            host_ips.push((ip, iface));
                        }
                    }
                }
                for (ip, iface) in host_ips {
                    let family = if ip.is_ipv4() { 1 } else { 2 };
                    let bind_ip = bind_ip_for_family(
                        slot.local,
                        iface.as_deref(),
                        local_for_nat,
                        family,
                        &active,
                        self.loopback,
                    );
                    let group = ensure_group(&mut groups, &mut group_map, iface, family, bind_ip, local_for_nat);
                    candidate_slots.push((
                        DirectCandidate {
                            addr: SocketAddr::new(ip, slot.local.port()),
                            kind: CandidateKind::Host,
                            priority: PRIORITY_HOST,
                            group,
                        },
                        slot.index,
                    ));
                }
            } else if super::usable_ip(slot.local.ip()) {
                let family = family_of(slot.local);
                let bind_ip = bind_ip_for_family(
                    slot.local,
                    slot_iface.as_deref(),
                    local_for_nat,
                    family,
                    &active,
                    self.loopback,
                );
                let group = ensure_group(&mut groups, &mut group_map, slot_iface.clone(), family, bind_ip, local_for_nat);
                candidate_slots.push((
                    DirectCandidate {
                        addr: slot.local,
                        kind: CandidateKind::Host,
                        priority: PRIORITY_HOST,
                        group,
                    },
                    slot.index,
                ));
            }
        }

        for group in &mut groups {
            group.nat = stun::classify_group(&group.observations, group.family);
        }
        #[cfg(feature = "test-hooks")]
        {
            let forced = *self.forced_nat.lock().unwrap();
            if let Some(nat) = forced {
                for group in &mut groups {
                    group.nat = nat;
                }
            }
            let by_group = self.forced_group_nats.lock().unwrap().clone();
            for group in &mut groups {
                if let Some(nat) = by_group.get(&(group.interface.clone(), group.family)) {
                    group.nat = *nat;
                }
            }
        }

        for group in &groups {
            debug!(
                group = group.index,
                family = group.family,
                interface = ?group.interface,
                local = %group.local,
                bind = %group.bind,
                observations = group.observations.len(),
                nat = ?group.nat,
                "direct path candidate group"
            );
        }

        // 同一地址取优先级最高的候选，并记住它来自哪个 socket。
        let mut by_addr: HashMap<SocketAddr, (DirectCandidate, u16)> = HashMap::new();
        for (candidate, slot) in candidate_slots {
            let addr = super::canonical(candidate.addr);
            if addr.port() == 0 || !super::usable_ip(addr.ip()) {
                continue;
            }
            let candidate = DirectCandidate { addr, ..candidate };
            by_addr
                .entry(addr)
                .and_modify(|old| {
                    if candidate.priority > old.0.priority {
                        *old = (candidate, slot);
                    }
                })
                .or_insert((candidate, slot));
        }
        let mut all_candidates: Vec<(DirectCandidate, u16)> = by_addr.into_values().collect();
        all_candidates.sort_by_key(|(c, _)| {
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
        if all_candidates.iter().any(|(c, _)| c.addr == relay_observed) {
            addrs.push(relay_observed);
        }
        for (c, _) in &all_candidates {
            if c.kind == CandidateKind::ServerReflexive
                && !addrs.contains(&c.addr)
                && addrs.len() < 5
            {
                addrs.push(c.addr);
            }
        }
        for (c, _) in &all_candidates {
            if c.kind == CandidateKind::Host && !addrs.contains(&c.addr) && addrs.len() < 7 {
                addrs.push(c.addr);
            }
        }
        for (c, _) in &all_candidates {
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
            .fold(0u8, |bits, (c, _)| {
                bits | if c.addr.is_ipv4() { 1 } else { 2 }
            });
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
                for group in &mut groups {
                    group.nat = NatType::Blocked;
                }
            }
        }

        // 截断到 32 个时保证每个公网出口 IP 至少保留一个 srflx 候选。
        let (candidates, slot_for_addr) = truncate_candidates(all_candidates);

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
            slot_for_addr,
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

/// 按优先级截断候选，同时保证每个公网出口 IP 至少保留一个 srflx 候选。
fn truncate_candidates(
    all_candidates: Vec<(DirectCandidate, u16)>,
) -> (Vec<DirectCandidate>, HashMap<SocketAddr, u16>) {
    let mut required: HashSet<SocketAddr> = HashSet::new();
    let mut seen_srflx_ips = HashSet::new();
    for (c, _) in &all_candidates {
        if c.kind == CandidateKind::ServerReflexive && seen_srflx_ips.insert(c.addr.ip()) {
            required.insert(c.addr);
        }
    }
    let mut selected: Vec<(DirectCandidate, u16)> = Vec::new();
    let mut selected_addrs = HashSet::new();
    for (c, slot) in &all_candidates {
        if required.contains(&c.addr)
            && selected.len() < MAX_DIRECT_CANDIDATES
            && selected_addrs.insert(c.addr)
        {
            selected.push((*c, *slot));
        }
    }
    for (c, slot) in &all_candidates {
        if selected.len() >= MAX_DIRECT_CANDIDATES {
            break;
        }
        if selected_addrs.insert(c.addr) {
            selected.push((*c, *slot));
        }
    }
    selected.sort_by_key(|(c, _)| {
        (
            std::cmp::Reverse(c.priority),
            c.addr.is_ipv6(),
            c.addr.ip(),
            c.addr.port(),
        )
    });
    let candidates: Vec<DirectCandidate> = selected.iter().map(|(c, _)| *c).collect();
    let slot_for_addr: HashMap<SocketAddr, u16> =
        selected.iter().map(|(c, slot)| (c.addr, *slot)).collect();
    (candidates, slot_for_addr)
}

fn ensure_group(
    groups: &mut Vec<CandidateGroup>,
    group_map: &mut HashMap<(Option<String>, u8), usize>,
    iface: Option<String>,
    family: u8,
    bind_ip: IpAddr,
    local: SocketAddr,
) -> u8 {
    let key = (iface.clone(), family);
    if let Some(&pos) = group_map.get(&key) {
        return groups[pos].index;
    }
    let index = groups.len() as u8;
    groups.push(CandidateGroup {
        index,
        family,
        local,
        bind: SocketAddr::new(bind_ip, 0),
        interface: iface,
        nat: NatType::Unclassified,
        observations: Vec::new(),
    });
    group_map.insert(key, groups.len() - 1);
    index
}

fn family_of(addr: SocketAddr) -> u8 {
    if addr.is_ipv4() { 1 } else { 2 }
}

fn bind_ip_for_family(
    slot_local: SocketAddr,
    iface: Option<&str>,
    local_for_nat: SocketAddr,
    family: u8,
    active: &[InterfaceAddr],
    loopback: bool,
) -> IpAddr {
    let want_v4 = family == 1;
    let matches = |ip: IpAddr| ip.is_ipv4() == want_v4;
    if !slot_local.ip().is_unspecified() && matches(slot_local.ip()) {
        return slot_local.ip();
    }
    if let Some(name) = iface
        && let Some(a) = active.iter().find(|a| a.name == name && matches(a.ip))
    {
        return a.ip;
    }
    if matches(local_for_nat.ip()) {
        return local_for_nat.ip();
    }
    if let Some(a) = active
        .iter()
        .find(|a| iface.is_none_or(|n| a.name == n) && matches(a.ip))
    {
        return a.ip;
    }
    if loopback {
        if want_v4 {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        } else {
            IpAddr::V6(Ipv6Addr::LOCALHOST)
        }
    } else if want_v4 {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    } else {
        IpAddr::V6(Ipv6Addr::UNSPECIFIED)
    }
}

/// 根据可用 fd 上限收紧额外端口数。纯函数，便于单元测试。
pub(super) fn clamp_extra_ports(requested: usize, soft_limit: u64, reserve: u64) -> usize {
    let available = soft_limit.saturating_sub(reserve);
    requested.min(usize::try_from(available).unwrap_or(usize::MAX))
}

/// 尽量提高 fd 软限制，然后按实际软限制收紧本轮额外端口数。
#[cfg(unix)]
pub(super) fn effective_extra_port_limit(requested: usize) -> usize {
    // SAFETY: getrlimit/setrlimit 只读写传入的 rlimit 结构。
    unsafe {
        let mut rl: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) != 0 {
            return requested;
        }
        let mut soft = rl.rlim_cur;
        let hard = rl.rlim_max;
        let want = (requested as u64)
            .saturating_add(FD_RESERVE)
            .saturating_add(64)
            .max(soft);
        let target = if hard == libc::RLIM_INFINITY {
            want.min(4096)
        } else {
            want.min(hard)
        };
        if target > soft {
            let mut next = rl;
            next.rlim_cur = target;
            if libc::setrlimit(libc::RLIMIT_NOFILE, &next) == 0 {
                soft = target;
            }
        }
        let cap = clamp_extra_ports(requested, soft as u64, FD_RESERVE);
        debug!(
            requested,
            soft, hard, cap, "checked fd limit for extra punch sockets"
        );
        cap
    }
}

#[cfg(not(unix))]
pub(super) fn effective_extra_port_limit(requested: usize) -> usize {
    requested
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
    index: u16,
    interface: Option<String>,
    bind: SocketAddr,
    registry: ListenerRegistry,
    server_config: Option<&ServerConfig>,
) -> Result<SocketSlot> {
    let (endpoint, punch) =
        socket::bind_at(bind, registry, index).with_context(|| format!("bind {bind}"))?;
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

pub(super) fn family_compatible(local: SocketAddr, remote: SocketAddr) -> bool {
    if local.is_ipv4() {
        remote.is_ipv4()
    } else if local.ip().is_unspecified() {
        // 双栈 socket：IPv4 写成 v4-mapped，两个地址族都能发
        true
    } else {
        remote.is_ipv6()
    }
}

/// 从本轮所有 slot 向 `to` 回打（学习到新的 peer-reflexive 地址时使用，有意全量）。
pub(crate) fn send_all_slots(slots: &[SlotRef], to: SocketAddr, token: Option<Token>) {
    for slot in slots {
        if family_compatible(slot.local, to) {
            slot.punch.send(to, token);
        }
    }
}

/// 从指定 slot 向 `to` 发打洞包；`None` 时退回所有兼容 slot。
pub(crate) fn send_from_slot(
    slots: &[SlotRef],
    slot: Option<u16>,
    to: SocketAddr,
    token: Option<Token>,
) {
    if let Some(index) = slot
        && let Some(s) = slots.iter().find(|s| s.index == index)
    {
        if family_compatible(s.local, to) {
            s.punch.send(to, token);
        }
        return;
    }
    for s in slots {
        if family_compatible(s.local, to) {
            s.punch.send(to, token);
        }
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

/// 从 offer 里取候选组 NAT 类型；旧端没有该能力时返回空，由调用方退回单一 `nat`。
pub(super) fn offer_group_nats(offer: &DirectOffer) -> Vec<CandidateGroupNat> {
    let caps = offer.capabilities.unwrap_or(0);
    if caps & airhand_proto::session::DIRECT_CAP_GROUP_NATS == 0 {
        return Vec::new();
    }
    offer.group_nats.clone().unwrap_or_default()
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
            group_nats: None,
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

    #[test]
    fn truncation_keeps_one_srflx_candidate_per_egress_ip() {
        let mut all = Vec::new();
        for port in 0..40u16 {
            let ip = if port == 39 {
                "198.51.100.9".parse().unwrap()
            } else {
                "203.0.113.9".parse().unwrap()
            };
            all.push((
                DirectCandidate {
                    addr: SocketAddr::new(ip, 40000 + port),
                    kind: CandidateKind::ServerReflexive,
                    priority: if port == 39 { 100 } else { 9000 },
                    group: 0,
                },
                0,
            ));
        }
        let (out, _) = truncate_candidates(all);
        assert_eq!(out.len(), MAX_DIRECT_CANDIDATES);
        assert!(
            out.iter()
                .any(|c| c.addr.ip() == "198.51.100.9".parse::<IpAddr>().unwrap())
        );
    }

    #[test]
    fn classify_group_merges_same_interface_family_and_separates_families() {
        let obs = |socket, local: &str, server: &str, mapped: &str| StunObservation {
            socket,
            local: local.parse().unwrap(),
            server: server.parse().unwrap(),
            mapped: mapped.parse().unwrap(),
            rtt_ms: 10,
        };
        // 同一网卡两个本地端口都是 Cone NAT：不同本地端口映射到不同公网端口，
        // 必须按本地端口分别分类后再合并，不能误判成 RandomSymmetric。
        assert_eq!(
            stun::classify_group(
                &[
                    obs(0, "192.168.1.2:5000", "203.0.113.1:3478", "222.247.208.127:10501"),
                    obs(0, "192.168.1.2:5000", "203.0.113.1:443", "222.247.208.127:10501"),
                    obs(1, "192.168.1.2:5001", "203.0.113.1:3478", "222.247.208.127:11397"),
                    obs(1, "192.168.1.2:5001", "203.0.113.1:443", "222.247.208.127:11397"),
                ],
                1
            ),
            NatType::Cone
        );
        // 一个端口观测不足时继承同组另一个端口的明确结论。
        assert_eq!(
            stun::classify_group(
                &[
                    obs(0, "192.168.1.2:5000", "203.0.113.1:3478", "203.0.113.10:5000"),
                    obs(1, "192.168.1.2:5001", "203.0.113.1:3478", "203.0.113.10:5001"),
                    obs(1, "192.168.1.2:5001", "203.0.113.1:443", "203.0.113.10:5001"),
                ],
                1
            ),
            NatType::Cone
        );
        assert_eq!(
            stun::classify_group(
                &[
                    obs(0, "192.168.1.2:5000", "203.0.113.1:3478", "192.168.1.2:5000"),
                    obs(0, "192.168.1.2:5000", "203.0.113.1:443", "192.168.1.2:5000"),
                ],
                1
            ),
            NatType::Open
        );
        assert_eq!(
            stun::classify_group(
                &[obs(0, "192.168.1.2:5000", "203.0.113.1:3478", "203.0.113.10:5000")],
                2
            ),
            NatType::Unclassified
        );
    }

    #[test]
    fn fd_limit_clamps_extra_ports() {
        assert_eq!(clamp_extra_ports(300, 256, 128), 128);
        assert_eq!(clamp_extra_ports(150, 4096, 128), 150);
        assert_eq!(clamp_extra_ports(0, 256, 128), 0);
        assert_eq!(clamp_extra_ports(300, 100, 128), 0);
    }
}
