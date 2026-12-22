//! NAT 类型驱动的增强打洞计划。
//!
//! 按“本地 NAT 类型 × 对端 NAT 类型”选择专用打洞模式：
//!
//! * 两端各自用对称的 [`select_pair`] 选出同一对候选（同地址族、打分与平局规则与方向无关）；
//! * `RandomCone`：随机对称侧开大量额外本地端口，周期性向选中的 Cone 候选发包；Cone 侧从
//!   选中 socket 向随机侧公网 IP 做大规模随机端口探测，两端联合命中；
//! * 其余模式按表选择公告候选、线性预测、小规模随机兜底或只打公告候选；
//! * 窗口时长只由模式表常量决定，环境变量只影响本机资源参数（额外端口数、随机探测数、批次大小）。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use airhand_proto::session::{
    CandidateGroupNat, CandidateKind, DIRECT_CAP_GROUP_NATS, DIRECT_CAP_MULTI_SOCKET,
    DIRECT_CAP_PUNCH_RESPONSE, DirectCandidate, DirectOffer, NatType,
};
use rand::Rng;

use super::canonical;
use super::pool::{self, CandidateSet};

const MAX_BASE_TARGETS: usize = 24;
const MAX_PREDICTED_TARGETS: usize = 32;
const MAX_RANDOM_TARGETS_LEGACY: usize = 128;
const MAX_RANDOM_TARGETS: usize = 500;
const SMALL_RANDOM_PROBES: usize = 64;
const RANDOM_CONE_EXTRA_PORTS: usize = 150;
const RANDOM_CONE_FALLBACK_EXTRA_PORTS: usize = 300;
const BASE_BATCH: usize = 6;
const EXTRA_BATCH: usize = 6;
const MAX_INITIAL_DIALS: usize = 32;
const RANDOM_BATCH: usize = 50;
const EXTRA_PORT_BATCH: usize = 50;

/// `RandomCone` 整个会话累计打洞时间上限，超过后退回中转。
pub(super) const RANDOM_CONE_TOTAL_BUDGET: Duration = Duration::from_secs(180);

/// 各模式的窗口时长。只从这里取常量，不能由环境变量修改，保证两端一致。
const DIRECT_WINDOW: Duration = Duration::from_secs(10);
const LINEAR_WINDOW: Duration = Duration::from_secs(12);
const RANDOM_CONE_WINDOW: Duration = Duration::from_secs(6);
const RANDOM_LINEAR_WINDOW: Duration = Duration::from_secs(8);
const BOTH_RANDOM_WINDOW: Duration = Duration::from_secs(6);
/// BothRandom 两端都是随机映射，每个探测包都会新建一条 NAT 映射；
/// 限制每批随机探测数量，避免短时间内在路由器上堆积大量映射。
const BOTH_RANDOM_RANDOM_BATCH: usize = 20;
const FALLBACK_WINDOW: Duration = Duration::from_secs(10);
const BLOCKED_FALLBACK_WINDOW: Duration = Duration::from_secs(8);
const LEGACY_WINDOW: Duration = Duration::from_secs(12);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PunchMode {
    Direct,
    Linear,
    BothLinear,
    RandomCone,
    RandomLinear,
    BothRandom,
    Fallback,
    BlockedFallback,
}

/// 本机资源参数。环境变量只能调这些，不能改窗口时长。
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct PunchResources {
    pub extra_ports: Option<usize>,
    pub random_probes: Option<usize>,
    pub batch: Option<usize>,
}

impl PunchResources {
    pub(super) fn from_env() -> Self {
        let parse = |name: &str| {
            std::env::var(name)
                .ok()
                .and_then(|v| v.trim().parse::<usize>().ok())
        };
        Self {
            extra_ports: parse("AIRHAND_PUNCH_EXTRA_PORTS"),
            random_probes: parse("AIRHAND_PUNCH_RANDOM_PROBES"),
            batch: parse("AIRHAND_PUNCH_BATCH"),
        }
    }

    fn extra_ports(self, fallback_round: bool) -> usize {
        let base = self
            .extra_ports
            .unwrap_or(RANDOM_CONE_EXTRA_PORTS)
            .min(RANDOM_CONE_FALLBACK_EXTRA_PORTS);
        if fallback_round {
            base.saturating_mul(2).min(RANDOM_CONE_FALLBACK_EXTRA_PORTS)
        } else {
            base
        }
    }

    fn random_probes(self, multi_socket: bool) -> usize {
        let wanted = self.random_probes.unwrap_or(MAX_RANDOM_TARGETS).min(1000);
        if multi_socket {
            wanted
        } else {
            wanted.min(SMALL_RANDOM_PROBES)
        }
    }

    fn random_batch(self) -> usize {
        self.batch.unwrap_or(RANDOM_BATCH).clamp(1, 100)
    }

    fn extra_batch(self) -> usize {
        match self.batch {
            Some(b) => b.saturating_mul(2).clamp(1, 200),
            None => EXTRA_PORT_BATCH,
        }
    }
}

/// 一轮打洞的预算（两端由同一张模式表推导）。
#[derive(Debug, Clone, Copy)]
pub(super) struct PunchBudget {
    pub mode: PunchMode,
    pub duration: Duration,
    pub base_targets: usize,
    pub predicted_targets: usize,
    pub random_targets: usize,
    pub extra_ports: usize,
    pub batch: usize,
    pub random_batch: usize,
    pub extra_batch: usize,
    pub total_budget: Option<Duration>,
}

impl PunchBudget {
    pub(super) fn duration(&self) -> Duration {
        self.duration
    }
}

/// 对称映射表：本地 NAT × 远端 NAT → 打洞模式。
pub(super) fn mode_for(local: NatType, remote: NatType) -> PunchMode {
    use NatType::*;
    let local = match local {
        Unknown(_) => Unclassified,
        x => x,
    };
    let remote = match remote {
        Unknown(_) => Unclassified,
        x => x,
    };
    match (local, remote) {
        (Blocked, _) | (_, Blocked) => PunchMode::BlockedFallback,
        (Open | Cone, Open | Cone) => PunchMode::Direct,
        (Open | Cone, LinearSymmetric) | (LinearSymmetric, Open | Cone) => PunchMode::Linear,
        (LinearSymmetric, LinearSymmetric) => PunchMode::BothLinear,
        (RandomSymmetric, Cone) | (Cone, RandomSymmetric) => PunchMode::RandomCone,
        (Open, RandomSymmetric) | (RandomSymmetric, Open) => PunchMode::Direct,
        (LinearSymmetric, RandomSymmetric) | (RandomSymmetric, LinearSymmetric) => {
            PunchMode::RandomLinear
        }
        (RandomSymmetric, RandomSymmetric) => PunchMode::BothRandom,
        _ => PunchMode::Fallback,
    }
}

