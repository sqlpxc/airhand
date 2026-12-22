//! NAT 类型驱动的增强打洞计划。
//!
//! 对不同的 NAT 组合生成不同目标：
//!
//! * 公告候选（host/srflx）总是先打；
//! * 对端是线性对称 NAT：根据对端多个 STUN 映射端口做端口预测；
//! * 对端是随机对称 NAT：在常见临时端口范围和已观察端口附近做有上限的随机探测；
//! * 两端都是对称 NAT 时同时使用端口预测和随机探测；
//! * 本地每个 socket 都会发，配合多网卡/多端口和 peer-reflexive 候选。
//!
//! 所有探测都严格有上限、可轮转，避免对网络和对端造成压力。

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use airhand_proto::session::{CandidateKind, DirectCandidate, NatType};
use rand::Rng;

use super::canonical;

const MAX_BASE_TARGETS: usize = 24;
const MAX_PREDICTED_TARGETS: usize = 32;
const MAX_RANDOM_TARGETS: usize = 128;
const BASE_BATCH: usize = 6;
const EXTRA_BATCH: usize = 6;
const MAX_INITIAL_DIALS: usize = 32;

/// 一个会话的打洞目标集合。
#[derive(Debug, Clone)]
pub(super) struct PunchPlan {
    base: Vec<SocketAddr>,
    predicted: Vec<SocketAddr>,
    random: Vec<SocketAddr>,
    initial_dials: Vec<SocketAddr>,
}