fn budget_for(
    mode: PunchMode,
    random_side: bool,
    cone_side: bool,
    remote_multi_socket: bool,
    resources: PunchResources,
    fallback_round: bool,
) -> PunchBudget {
    let base = MAX_BASE_TARGETS;
    let mut b = PunchBudget {
        mode,
        duration: match mode {
            PunchMode::Direct => DIRECT_WINDOW,
            PunchMode::Linear | PunchMode::BothLinear => LINEAR_WINDOW,
            PunchMode::RandomCone => RANDOM_CONE_WINDOW,
            PunchMode::RandomLinear => RANDOM_LINEAR_WINDOW,
            PunchMode::BothRandom => BOTH_RANDOM_WINDOW,
            PunchMode::Fallback => FALLBACK_WINDOW,
            PunchMode::BlockedFallback => BLOCKED_FALLBACK_WINDOW,
        },
        base_targets: base,
        predicted_targets: 0,
        random_targets: 0,
        extra_ports: 0,
        batch: BASE_BATCH,
        random_batch: EXTRA_BATCH,
        extra_batch: resources.extra_batch(),
        total_budget: None,
    };
    match mode {
        PunchMode::Direct | PunchMode::BlockedFallback => {}
        PunchMode::Linear => b.predicted_targets = MAX_PREDICTED_TARGETS,
        PunchMode::BothLinear => b.predicted_targets = 30,
        PunchMode::RandomCone => {
            b.total_budget = Some(RANDOM_CONE_TOTAL_BUDGET);
            if random_side {
                b.extra_ports = resources.extra_ports(fallback_round);
            }
            if cone_side {
                b.random_targets = resources.random_probes(remote_multi_socket);
                b.random_batch = resources.random_batch();
            }
        }
        PunchMode::RandomLinear => b.predicted_targets = MAX_PREDICTED_TARGETS,
        PunchMode::BothRandom => {
            b.predicted_targets = 16;
            b.extra_ports = resources.extra_ports(fallback_round);
            b.random_targets = resources.random_probes(remote_multi_socket);
            b.random_batch = resources.random_batch().min(BOTH_RANDOM_RANDOM_BATCH);
            b.total_budget = Some(RANDOM_CONE_TOTAL_BUDGET);
        }
        PunchMode::Fallback => {
            b.predicted_targets = 16;
            b.random_targets = resources.random_probes(false).min(32);
            b.random_batch = resources.random_batch();
        }
    }
    b
}

fn legacy_budget() -> PunchBudget {
    PunchBudget {
        mode: PunchMode::Fallback,
        duration: LEGACY_WINDOW,
        base_targets: MAX_BASE_TARGETS,
        predicted_targets: MAX_PREDICTED_TARGETS,
        random_targets: MAX_RANDOM_TARGETS_LEGACY,
        extra_ports: 0,
        batch: BASE_BATCH,
        random_batch: EXTRA_BATCH,
        extra_batch: 0,
        total_budget: None,
    }
}

/// 两端独立调用时必须得到互为镜像的同一对候选。
#[derive(Debug, Clone, Copy)]
pub(super) struct SelectedPair {
    pub a: DirectCandidate,
    pub b: DirectCandidate,
    pub a_nat: NatType,
    pub b_nat: NatType,
}

#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
pub(super) struct SelectedPairInfo {
    pub local: SocketAddr,
    pub remote: SocketAddr,
    pub local_group: u8,
    pub remote_group: u8,
    pub local_nat: NatType,
    pub remote_nat: NatType,
}

pub(super) struct PunchInputs<'a> {
    pub round: u32,
    pub local_candidates: &'a [DirectCandidate],
    pub local_group_nats: &'a [CandidateGroupNat],
    pub local_nat: NatType,
    pub local_slot_for_addr: &'a HashMap<SocketAddr, u16>,
    pub local_group_bind: &'a HashMap<u8, SocketAddr>,
    pub remote_candidates: &'a [DirectCandidate],
    pub remote_group_nats: &'a [CandidateGroupNat],
    pub remote_nat: NatType,
    pub remote_capabilities: u8,
    pub fallback_round: bool,
    pub resources: PunchResources,
}

#[derive(Debug, Clone)]
struct RandomProbeSource {
    groups: BTreeMap<IpAddr, BTreeSet<u16>>,
    limit: usize,
    excluded: Vec<SocketAddr>,
}

/// 一个会话一轮的打洞计划。
#[derive(Debug, Clone)]
pub(super) struct PunchPlan {
    budget: PunchBudget,
    base: Vec<SocketAddr>,
    predicted: Vec<SocketAddr>,
    random: Vec<SocketAddr>,
    random_source: Option<RandomProbeSource>,
    initial_dials: Vec<SocketAddr>,
    selected: Option<SelectedPairInfo>,
    regular_slot: Option<u16>,
    random_probe_slot: Option<u16>,
    extra_bind: Option<SocketAddr>,
    extra_targets: Vec<SocketAddr>,
}

fn supports_new_protocol(caps: u8) -> bool {
    caps & (DIRECT_CAP_GROUP_NATS | DIRECT_CAP_PUNCH_RESPONSE | DIRECT_CAP_MULTI_SOCKET)
        == (DIRECT_CAP_GROUP_NATS | DIRECT_CAP_PUNCH_RESPONSE | DIRECT_CAP_MULTI_SOCKET)
}

impl PunchPlan {
    pub(super) fn new(inputs: PunchInputs<'_>) -> Self {
        let local: Vec<DirectCandidate> = usable(inputs.local_candidates);
        let remote: Vec<DirectCandidate> = usable(inputs.remote_candidates);
        let local_addrs: Vec<SocketAddr> = local.iter().map(|c| canonical(c.addr)).collect();

        let legacy_peer =
            !supports_new_protocol(inputs.remote_capabilities) || inputs.remote_group_nats.is_empty();
        if legacy_peer {
            return Self::legacy(
                &local_addrs,
                &remote,
                inputs.remote_nat,
                inputs.local_nat,
                inputs.resources,
            );
        }

        let pair = select_pair(
            &local,
            inputs.local_group_nats,
            inputs.local_nat,
            &remote,
            inputs.remote_group_nats,
            inputs.remote_nat,
        );
        let Some(pair) = pair else {
            return Self::legacy(
                &local_addrs,
                &remote,
                inputs.remote_nat,
                inputs.local_nat,
                inputs.resources,
            );
        };

        let local_nat = pair.a_nat;
        let remote_nat = pair.b_nat;
        let selected_mode = mode_for(local_nat, remote_nat);
        // Direct 第一轮失败后，后续轮次升级为组合计划：保留 base 候选，同时两端
        // 开额外端口并做随机探测。round 来自双方同一轮提议，保证两端计划一致。
        let mode = if selected_mode == PunchMode::Direct && inputs.round >= 2 {
            PunchMode::BothRandom
        } else {
            selected_mode
        };
        let random_side = mode == PunchMode::RandomCone && local_nat == NatType::RandomSymmetric;
        let cone_side = mode == PunchMode::RandomCone && local_nat == NatType::Cone;
        let both_random = mode == PunchMode::BothRandom;
        let remote_multi = inputs.remote_capabilities & DIRECT_CAP_MULTI_SOCKET != 0;
        let mut budget = budget_for(
            mode,
            random_side,
            cone_side,
            remote_multi,
            inputs.resources,
            inputs.fallback_round,
        );

        let local_selected = canonical(pair.a.addr);
        let remote_selected = canonical(pair.b.addr);
        let regular_slot = inputs.local_slot_for_addr.get(&local_selected).copied();
        let group_bind = inputs
            .local_group_bind
            .get(&pair.a.group)
            .copied()
            .map(|a| SocketAddr::new(a.ip(), 0))
            .filter(|a| super::usable_ip(a.ip()));
        let selected = SelectedPairInfo {
            local: local_selected,
            remote: remote_selected,
            local_group: pair.a.group,
            remote_group: pair.b.group,
            local_nat,
            remote_nat,
        };

        // RandomCone 的目标必须是公网候选；选到 host 时退回该组全部公网候选。
        // 其它模式保留全部公告候选（BlockedFallback 也借此保留局域网 host 候选）。
        let mut targets = if mode == PunchMode::RandomCone {
            if pair.b.kind == CandidateKind::Host
                || super::is_private_host_ip(remote_selected.ip())
            {
                let public = public_targets_in_group(&remote, pair.b.group);
                if public.is_empty() {
                    vec![remote_selected]
                } else {
                    public
                }
            } else {
                vec![remote_selected]
            }
        } else {
            let mut v = vec![remote_selected];
            for c in &remote {
                let addr = canonical(c.addr);
                if !v.contains(&addr) {
                    v.push(addr);
                }
            }
            v
        };
        targets.retain(|a| !local_addrs.contains(a) && a.port() != 0);
        targets.dedup();
        targets.truncate(budget.base_targets);
        let base = targets;

        let both_random_extra_targets = if both_random {
            if super::is_private_host_ip(remote_selected.ip()) {
                let public = public_targets_in_group(&remote, pair.b.group);
                if public.is_empty() {
                    None
                } else {
                    Some(public)
                }
            } else {
                Some(vec![remote_selected])
            }
        } else {
            None
        };

        let srflx = srflx_ports_by_ip(&remote);
        let cone_groups = if cone_side {
            let group_ports = srflx_ports_by_ip_for_group(&remote, pair.b.group);
            if group_ports.is_empty() {
                srflx.clone()
            } else {
                group_ports
            }
        } else {
            srflx.clone()
        };

        let mut predicted = Vec::new();
        let mut random = Vec::new();
        let mut random_source_groups: Option<BTreeMap<IpAddr, BTreeSet<u16>>> = None;
        match mode {
            PunchMode::Direct | PunchMode::BlockedFallback => {}
            PunchMode::Linear => {
                if remote_nat == NatType::LinearSymmetric {
                    predict_linear(&srflx, budget.predicted_targets, &mut predicted);
                }
            }
            PunchMode::BothLinear => {
                predict_linear(&srflx, budget.predicted_targets, &mut predicted);
            }
            PunchMode::RandomCone => {
                if cone_side {
                    probe_random(&cone_groups, &mut random, budget.random_targets);
                    random_source_groups = Some(cone_groups.clone());
                }
            }
            PunchMode::RandomLinear => {
                if local_nat == NatType::RandomSymmetric
                    && remote_nat == NatType::LinearSymmetric
                {
                    predict_linear(&srflx, budget.predicted_targets, &mut predicted);
                }
            }
            PunchMode::BothRandom => {
                predict_linear(&srflx, budget.predicted_targets, &mut predicted);
                probe_random(&srflx, &mut random, budget.random_targets);
                random_source_groups = Some(srflx.clone());
            }
            PunchMode::Fallback => {
                predict_linear(&srflx, budget.predicted_targets, &mut predicted);
                if is_symmetric(local_nat) || is_symmetric(remote_nat) {
                    probe_random(&srflx, &mut random, budget.random_targets);
                    random_source_groups = Some(srflx.clone());
                }
            }
        }
        for list in [&mut predicted, &mut random] {
            list.retain(|a| !base.contains(a) && !local_addrs.contains(a) && a.port() != 0);
            list.dedup();
        }
        predicted.truncate(budget.predicted_targets);
        random.truncate(budget.random_targets);
        if random.len() < budget.random_targets {
            top_up_random(&cone_groups, &mut random, budget.random_targets, &base, &local_addrs);
        }
        let random_source = random_source_groups.and_then(|groups| {
            (budget.random_targets > 0 && !groups.is_empty()).then(|| RandomProbeSource {
                groups,
                limit: budget.random_targets,
                excluded: base.iter().chain(local_addrs.iter()).copied().collect(),
            })
        });

        let mut initial_dials = base.clone();
        for addr in &predicted {
            if initial_dials.len() >= MAX_INITIAL_DIALS {
                break;
            }
            if !initial_dials.contains(addr) {
                initial_dials.push(*addr);
            }
        }

        let extra_targets_for_mode = if random_side {
            Some(base.clone())
        } else {
            both_random_extra_targets
        };
        let (extra_bind, extra_targets) = if random_side || both_random {
            match (group_bind, extra_targets_for_mode) {
                (Some(bind), Some(targets)) if !targets.is_empty() => {
                    budget.extra_ports = budget.extra_ports.min(usize::from(u16::MAX));
                    (Some(bind), targets)
                }
                _ => {
                    budget.extra_ports = 0;
                    (None, Vec::new())
                }
            }
        } else {
            budget.extra_ports = 0;
            (None, Vec::new())
        };

        Self {
            budget,
            base,
            predicted,
            random,
            random_source,
            initial_dials,
            selected: Some(selected),
            regular_slot,
            random_probe_slot: regular_slot,
            extra_bind,
            extra_targets,
        }
    }

    fn legacy(
        local_addrs: &[SocketAddr],
        remote: &[DirectCandidate],
        remote_nat: NatType,
        local_nat: NatType,
        resources: PunchResources,
    ) -> Self {
        let mut base = Vec::new();
        for c in remote {
            let addr = canonical(c.addr);
            if addr.port() == 0 || local_addrs.contains(&addr) || base.contains(&addr) {
                continue;
            }
            base.push(addr);
            if base.len() >= MAX_BASE_TARGETS {
                break;
            }
        }
        let srflx = srflx_ports_by_ip(remote);
        let mut predicted = Vec::new();
        let mut random = Vec::new();
        match remote_nat {
            NatType::LinearSymmetric => {
                predict_linear(&srflx, MAX_PREDICTED_TARGETS, &mut predicted);
                if is_symmetric(local_nat) {
                    probe_random(&srflx, &mut random, resources.random_probes(false).min(MAX_RANDOM_TARGETS_LEGACY));
                }
            }
            NatType::RandomSymmetric => {
                probe_random(&srflx, &mut random, resources.random_probes(false).min(MAX_RANDOM_TARGETS_LEGACY));
                predict_linear(&srflx, MAX_PREDICTED_TARGETS, &mut predicted);
            }
            NatType::Unclassified | NatType::Blocked => {
                predict_linear(&srflx, MAX_PREDICTED_TARGETS, &mut predicted);
                if is_symmetric(local_nat) {
                    probe_random(&srflx, &mut random, resources.random_probes(false).min(MAX_RANDOM_TARGETS_LEGACY));
                }
            }
            _ => {}
        }
        for list in [&mut predicted, &mut random] {
            list.retain(|a| !base.contains(a) && !local_addrs.contains(a) && a.port() != 0);
            list.dedup();
        }
        predicted.truncate(MAX_PREDICTED_TARGETS);
        random.truncate(MAX_RANDOM_TARGETS_LEGACY);
        let mut initial_dials = base.clone();
        for addr in &predicted {
            if initial_dials.len() >= MAX_INITIAL_DIALS {
                break;
            }
            if !initial_dials.contains(addr) {
                initial_dials.push(*addr);
            }
        }
        Self {
            budget: legacy_budget(),
            base,
            predicted,
            random,
            random_source: None,
            initial_dials,
            selected: None,
            regular_slot: None,
            random_probe_slot: None,
            extra_bind: None,
            extra_targets: Vec::new(),
        }
    }

    pub(super) fn mode(&self) -> PunchMode {
        self.budget.mode
    }

    pub(super) fn budget(&self) -> PunchBudget {
        self.budget
    }

    pub(super) fn selected(&self) -> Option<SelectedPairInfo> {
        self.selected
    }

    pub(super) fn regular_slot(&self) -> Option<u16> {
        self.regular_slot
    }

    pub(super) fn random_probe_slot(&self) -> Option<u16> {
        self.random_probe_slot
    }

    pub(super) fn extra_bind(&self) -> Option<SocketAddr> {
        self.extra_bind
    }

    pub(super) fn extra_targets(&self) -> &[SocketAddr] {
        &self.extra_targets
    }

    #[cfg(test)]
    pub(super) fn base(&self) -> &[SocketAddr] {
        &self.base
    }

    #[cfg(test)]
    pub(super) fn predicted(&self) -> &[SocketAddr] {
        &self.predicted
    }

    #[cfg(test)]
    pub(super) fn random(&self) -> &[SocketAddr] {
        &self.random
    }

    /// 一开始就可以发起 QUIC 尝试的候选（公告 + 端口预测；随机端口只发打洞包）。
    pub(super) fn initial_dials(&self) -> &[SocketAddr] {
        &self.initial_dials
    }
}