impl PunchPlan {
    pub(super) fn new(
        remote: &[DirectCandidate],
        remote_nat: NatType,
        local_nat: NatType,
        local_addrs: &[SocketAddr],
    ) -> Self {
        let local: Vec<SocketAddr> = local_addrs.iter().map(|a| canonical(*a)).collect();
        let mut base = Vec::new();
        for c in remote {
            let addr = canonical(c.addr);
            if addr.port() == 0 || local.contains(&addr) || base.contains(&addr) {
                continue;
            }
            // 只打可直连的地址；TURN relay 候选留给中继路径，不作为 P2P 目标。
            if c.kind == CandidateKind::Relay {
                continue;
            }
            base.push(addr);
            if base.len() >= MAX_BASE_TARGETS {
                break;
            }
        }

        let mut predicted = Vec::new();
        let mut random = Vec::new();
        let srflx_ports = srflx_ports_by_ip(remote);
        match remote_nat {
            NatType::LinearSymmetric => {
                predict_linear(&srflx_ports, &mut predicted);
                // 线性分类可能来自少量采样；本地也是对称 NAT 时补少量随机探测兜底。
                if is_symmetric(local_nat) {
                    probe_random(&srflx_ports, &mut random);
                }
            }
            NatType::RandomSymmetric => {
                // 随机对称 NAT：已观察端口附近 + 常见临时端口范围；同时保留小范围线性预测，
                // 覆盖端口分配其实是线性、只是采样点不够的情况。
                probe_random(&srflx_ports, &mut random);
                predict_linear(&srflx_ports, &mut predicted);
            }
            NatType::Unclassified | NatType::Blocked => {
                // 信息不足或 STUN 被阻断时，在已观察端口附近做小范围预测，成本低、收益高。
                predict_linear(&srflx_ports, &mut predicted);
                if is_symmetric(local_nat) {
                    probe_random(&srflx_ports, &mut random);
                }
            }
            NatType::Open | NatType::Cone => {}
            _ => {}
        }

        for list in [&mut predicted, &mut random] {
            list.retain(|a| !base.contains(a) && !local.contains(a) && a.port() != 0);
            list.dedup();
        }
        predicted.truncate(MAX_PREDICTED_TARGETS);
        random.truncate(MAX_RANDOM_TARGETS);

        let mut initial_dials = base.clone();
        for addr in &predicted {
            if initial_dials.len() >= MAX_INITIAL_DIALS {
                break;
            }
            if !initial_dials.contains(addr) {
                initial_dials.push(*addr);
            }
        }
        // 随机端口只发打洞包，不直接发 QUIC 握手：等对端回包后通过 peer-reflexive 地址再 dial。

        Self {
            base,
            predicted,
            random,
            initial_dials,
        }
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

/// 定时轮转发包：每 150 ms 发一批 base，隔一次再发一批 predicted/random。
pub(super) struct PunchTicker {
    plan: PunchPlan,
    tick: tokio::time::Interval,
    step: u64,
}

impl PunchTicker {
    pub(super) fn new(plan: PunchPlan) -> Self {
        let mut tick = tokio::time::interval(Duration::from_millis(150));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        Self {
            plan,
            tick,
            step: 0,
        }
    }

    pub(super) async fn tick(&mut self) -> Vec<SocketAddr> {
        self.tick.tick().await;
        self.step = self.step.wrapping_add(1);
        let mut out = Vec::new();
        // 从第 0 批开始，保证最可能的候选先发；之后按批次轮转。
        rotate_take(
            &self.plan.base,
            (self.step - 1) as usize,
            BASE_BATCH,
            &mut out,
        );
        if self.step.is_multiple_of(2) {
            let extra_step = (self.step / 2 - 1) as usize;
            rotate_take(&self.plan.predicted, extra_step, EXTRA_BATCH, &mut out);
            rotate_take(&self.plan.random, extra_step, EXTRA_BATCH, &mut out);
        }
        out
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
    // 如果对端没有 srflx（只有 relay 观察或旧端地址），也把公网地址的端口拿来预测；
    // 私网 host 候选不做端口预测（它们不是 NAT 映射）。
    if out.is_empty() {
        for c in remote {
            if c.addr.port() != 0 && !super::is_private_host_ip(c.addr.ip()) {
                out.entry(c.addr.ip()).or_default().insert(c.addr.port());
            }
        }
    }
    out
}

fn predict_linear(groups: &BTreeMap<IpAddr, BTreeSet<u16>>, out: &mut Vec<SocketAddr>) {
    // 把预测预算均分给多个出口 IP，避免第一个 IP 的候选占满全部名额。
    let per_ip = (MAX_PREDICTED_TARGETS / groups.len().max(1)).max(8);
    for (ip, ports) in groups {
        let ports: Vec<u16> = ports.iter().copied().collect();
        let mut step = 1i32;
        if ports.len() >= 2 {
            // 找最常见的相邻差值；线性对称 NAT 通常差 1，也可能按固定步长跳。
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
        // 1) 沿推断的步长继续向前/向后延伸，这是线性对称 NAT 最可能的新映射。
        if let Some(&last) = ports.last() {
            push_steps(&mut local, *ip, last, step, 8);
        }
        if let Some(&first) = ports.first() {
            push_steps(&mut local, *ip, first, -step, 4);
        }
        // 2) 每个已观察端口附近的小偏移，优先 ±1、±2……
        for delta in [1i16, -1, 2, -2, 3, -3, 4, -4] {
            for &port in &ports {
                if let Some(p) = port.checked_add_signed(delta) {
                    push_addr(&mut local, *ip, p);
                }
            }
        }
        // 3) 再延伸更远的步长，最后补更宽的邻近端口。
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
            push_addr(out, addr.ip(), addr.port());
        }
        if out.len() >= MAX_PREDICTED_TARGETS {
            break;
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

fn probe_random(groups: &BTreeMap<IpAddr, BTreeSet<u16>>, out: &mut Vec<SocketAddr>) {
    const MAX_RANDOM_IPS: usize = 4;
    let ips: Vec<_> = groups.iter().take(MAX_RANDOM_IPS).collect();
    if ips.is_empty() {
        return;
    }
    // 把预算均分给多个出口 IP，避免第一个 IP 的近端口候选占满全部名额。
    let per_ip = (MAX_RANDOM_TARGETS / ips.len()).max(1);
    let mut rng = rand::rng();
    for (ip, ports) in ips {
        let before = out.len();
        // 已观察端口附近最可能命中（端口保持/小幅递增的对称 NAT）。
        // 按绝对偏移从小到大排列，避免按 stride 抽样时跳过 ±1、±3 这些最可能的端口。
        let mut near = Vec::new();
        for delta in [
            1i16, -1, 2, -2, 3, -3, 4, -4, 5, -5, 6, -6, 7, -7, 8, -8, 9, -9, 10, -10, 11, -11, 12,
            -12, 13, -13, 14, -14, 15, -15, 16, -16,
        ] {
            for &port in ports {
                if let Some(p) = port.checked_add_signed(delta) {
                    push_addr(&mut near, *ip, p);
                }
            }
        }
        let near_limit = (per_ip / 2).max(1);
        near.truncate(near_limit);
        for addr in near {
            push_addr(out, addr.ip(), addr.port());
        }
        // 常见临时端口范围：低位、Linux 默认 ephemeral、以及高位动态端口各取一些。
        // 有上限、可轮转，不是全端口扫描。
        let random_needed = per_ip.saturating_sub(out.len().saturating_sub(before));
        for _ in 0..random_needed {
            if out.len() >= MAX_RANDOM_TARGETS {
                return;
            }
            let p = match rng.random_range(0..3) {
                0 => rng.random_range(1024..=32767),
                1 => rng.random_range(32768..=60999),
                _ => rng.random_range(61000..=65535),
            };
            push_addr(out, *ip, p);
        }
    }
    out.truncate(MAX_RANDOM_TARGETS);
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
    use airhand_proto::session::DirectCandidate;

    fn candidate(addr: &str, kind: CandidateKind) -> DirectCandidate {
        DirectCandidate {
            addr: addr.parse().unwrap(),
            kind,
            priority: 100,
            group: 0,
        }
    }

    #[test]
    fn cone_plan_uses_only_advertised_candidates() {
        let remote = vec![
            candidate("203.0.113.9:5000", CandidateKind::ServerReflexive),
            candidate("192.168.1.20:5000", CandidateKind::Host),
        ];
        let plan = PunchPlan::new(&remote, NatType::Cone, NatType::Cone, &[]);
        assert_eq!(plan.base().len(), 2);
        assert!(plan.predicted().is_empty());
        assert!(plan.random().is_empty());
        assert_eq!(plan.initial_dials().len(), 2);
    }

    #[test]
    fn linear_symmetric_plan_predicts_neighbouring_ports() {
        let remote = vec![
            candidate("203.0.113.9:5000", CandidateKind::ServerReflexive),
            candidate("203.0.113.9:5001", CandidateKind::ServerReflexive),
        ];
        let plan = PunchPlan::new(&remote, NatType::LinearSymmetric, NatType::Cone, &[]);
        assert!(
            plan.predicted()
                .contains(&"203.0.113.9:5002".parse().unwrap())
        );
        assert!(
            plan.predicted()
                .contains(&"203.0.113.9:4999".parse().unwrap())
        );
        assert!(!plan.predicted().is_empty());
    }

    #[test]
    fn random_symmetric_plan_is_bounded() {
        let remote = vec![candidate(
            "203.0.113.9:5000",
            CandidateKind::ServerReflexive,
        )];
        let plan = PunchPlan::new(&remote, NatType::RandomSymmetric, NatType::Cone, &[]);
        assert!(plan.random().len() <= MAX_RANDOM_TARGETS);
        assert!(plan.initial_dials().len() <= MAX_INITIAL_DIALS);
    }

    #[test]
    fn linear_prediction_prioritizes_next_step_ports() {
        let remote = vec![
            candidate("203.0.113.9:5000", CandidateKind::ServerReflexive),
            candidate("203.0.113.9:5001", CandidateKind::ServerReflexive),
        ];
        let plan = PunchPlan::new(&remote, NatType::LinearSymmetric, NatType::Cone, &[]);
        assert_eq!(
            plan.predicted().first(),
            Some(&"203.0.113.9:5002".parse().unwrap())
        );
        assert_eq!(
            plan.predicted().get(1),
            Some(&"203.0.113.9:5003".parse().unwrap())
        );
        assert!(
            plan.predicted()
                .contains(&"203.0.113.9:4999".parse().unwrap())
        );
    }

    #[test]
    fn random_probe_prioritizes_small_offsets() {
        let remote = vec![candidate(
            "203.0.113.9:5000",
            CandidateKind::ServerReflexive,
        )];
        let plan = PunchPlan::new(&remote, NatType::RandomSymmetric, NatType::Cone, &[]);
        assert_eq!(
            plan.random().first(),
            Some(&"203.0.113.9:5001".parse().unwrap())
        );
        assert_eq!(
            plan.random().get(1),
            Some(&"203.0.113.9:4999".parse().unwrap())
        );
    }

    #[test]
    fn random_symmetric_plan_balances_multiple_egress_ips() {
        let remote = vec![
            candidate("203.0.113.9:5000", CandidateKind::ServerReflexive),
            candidate("198.51.100.7:5000", CandidateKind::ServerReflexive),
        ];
        let plan = PunchPlan::new(&remote, NatType::RandomSymmetric, NatType::Cone, &[]);
        assert!(plan.random().len() <= MAX_RANDOM_TARGETS);
        assert!(
            plan.random()
                .iter()
                .any(|a| a.ip() == "203.0.113.9".parse::<IpAddr>().unwrap())
        );
        assert!(
            plan.random()
                .iter()
                .any(|a| a.ip() == "198.51.100.7".parse::<IpAddr>().unwrap())
        );
        assert!(!plan.predicted().is_empty());
    }

    #[test]
    fn both_symmetric_plan_uses_prediction_and_random_probe() {
        let remote = vec![candidate(
            "203.0.113.9:5000",
            CandidateKind::ServerReflexive,
        )];
        let plan = PunchPlan::new(
            &remote,
            NatType::LinearSymmetric,
            NatType::RandomSymmetric,
            &[],
        );
        assert!(!plan.predicted().is_empty());
        assert!(!plan.random().is_empty());
    }

    #[test]
    fn blocked_remote_still_probes_near_ports() {
        let remote = vec![candidate(
            "203.0.113.9:5000",
            CandidateKind::ServerReflexive,
        )];
        let plan = PunchPlan::new(&remote, NatType::Blocked, NatType::Cone, &[]);
        assert_eq!(plan.base().len(), 1);
        assert!(!plan.predicted().is_empty());
        assert!(plan.random().is_empty());
    }

    #[test]
    fn private_host_candidates_are_not_port_predicted() {
        let remote = vec![candidate("192.168.1.20:5000", CandidateKind::Host)];
        let plan = PunchPlan::new(
            &remote,
            NatType::Unclassified,
            NatType::RandomSymmetric,
            &[],
        );
        assert_eq!(plan.base().len(), 1);
        assert!(plan.predicted().is_empty());
        assert!(plan.random().is_empty());
    }

    #[test]
    fn local_addresses_are_never_targets() {
        let remote = vec![candidate(
            "203.0.113.9:5000",
            CandidateKind::ServerReflexive,
        )];
        let local = vec!["203.0.113.9:5000".parse().unwrap()];
        let plan = PunchPlan::new(&remote, NatType::Cone, NatType::Cone, &local);
        assert!(plan.base().is_empty());
    }

    #[tokio::test]
    async fn ticker_sends_highest_priority_batch_first() {
        let mut remote = Vec::new();
        for p in 5000..5020 {
            remote.push(candidate(
                &format!("203.0.113.9:{p}"),
                CandidateKind::ServerReflexive,
            ));
        }
        let plan = PunchPlan::new(&remote, NatType::Cone, NatType::Cone, &[]);
        let mut ticker = PunchTicker::new(plan);
        let batch = ticker.tick().await;
        assert_eq!(
            batch,
            (5000..5006)
                .map(|p| format!("203.0.113.9:{p}").parse().unwrap())
                .collect::<Vec<SocketAddr>>()
        );
    }

    #[tokio::test]
    async fn ticker_rotates_without_exceeding_batch() {
        let mut remote = Vec::new();
        for p in 5000..5020 {
            remote.push(candidate(
                &format!("203.0.113.9:{p}"),
                CandidateKind::ServerReflexive,
            ));
        }
        let plan = PunchPlan::new(&remote, NatType::Cone, NatType::Cone, &[]);
        let mut ticker = PunchTicker::new(plan);
        let batch = ticker.tick().await;
        assert!(batch.len() <= BASE_BATCH);
    }
}