/// 根据本端候选集和对端 offer 生成一轮打洞计划（自动处理旧端兼容和组 NAT 回退）。
pub(super) fn plan_for_offer(
    local: &CandidateSet,
    offer: &DirectOffer,
    fallback_round: bool,
) -> PunchPlan {
    let remote = pool::usable_candidates(&pool::offer_candidates(offer));
    let local_group_nats = local.group_nats();
    let local_bind = local.group_bind_map();
    let remote_group_nats = pool::offer_group_nats(offer);
    PunchPlan::new(PunchInputs {
        round: offer.round,
        local_candidates: &local.candidates,
        local_group_nats: &local_group_nats,
        local_nat: local.nat,
        local_slot_for_addr: &local.slot_for_addr,
        local_group_bind: &local_bind,
        remote_candidates: &remote,
        remote_group_nats: &remote_group_nats,
        remote_nat: offer.nat.unwrap_or(NatType::Unclassified),
        remote_capabilities: offer.capabilities.unwrap_or(0),
        fallback_round,
        resources: PunchResources::from_env(),
    })
}

/// 对称的候选配对：输入两端各自的候选和组 NAT 类型，输出双方选中的候选。
pub(super) fn select_pair(
    a_candidates: &[DirectCandidate],
    a_group_nats: &[CandidateGroupNat],
    a_fallback: NatType,
    b_candidates: &[DirectCandidate],
    b_group_nats: &[CandidateGroupNat],
    b_fallback: NatType,
) -> Option<SelectedPair> {
    best_pair(
        a_candidates,
        a_group_nats,
        a_fallback,
        b_candidates,
        b_group_nats,
        b_fallback,
        true,
    )
    .or_else(|| {
        best_pair(
            a_candidates,
            a_group_nats,
            a_fallback,
            b_candidates,
            b_group_nats,
            b_fallback,
            false,
        )
    })
}

fn best_pair(
    a_candidates: &[DirectCandidate],
    a_group_nats: &[CandidateGroupNat],
    a_fallback: NatType,
    b_candidates: &[DirectCandidate],
    b_group_nats: &[CandidateGroupNat],
    b_fallback: NatType,
    require_public_cone: bool,
) -> Option<SelectedPair> {
    let a_counts = group_counts(a_candidates);
    let b_counts = group_counts(b_candidates);
    let mut best: Option<(i64, PairKey, SelectedPair)> = None;
    for a in a_candidates {
        if a.kind == CandidateKind::Relay || a.addr.port() == 0 {
            continue;
        }
        for b in b_candidates {
            if b.kind == CandidateKind::Relay || b.addr.port() == 0 {
                continue;
            }
            if a.addr.is_ipv4() != b.addr.is_ipv4() {
                continue;
            }
            let a_nat = candidate_nat(a, a_group_nats, a_fallback);
            let b_nat = candidate_nat(b, b_group_nats, b_fallback);
            let mode = mode_for(a_nat, b_nat);
            if require_public_cone && mode == PunchMode::RandomCone {
                if matches!(a_nat, NatType::Open | NatType::Cone)
                    && a.kind != CandidateKind::ServerReflexive
                {
                    continue;
                }
                if matches!(b_nat, NatType::Open | NatType::Cone)
                    && b.kind != CandidateKind::ServerReflexive
                {
                    continue;
                }
            }
            let score = pair_score(a, b, a_nat, b_nat, mode, &a_counts, &b_counts);
            let key = pair_key(a.addr, b.addr);
            let replace = match &best {
                None => true,
                Some((old_score, old_key, _)) => {
                    score > *old_score || (score == *old_score && key < *old_key)
                }
            };
            if replace {
                best = Some((
                    score,
                    key,
                    SelectedPair {
                        a: *a,
                        b: *b,
                        a_nat,
                        b_nat,
                    },
                ));
            }
        }
    }
    best.map(|(_, _, pair)| pair)
}

type AddrKey = (u8, [u8; 16], u16);
type PairKey = (AddrKey, AddrKey);

fn addr_key(addr: SocketAddr) -> AddrKey {
    let addr = canonical(addr);
    let mut bytes = [0u8; 16];
    match addr.ip() {
        IpAddr::V4(ip) => {
            bytes[..4].copy_from_slice(&ip.octets());
            (4, bytes, addr.port())
        }
        IpAddr::V6(ip) => {
            bytes = ip.octets();
            (6, bytes, addr.port())
        }
    }
}

fn pair_key(a: SocketAddr, b: SocketAddr) -> PairKey {
    let ka = addr_key(a);
    let kb = addr_key(b);
    if ka <= kb { (ka, kb) } else { (kb, ka) }
}

fn group_counts(candidates: &[DirectCandidate]) -> HashMap<u8, usize> {
    let mut counts = HashMap::new();
    for c in candidates {
        *counts.entry(c.group).or_insert(0usize) += 1;
    }
    counts
}

fn candidate_nat(
    candidate: &DirectCandidate,
    group_nats: &[CandidateGroupNat],
    fallback: NatType,
) -> NatType {
    let family = if candidate.addr.is_ipv4() { 1 } else { 2 };
    group_nats
        .iter()
        .find(|g| g.group == candidate.group && g.family == family)
        .map(|g| g.nat)
        .unwrap_or(fallback)
}

fn mode_bonus(mode: PunchMode) -> i64 {
    match mode {
        PunchMode::Direct => 10,
        PunchMode::Linear => 8,
        PunchMode::BothLinear => 6,
        PunchMode::RandomCone => 5,
        PunchMode::RandomLinear => 4,
        PunchMode::Fallback => 3,
        PunchMode::BothRandom => 2,
        PunchMode::BlockedFallback => 1,
    }
}

fn nat_bonus(nat: NatType) -> i64 {
    match nat {
        NatType::Open => 5,
        NatType::Cone => 4,
        NatType::Unclassified => 0,
        NatType::LinearSymmetric => 1,
        NatType::RandomSymmetric => -1,
        NatType::Blocked => -5,
        NatType::Unknown(_) => 0,
    }
}

fn pair_score(
    a: &DirectCandidate,
    b: &DirectCandidate,
    a_nat: NatType,
    b_nat: NatType,
    mode: PunchMode,
    a_counts: &HashMap<u8, usize>,
    b_counts: &HashMap<u8, usize>,
) -> i64 {
    let counts = *a_counts.get(&a.group).unwrap_or(&0) as i64
        + *b_counts.get(&b.group).unwrap_or(&0) as i64;
    mode_bonus(mode) * 100_000
        + (a.priority as i64 + b.priority as i64) * 10
        + counts * 100
        + (nat_bonus(a_nat) + nat_bonus(b_nat)) * 1_000
}

fn public_targets_in_group(remote: &[DirectCandidate], group: u8) -> Vec<SocketAddr> {
    remote
        .iter()
        .filter(|c| {
            c.group == group
                && c.kind != CandidateKind::Relay
                && !super::is_private_host_ip(c.addr.ip())
        })
        .map(|c| canonical(c.addr))
        .collect()
}

fn usable(candidates: &[DirectCandidate]) -> Vec<DirectCandidate> {
    let mut out = Vec::new();
    for c in candidates {
        let addr = canonical(c.addr);
        if c.kind == CandidateKind::Relay || addr.port() == 0 || !super::usable_ip(addr.ip()) {
            continue;
        }
        let c = DirectCandidate { addr, ..*c };
        if let Some(existing) = out.iter_mut().find(|x: &&mut DirectCandidate| x.addr == addr) {
            if c.priority > existing.priority {
                *existing = c;
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// 定时轮转发包：每 150 ms 发一批 base，隔一次再发一批 predicted/random/额外端口。
pub(super) struct PunchTicker {
    plan: PunchPlan,
    tick: tokio::time::Interval,
    step: u64,
    random_step: usize,
}

#[derive(Debug, Default)]
pub(super) struct PunchBatch {
    pub targets: Vec<SocketAddr>,
    pub random: Vec<SocketAddr>,
    pub extra_step: Option<usize>,
}

impl PunchTicker {
    pub(super) fn new(plan: PunchPlan) -> Self {
        let mut tick = tokio::time::interval(Duration::from_millis(150));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        Self {
            plan,
            tick,
            step: 0,
            random_step: 0,
        }
    }

    fn refresh_random(&mut self) {
        let Some(source) = self.plan.random_source.as_ref() else {
            return;
        };
        let batch = self.plan.budget.random_batch.max(1);
        let cycles = self.plan.random.len().div_ceil(batch).max(1);
        if !self.random_step.is_multiple_of(cycles) {
            return;
        }
        let groups = source.groups.clone();
        let limit = source.limit;
        let excluded = source.excluded.clone();
        let mut fresh = Vec::with_capacity(limit);
        probe_random(&groups, &mut fresh, limit);
        fresh.retain(|a| !excluded.contains(a) && a.port() != 0);
        fresh.dedup();
        if fresh.len() < limit {
            top_up_random(&groups, &mut fresh, limit, &excluded, &[]);
        }
        fresh.truncate(limit);
        if !fresh.is_empty() {
            self.plan.random = fresh;
        }
    }

    pub(super) async fn tick(&mut self) -> PunchBatch {
        self.tick.tick().await;
        self.step = self.step.wrapping_add(1);
        let mut batch = PunchBatch::default();
        rotate_take(
            &self.plan.base,
            (self.step - 1) as usize,
            self.plan.budget.batch,
            &mut batch.targets,
        );
        if self.step.is_multiple_of(2) {
            let extra_step = (self.step / 2 - 1) as usize;
            rotate_take(
                &self.plan.predicted,
                extra_step,
                EXTRA_BATCH,
                &mut batch.targets,
            );
            self.refresh_random();
            rotate_take(
                &self.plan.random,
                self.random_step,
                self.plan.budget.random_batch,
                &mut batch.random,
            );
            self.random_step = self.random_step.wrapping_add(1);
            if self.plan.budget.extra_ports > 0 && !self.plan.extra_targets.is_empty() {
                batch.extra_step = Some(extra_step);
            }
        }
        batch
    }
}

fn rotate_take(list: &[SocketAddr], step: usize, count: usize, out: &mut Vec<SocketAddr>) {
    if list.is_empty() || count == 0 {
        return;
    }
    let start = step.wrapping_mul(count) % list.len();
    for i in 0..count.min(list.len()) {
        let addr = list[(start + i) % list.len()];
        if !out.contains(&addr) {
            out.push(addr);
        }
    }
}

fn is_symmetric(nat: NatType) -> bool {
    matches!(nat, NatType::LinearSymmetric | NatType::RandomSymmetric)
}

fn srflx_ports_by_ip(remote: &[DirectCandidate]) -> BTreeMap<IpAddr, BTreeSet<u16>> {
    let mut out: BTreeMap<IpAddr, BTreeSet<u16>> = BTreeMap::new();
    for c in remote {
        if c.kind == CandidateKind::ServerReflexive && c.addr.port() != 0 {
            out.entry(c.addr.ip()).or_default().insert(c.addr.port());
        }
    }
    if out.is_empty() {
        for c in remote {
            if c.addr.port() != 0 && !super::is_private_host_ip(c.addr.ip()) {
                out.entry(c.addr.ip()).or_default().insert(c.addr.port());
            }
        }
    }
    out
}

fn srflx_ports_by_ip_for_group(
    remote: &[DirectCandidate],
    group: u8,
) -> BTreeMap<IpAddr, BTreeSet<u16>> {
    let in_group: Vec<DirectCandidate> = remote
        .iter()
        .copied()
        .filter(|c| c.group == group)
        .collect();
    let mut out = srflx_ports_by_ip(&in_group);
    out.retain(|ip, _| !super::is_private_host_ip(*ip));
    out
}

fn predict_linear(
    groups: &BTreeMap<IpAddr, BTreeSet<u16>>,
    limit: usize,
    out: &mut Vec<SocketAddr>,
) {
    if groups.is_empty() || limit == 0 {
        return;
    }
    let per_ip = (limit / groups.len().max(1)).max(8);
    for (ip, ports) in groups {
        if out.len() >= limit {
            break;
        }
        let ports: Vec<u16> = ports.iter().copied().collect();
        let mut step = 1i32;
        if ports.len() >= 2 {
            let mut counts: BTreeMap<i32, usize> = BTreeMap::new();
            for w in ports.windows(2) {
                let d = w[1] as i32 - w[0] as i32;
                if d != 0 && d.abs() <= 64 {
                    *counts.entry(d).or_default() += 1;
                }
            }
            if let Some((&d, _)) = counts.iter().max_by_key(|(_, n)| **n) {
                step = d;
            }
        }

        let mut local = Vec::new();
        if let Some(&last) = ports.last() {
            push_steps(&mut local, *ip, last, step, 8);
        }
        if let Some(&first) = ports.first() {
            push_steps(&mut local, *ip, first, -step, 4);
        }
        for delta in [1i16, -1, 2, -2, 3, -3, 4, -4] {
            for &port in &ports {
                if let Some(p) = port.checked_add_signed(delta) {
                    push_addr(&mut local, *ip, p);
                }
            }
        }
        if let Some(&last) = ports.last() {
            push_steps(&mut local, *ip, last, step, 16);
        }
        if let Some(&first) = ports.first() {
            push_steps(&mut local, *ip, first, -step, 8);
        }
        for delta in [5i16, -5, 6, -6, 7, -7, 8, -8] {
            for &port in &ports {
                if let Some(p) = port.checked_add_signed(delta) {
                    push_addr(&mut local, *ip, p);
                }
            }
        }

        local.truncate(per_ip);
        for addr in local {
            if out.len() >= limit {
                break;
            }
            push_addr(out, addr.ip(), addr.port());
        }
    }
}

fn push_steps(out: &mut Vec<SocketAddr>, ip: IpAddr, from: u16, delta: i32, count: i32) {
    for k in 1..=count {
        if let Some(p) = from.checked_add_signed((delta * k) as i16) {
            push_addr(out, ip, p);
        }
    }
}

fn probe_random(groups: &BTreeMap<IpAddr, BTreeSet<u16>>, out: &mut Vec<SocketAddr>, limit: usize) {
    if groups.is_empty() || limit == 0 {
        return;
    }
    let start_len = out.len();
    let ips: Vec<_> = groups.iter().collect();
    let per_ip = (limit / ips.len()).max(1);
    let mut rng = rand::rng();
    for (ip, ports) in &ips {
        let before = out.len();
        let mut near = Vec::new();
        for delta in [
            1i16, -1, 2, -2, 3, -3, 4, -4, 5, -5, 6, -6, 7, -7, 8, -8, 9, -9, 10, -10, 11, -11,
            12, -12, 13, -13, 14, -14, 15, -15, 16, -16,
        ] {
            for &port in ports.iter() {
                if let Some(p) = port.checked_add_signed(delta) {
                    push_addr(&mut near, **ip, p);
                }
            }
        }
        let near_limit = (per_ip / 2).max(1);
        near.truncate(near_limit);
        for addr in near {
            if out.len() >= start_len + limit {
                return;
            }
            push_addr(out, addr.ip(), addr.port());
        }
        let mut attempts = 0usize;
        while out.len().saturating_sub(before) < per_ip
            && out.len() < start_len + limit
            && attempts < per_ip.saturating_mul(4).max(16)
        {
            attempts += 1;
            let p = match rng.random_range(0..3) {
                0 => rng.random_range(1024..=32767),
                1 => rng.random_range(32768..=60999),
                _ => rng.random_range(61000..=65535),
            };
            push_addr(out, **ip, p);
        }
    }
    out.truncate(start_len + limit);
}

fn top_up_random(
    groups: &BTreeMap<IpAddr, BTreeSet<u16>>,
    out: &mut Vec<SocketAddr>,
    limit: usize,
    excluded: &[SocketAddr],
    local: &[SocketAddr],
) {
    if out.len() >= limit || groups.is_empty() {
        return;
    }
    let ips: Vec<IpAddr> = groups.keys().copied().collect();
    let mut rng = rand::rng();
    let mut attempts = 0usize;
    let mut idx = 0usize;
    while out.len() < limit && attempts < limit.saturating_mul(8).max(64) {
        attempts += 1;
        let ip = ips[idx % ips.len()];
        idx += 1;
        let p = match rng.random_range(0..3) {
            0 => rng.random_range(1024..=32767),
            1 => rng.random_range(32768..=60999),
            _ => rng.random_range(61000..=65535),
        };
        let addr = SocketAddr::new(ip, p);
        if excluded.contains(&addr) || local.contains(&addr) || out.contains(&addr) {
            continue;
        }
        out.push(addr);
    }
}

fn push_addr(out: &mut Vec<SocketAddr>, ip: IpAddr, port: u16) {
    if port == 0 {
        return;
    }
    let addr = SocketAddr::new(ip, port);
    if !out.contains(&addr) {
        out.push(addr);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use airhand_proto::session::{
        CandidateGroupNat, CandidateKind, DIRECT_CAP_ALL, DirectCandidate,
    };

    fn candidate(addr: &str, kind: CandidateKind) -> DirectCandidate {
        DirectCandidate {
            addr: addr.parse().unwrap(),
            kind,
            priority: 100,
            group: 0,
        }
    }

    fn group_nat(group: u8, nat: NatType) -> CandidateGroupNat {
        CandidateGroupNat {
            group,
            family: 1,
            nat,
        }
    }

    fn plan_with(
        local_nat: NatType,
        remote_nat: NatType,
        remote_caps: u8,
        fallback_round: bool,
        local: &[DirectCandidate],
        remote: &[DirectCandidate],
    ) -> PunchPlan {
        plan_with_round(
            local_nat,
            remote_nat,
            remote_caps,
            fallback_round,
            1,
            local,
            remote,
        )
    }

    fn plan_with_round(
        local_nat: NatType,
        remote_nat: NatType,
        remote_caps: u8,
        fallback_round: bool,
        round: u32,
        local: &[DirectCandidate],
        remote: &[DirectCandidate],
    ) -> PunchPlan {
        let local_group_nats = vec![group_nat(0, local_nat)];
        let remote_group_nats = if remote_caps & DIRECT_CAP_GROUP_NATS != 0 {
            vec![group_nat(0, remote_nat)]
        } else {
            Vec::new()
        };
        let mut slot_for_addr = HashMap::new();
        for c in local {
            slot_for_addr.insert(canonical(c.addr), 0);
        }
        let mut group_bind = HashMap::new();
        group_bind.insert(0u8, "127.0.0.1:0".parse().unwrap());
        PunchPlan::new(PunchInputs {
            round,
            local_candidates: local,
            local_group_nats: &local_group_nats,
            local_nat,
            local_slot_for_addr: &slot_for_addr,
            local_group_bind: &group_bind,
            remote_candidates: remote,
            remote_group_nats: &remote_group_nats,
            remote_nat,
            remote_capabilities: remote_caps,
            fallback_round,
            resources: PunchResources::default(),
        })
    }

    fn simple_plan(local_nat: NatType, remote_nat: NatType, fallback: bool) -> PunchPlan {
        let local = vec![candidate("192.168.1.2:5000", CandidateKind::Host)];
        let remote = vec![
            candidate("203.0.113.9:5000", CandidateKind::ServerReflexive),
            candidate("192.168.1.20:5000", CandidateKind::Host),
        ];
        plan_with(local_nat, remote_nat, DIRECT_CAP_ALL, fallback, &local, &remote)
    }

    fn both_random_plan(fallback_round: bool) -> PunchPlan {
        let local = vec![candidate("192.168.1.2:5000", CandidateKind::Host)];
        let remote = vec![candidate("203.0.113.9:5000", CandidateKind::ServerReflexive)];
        plan_with(
            NatType::RandomSymmetric,
            NatType::RandomSymmetric,
            DIRECT_CAP_ALL,
            fallback_round,
            &local,
            &remote,
        )
    }

    #[test]
    fn both_random_uses_joint_budget() {
        let plan = both_random_plan(false);
        assert_eq!(plan.mode(), PunchMode::BothRandom);
        assert_eq!(plan.budget().duration(), Duration::from_secs(6));
        assert_eq!(plan.budget().random_targets, 500);
        assert_eq!(plan.budget().random_batch, 20);
        assert_eq!(plan.budget().total_budget, Some(RANDOM_CONE_TOTAL_BUDGET));

        let fallback = both_random_plan(true);
        assert_eq!(fallback.mode(), PunchMode::BothRandom);
        assert_eq!(fallback.budget().duration(), Duration::from_secs(6));
        assert_eq!(fallback.budget().random_targets, 500);
        assert_eq!(fallback.budget().random_batch, 20);
        assert_eq!(fallback.budget().total_budget, Some(RANDOM_CONE_TOTAL_BUDGET));
    }

    #[test]
    fn both_random_plan_opens_extra_sockets_and_probes_random_ports() {
        let plan = both_random_plan(false);
        assert_eq!(plan.budget().extra_ports, 150);
        assert_eq!(plan.extra_bind(), Some("127.0.0.1:0".parse().unwrap()));
        assert_eq!(
            plan.extra_targets(),
            &["203.0.113.9:5000".parse().unwrap()]
        );
        assert_eq!(plan.random().len(), 500);
        assert!(plan.initial_dials().contains(&"203.0.113.9:5000".parse().unwrap()));

        let fallback = both_random_plan(true);
        assert_eq!(fallback.budget().extra_ports, 300);
    }

    #[tokio::test]
    async fn both_random_ticker_emits_extra_and_random_batches() {
        let plan = both_random_plan(false);
        let mut ticker = PunchTicker::new(plan);
        let _ = ticker.tick().await;
        let batch = ticker.tick().await;
        assert!(batch.extra_step.is_some());
        assert_eq!(batch.random.len(), 20);
    }

    #[test]
    fn direct_failure_escalates_to_combined_plan_from_round_two() {
        let local = vec![candidate("192.168.1.2:5000", CandidateKind::Host)];
        let remote = vec![
            candidate("203.0.113.9:5000", CandidateKind::ServerReflexive),
            candidate("192.168.1.20:5000", CandidateKind::Host),
        ];

        let first = plan_with_round(
            NatType::Cone,
            NatType::Cone,
            DIRECT_CAP_ALL,
            false,
            1,
            &local,
            &remote,
        );
        assert_eq!(first.mode(), PunchMode::Direct);
        assert_eq!(first.budget().duration(), Duration::from_secs(10));
        assert_eq!(first.budget().extra_ports, 0);
        assert!(first.random().is_empty());
        assert!(first.extra_bind().is_none());

        let second = plan_with_round(
            NatType::Cone,
            NatType::Cone,
            DIRECT_CAP_ALL,
            false,
            2,
            &local,
            &remote,
        );
        assert_eq!(second.mode(), PunchMode::BothRandom);
        assert_eq!(second.budget().duration(), Duration::from_secs(6));
        assert_eq!(second.budget().extra_ports, 150);
        assert_eq!(second.budget().random_targets, 500);
        assert_eq!(second.budget().random_batch, 20);
        assert_eq!(second.budget().total_budget, Some(RANDOM_CONE_TOTAL_BUDGET));
        assert_eq!(second.extra_bind(), Some("127.0.0.1:0".parse().unwrap()));
        assert_eq!(
            second.extra_targets(),
            &["203.0.113.9:5000".parse().unwrap()]
        );
        assert_eq!(second.random().len(), 500);
        assert!(second.base().contains(&"203.0.113.9:5000".parse().unwrap()));
        assert!(second.base().contains(&"192.168.1.20:5000".parse().unwrap()));

        let fallback = plan_with_round(
            NatType::Cone,
            NatType::Cone,
            DIRECT_CAP_ALL,
            true,
            2,
            &local,
            &remote,
        );
        assert_eq!(fallback.budget().extra_ports, 300);
    }

    #[test]
    fn resource_overrides_do_not_change_punch_window() {
        let local = vec![candidate("192.168.1.2:5000", CandidateKind::Host)];
        let remote = vec![candidate("203.0.113.9:5000", CandidateKind::ServerReflexive)];
        let local_group_nats = vec![group_nat(0, NatType::RandomSymmetric)];
        let remote_group_nats = vec![group_nat(0, NatType::Cone)];
        let mut slot_for_addr = HashMap::new();
        slot_for_addr.insert("192.168.1.2:5000".parse().unwrap(), 0);
        let mut group_bind = HashMap::new();
        group_bind.insert(0u8, "127.0.0.1:0".parse().unwrap());
        let resources = PunchResources {
            extra_ports: Some(10),
            random_probes: Some(50),
            batch: Some(4),
        };
        let plan = PunchPlan::new(PunchInputs {
            round: 1,
            local_candidates: &local,
            local_group_nats: &local_group_nats,
            local_nat: NatType::RandomSymmetric,
            local_slot_for_addr: &slot_for_addr,
            local_group_bind: &group_bind,
            remote_candidates: &remote,
            remote_group_nats: &remote_group_nats,
            remote_nat: NatType::Cone,
            remote_capabilities: DIRECT_CAP_ALL,
            fallback_round: false,
            resources,
        });
        assert_eq!(plan.budget().duration(), Duration::from_secs(6));
        assert_eq!(plan.budget().extra_ports, 10);
        assert_eq!(plan.budget().total_budget, Some(RANDOM_CONE_TOTAL_BUDGET));
        let cone = PunchPlan::new(PunchInputs {
            round: 1,
            local_candidates: &local,
            local_group_nats: &remote_group_nats,
            local_nat: NatType::Cone,
            local_slot_for_addr: &slot_for_addr,
            local_group_bind: &group_bind,
            remote_candidates: &remote,
            remote_group_nats: &local_group_nats,
            remote_nat: NatType::RandomSymmetric,
            remote_capabilities: DIRECT_CAP_ALL,
            fallback_round: false,
            resources,
        });
        assert_eq!(cone.budget().duration(), Duration::from_secs(6));
        assert_eq!(cone.budget().random_targets, 50);
        assert_eq!(cone.budget().random_batch, 4);
    }

    #[test]
    fn mode_table_covers_all_known_nat_pairs_and_is_symmetric() {
        let types = [
            NatType::Unclassified,
            NatType::Open,
            NatType::Cone,
            NatType::LinearSymmetric,
            NatType::RandomSymmetric,
            NatType::Blocked,
        ];
        for &a in &types {
            for &b in &types {
                let mode = mode_for(a, b);
                assert_eq!(mode, mode_for(b, a), "asymmetric mode for {a:?} x {b:?}");
                match (a, b) {
                    (NatType::Blocked, _) | (_, NatType::Blocked) => {
                        assert_eq!(mode, PunchMode::BlockedFallback)
                    }
                    (NatType::RandomSymmetric, NatType::Cone)
                    | (NatType::Cone, NatType::RandomSymmetric) => {
                        assert_eq!(mode, PunchMode::RandomCone)
                    }
                    (NatType::Open, NatType::RandomSymmetric)
                    | (NatType::RandomSymmetric, NatType::Open) => {
                        assert_eq!(mode, PunchMode::Direct)
                    }
                    _ => {}
                }
            }
        }
    }

    #[test]
    fn mode_windows_are_fixed_and_symmetric() {
        assert_eq!(
            simple_plan(NatType::Cone, NatType::Cone, false).budget().duration(),
            Duration::from_secs(10)
        );
        assert_eq!(
            simple_plan(NatType::Cone, NatType::LinearSymmetric, false)
                .budget()
                .duration(),
            Duration::from_secs(12)
        );
        assert_eq!(
            simple_plan(NatType::LinearSymmetric, NatType::LinearSymmetric, false)
                .budget()
                .duration(),
            Duration::from_secs(12)
        );
        assert_eq!(
            simple_plan(NatType::RandomSymmetric, NatType::Cone, false)
                .budget()
                .duration(),
            Duration::from_secs(6)
        );
        assert_eq!(
            simple_plan(NatType::Cone, NatType::RandomSymmetric, false)
                .budget()
                .duration(),
            Duration::from_secs(6)
        );
        let rl1 = simple_plan(NatType::RandomSymmetric, NatType::LinearSymmetric, false);
        let rl2 = simple_plan(NatType::LinearSymmetric, NatType::RandomSymmetric, false);
        assert_eq!(rl1.budget().duration(), rl2.budget().duration());
        assert!((Duration::from_secs(5)..=Duration::from_secs(10)).contains(&rl1.budget().duration()));
    }

    #[test]
    fn open_random_uses_direct_without_extra_sockets() {
        let plan = simple_plan(NatType::Open, NatType::RandomSymmetric, false);
        assert_eq!(plan.mode(), PunchMode::Direct);
        assert_eq!(plan.budget().duration(), Duration::from_secs(10));
        assert_eq!(plan.budget().extra_ports, 0);
        assert!(plan.extra_bind().is_none());
    }

    #[test]
    fn blocked_uses_blocked_fallback_without_prediction_or_extra_sockets() {
        let local = vec![candidate("192.168.1.2:5000", CandidateKind::Host)];
        let remote = vec![
            candidate("203.0.113.9:5000", CandidateKind::ServerReflexive),
            candidate("192.168.1.20:5000", CandidateKind::Host),
        ];
        let plan = plan_with(
            NatType::Blocked,
            NatType::Cone,
            DIRECT_CAP_ALL,
            false,
            &local,
            &remote,
        );
        assert_eq!(plan.mode(), PunchMode::BlockedFallback);
        assert_eq!(plan.budget().extra_ports, 0);
        assert!(plan.predicted().is_empty());
        assert!(plan.random().is_empty());
        assert!(plan.base().contains(&"192.168.1.20:5000".parse().unwrap()));
        assert!(plan.base().contains(&"203.0.113.9:5000".parse().unwrap()));
    }

    #[test]
    fn random_cone_random_side_opens_extra_ports_and_cone_side_probes() {
        let local = vec![candidate("192.168.1.2:5000", CandidateKind::Host)];
        let remote = vec![
            candidate("203.0.113.9:5000", CandidateKind::ServerReflexive),
            candidate("198.51.100.7:5000", CandidateKind::ServerReflexive),
        ];
        let random_side = plan_with(
            NatType::RandomSymmetric,
            NatType::Cone,
            DIRECT_CAP_ALL,
            false,
            &local,
            &remote,
        );
        assert_eq!(random_side.mode(), PunchMode::RandomCone);
        assert_eq!(random_side.budget().extra_ports, 150);
        assert!(random_side.random().is_empty());
        let fallback = plan_with(
            NatType::RandomSymmetric,
            NatType::Cone,
            DIRECT_CAP_ALL,
            true,
            &local,
            &remote,
        );
        assert_eq!(fallback.budget().extra_ports, 300);

        let cone_side = plan_with(
            NatType::Cone,
            NatType::RandomSymmetric,
            DIRECT_CAP_ALL,
            false,
            &local,
            &remote,
        );
        assert_eq!(cone_side.mode(), PunchMode::RandomCone);
        assert_eq!(cone_side.budget().extra_ports, 0);
        assert_eq!(cone_side.random().len(), 500);
        assert!(cone_side.random().iter().any(|a| a.ip() == "203.0.113.9".parse::<IpAddr>().unwrap()));
        assert!(cone_side.random().iter().any(|a| a.ip() == "198.51.100.7".parse::<IpAddr>().unwrap()));
    }

    #[test]
    fn cone_side_without_multi_socket_capability_uses_small_probe_budget() {
        let local = vec![candidate("192.168.1.2:5000", CandidateKind::Host)];
        let remote = vec![candidate("203.0.113.9:5000", CandidateKind::ServerReflexive)];
        let caps = DIRECT_CAP_GROUP_NATS | DIRECT_CAP_PUNCH_RESPONSE;
        let plan = plan_with(
            NatType::Cone,
            NatType::RandomSymmetric,
            caps,
            false,
            &local,
            &remote,
        );
        assert!(plan.random().len() <= SMALL_RANDOM_PROBES);
        assert_eq!(plan.random().len(), SMALL_RANDOM_PROBES);
    }

    #[test]
    fn random_cone_targets_only_public_candidates() {
        let local = vec![candidate("192.168.1.2:5000", CandidateKind::Host)];
        let mut remote = vec![
            candidate("192.168.1.20:6000", CandidateKind::Host),
            candidate("203.0.113.9:5000", CandidateKind::ServerReflexive),
        ];
        for c in &mut remote {
            c.group = 0;
            c.priority = if c.kind == CandidateKind::Host { 20_000 } else { 100 };
        }
        let plan = plan_with(
            NatType::RandomSymmetric,
            NatType::Cone,
            DIRECT_CAP_ALL,
            false,
            &local,
            &remote,
        );
        assert!(plan.base().iter().all(|a| !super::super::is_private_host_ip(a.ip())));
        assert!(plan.base().contains(&"203.0.113.9:5000".parse().unwrap()));
    }

    #[test]
    fn linear_prediction_and_direct_plan() {
        let local = vec![candidate("192.168.1.2:5000", CandidateKind::Host)];
        let remote = vec![
            candidate("203.0.113.9:5000", CandidateKind::ServerReflexive),
            candidate("203.0.113.9:5001", CandidateKind::ServerReflexive),
        ];
        let plan = plan_with(
            NatType::Cone,
            NatType::LinearSymmetric,
            DIRECT_CAP_ALL,
            false,
            &local,
            &remote,
        );
        assert_eq!(plan.mode(), PunchMode::Linear);
        assert_eq!(
            plan.predicted().first(),
            Some(&"203.0.113.9:5002".parse().unwrap())
        );
        assert!(plan.predicted().contains(&"203.0.113.9:4999".parse().unwrap()));
    }

    #[test]
    fn legacy_peer_keeps_conservative_behavior() {
        let local = vec![candidate("192.168.1.2:5000", CandidateKind::Host)];
        let remote = vec![candidate("203.0.113.9:5000", CandidateKind::ServerReflexive)];
        let plan = plan_with(
            NatType::Cone,
            NatType::RandomSymmetric,
            0,
            false,
            &local,
            &remote,
        );
        assert_eq!(plan.budget().extra_ports, 0);
        assert!(plan.random().len() <= MAX_RANDOM_TARGETS_LEGACY);
        assert_eq!(plan.budget().duration(), Duration::from_secs(12));
    }

    #[test]
    fn select_pair_is_symmetric() {
        let a = vec![
            DirectCandidate {
                addr: "192.168.1.2:5000".parse().unwrap(),
                kind: CandidateKind::Host,
                priority: 8000,
                group: 0,
            },
            DirectCandidate {
                addr: "203.0.113.10:5000".parse().unwrap(),
                kind: CandidateKind::ServerReflexive,
                priority: 9000,
                group: 1,
            },
        ];
        let b = vec![
            DirectCandidate {
                addr: "203.0.113.20:6000".parse().unwrap(),
                kind: CandidateKind::ServerReflexive,
                priority: 9000,
                group: 1,
            },
            DirectCandidate {
                addr: "198.51.100.20:7000".parse().unwrap(),
                kind: CandidateKind::ServerReflexive,
                priority: 9000,
                group: 1,
            },
        ];
        let a_nats = vec![
            group_nat(0, NatType::RandomSymmetric),
            CandidateGroupNat {
                group: 1,
                family: 1,
                nat: NatType::RandomSymmetric,
            },
        ];
        let b_nats = vec![CandidateGroupNat {
            group: 1,
            family: 1,
            nat: NatType::Cone,
        }];
        let ab = select_pair(&a, &a_nats, NatType::RandomSymmetric, &b, &b_nats, NatType::Cone)
            .unwrap();
        let ba = select_pair(&b, &b_nats, NatType::Cone, &a, &a_nats, NatType::RandomSymmetric)
            .unwrap();
        assert_eq!(ab.a.addr, ba.b.addr);
        assert_eq!(ab.b.addr, ba.a.addr);
    }

    #[test]
    fn random_probe_covers_all_egress_ips() {
        let local = vec![candidate("192.168.1.2:5000", CandidateKind::Host)];
        let ips = [
            "124.232.146.132",
            "124.232.146.133",
            "124.232.146.136",
            "124.232.146.137",
            "124.232.146.138",
        ];
        let remote: Vec<_> = ips
            .iter()
            .map(|ip| candidate(&format!("{ip}:5000"), CandidateKind::ServerReflexive))
            .collect();
        let plan = plan_with(
            NatType::Cone,
            NatType::RandomSymmetric,
            DIRECT_CAP_ALL,
            false,
            &local,
            &remote,
        );
        assert_eq!(plan.random().len(), 500);
        for ip in ips {
            assert!(
                plan.random().iter().any(|a| a.ip().to_string() == ip),
                "missing egress ip {ip}"
            );
        }
    }

    #[tokio::test]
    async fn random_probe_refreshes_between_cycles() {
        let local = vec![candidate("192.168.1.2:5000", CandidateKind::Host)];
        let remote = vec![candidate("203.0.113.9:5000", CandidateKind::ServerReflexive)];
        let plan = plan_with(
            NatType::Cone,
            NatType::RandomSymmetric,
            DIRECT_CAP_ALL,
            false,
            &local,
            &remote,
        );
        let batch = plan.budget().random_batch;
        let cycles = plan.random().len().div_ceil(batch);
        let mut ticker = PunchTicker::new(plan);
        let mut first = BTreeSet::new();
        let mut second = BTreeSet::new();
        let mut extra_ticks = 0usize;
        while extra_ticks < cycles * 2 {
            let b = ticker.tick().await;
            if b.random.is_empty() {
                continue;
            }
            let target = if extra_ticks < cycles {
                &mut first
            } else {
                &mut second
            };
            target.extend(b.random);
            extra_ticks += 1;
        }
        assert_eq!(first.len(), 500);
        assert_eq!(second.len(), 500);
        assert_ne!(first, second, "random probe set wasn't refreshed");
    }

    #[tokio::test]
    async fn random_probe_cycles_at_least_twice_in_window() {
        let local = vec![candidate("192.168.1.2:5000", CandidateKind::Host)];
        let remote = vec![candidate("203.0.113.9:5000", CandidateKind::ServerReflexive)];
        let plan = plan_with(
            NatType::Cone,
            NatType::RandomSymmetric,
            DIRECT_CAP_ALL,
            false,
            &local,
            &remote,
        );
        let window = plan.budget().duration();
        let random_len = plan.random().len();
        let mut ticker = PunchTicker::new(plan);
        let mut seen = BTreeSet::new();
        let mut cycles = 0usize;
        let steps = (window.as_millis() / 150) as usize;
        for _ in 0..steps {
            let batch = ticker.tick().await;
            for a in batch.random {
                if seen.insert(a) && seen.len() == random_len {
                    cycles += 1;
                    seen.clear();
                }
            }
        }
        assert!(cycles >= 2, "random probes cycled only {cycles} times");
    }

    #[tokio::test]
    async fn ticker_rotates_without_exceeding_batch() {
        let local = vec![candidate("192.168.1.2:5000", CandidateKind::Host)];
        let mut remote = Vec::new();
        for p in 5000..5020 {
            remote.push(candidate(
                &format!("203.0.113.9:{p}"),
                CandidateKind::ServerReflexive,
            ));
        }
        let plan = plan_with(NatType::Cone, NatType::Cone, DIRECT_CAP_ALL, false, &local, &remote);
        let mut ticker = PunchTicker::new(plan);
        let batch = ticker.tick().await;
        assert!(batch.targets.len() <= BASE_BATCH);
    }
}
