//! 控制端的直连（见 [`super`] 的模块说明）：被控端发来一轮候选地址和它的证书指纹（`HostMsg::Direct`），回答本端的
//! 地址和本端证书的指纹，从连中转的 endpoint 往它的每个地址发起 QUIC 连接（先连上的胜出，TLS 只认被控端给的指纹）；
//! 通了之后接到会话的 [`Paths`] 上（控制通道、Ping / 确认也从直连发一份），直连上被控端发来的流、数据报交给会话。
//! 被控端的探测由会话的接收端从同一条路弹回去（[`crate::controller::HostReceiver`]）。
//!
//! 好几个地址可能通到同一个被控端（同一台电脑的不同地址、局域网的 IPv4 和 IPv6……），两边都会连上好几条：
//! 用哪一条由这边决定，选中之后马上在上面开控制通道、其余的关掉，被控端认的是先开了流的那一条（见 [`super::host`]）。

use std::collections::{HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use airhand_proto::SessionLane;
use airhand_proto::handshake::RoutePolicy;
use airhand_proto::session::{DIRECT_CAP_ALL, DirectOffer, PathReport, PathState};
#[cfg(test)]
use quinn::Endpoint;
use quinn::{ClientConfig, Connection};
use serde::Serialize;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

use super::Paths;
use super::pool::{
    self, DirectPool, RoundPunchSlots, RoundSlot, SlotRef, send_all_slots, send_from_slot,
};
use super::punch::{
    PunchMode, PunchPlan, PunchTicker, RANDOM_CONE_TOTAL_BUDGET, plan_for_offer,
};
use super::socket::{LearnedPeer, Listening, Token};
use super::tls::{Cert, SERVER_NAME, client_config};
use crate::lanes::{Feed, accept_direct, open_lane};

/// 同时最多发多少个 QUIC 直连尝试（多网卡 × 多候选时限制并发）。
const MAX_CONCURRENT_DIALS: usize = 32;
/// peer-reflexive 地址可以额外插队启动的 QUIC 尝试数。
const MAX_LEARNED_DIALS: usize = 8;

/// UI 只拿到地址族和测量结果，不能从诊断里取出 IP、打洞标记或证书。
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteStats {
    pub policy: RoutePolicy,
    pub state: PathState,
    pub round: u32,
    pub local_observed: Option<u8>,
    pub peer_observed: Option<u8>,
    pub family: Option<u8>,
    pub relay_ms: Option<f32>,
    pub direct_ms: Option<f32>,
}

#[derive(Clone)]
pub(crate) struct Diagnostics {
    policy: RoutePolicy,
    started: Instant,
    current: Arc<Mutex<RouteStats>>,
    waiting_timeout: Arc<Mutex<Duration>>,
}

impl Diagnostics {
    pub fn new(policy: RoutePolicy) -> Self {
        let state = if policy == RoutePolicy::RelayOnly {
            PathState::RelayOnly
        } else {
            PathState::Waiting
        };
        Self {
            policy,
            started: Instant::now(),
            current: Arc::new(Mutex::new(RouteStats {
                policy,
                state,
                round: 0,
                family: None,
                local_observed: None,
                peer_observed: None,
                relay_ms: None,
                direct_ms: None,
            })),
            waiting_timeout: Arc::new(Mutex::new(Duration::from_secs(12))),
        }
    }

    fn set_timeout(&self, timeout: Duration) {
        *self.waiting_timeout.lock().unwrap() = timeout;
    }

    fn begin(&self, offer: &DirectOffer, local: u8) {
        *self.current.lock().unwrap() = RouteStats {
            policy: self.policy,
            state: PathState::Punching,
            round: offer.round,
            local_observed: Some(local),
            peer_observed: offer.observed.filter(|v| (1..=3).contains(v)),
            family: None,
            relay_ms: None,
            direct_ms: None,
        };
    }

    fn failed(&self, state: PathState) {
        let mut s = self.current.lock().unwrap();
        // 任一方向有带本轮标记的包到达，就不能报成两边都没收到。
        if state != PathState::PunchFailed
            || !matches!(
                s.state,
                PathState::HandshakeFailed | PathState::NoAnswer | PathState::Unavailable
            )
        {
            s.state = state;
        }
        s.family = None;
        s.relay_ms = None;
        s.direct_ms = None;
    }

    pub fn report(&self, report: PathReport) {
        let mut s = self.current.lock().unwrap();
        if s.policy == RoutePolicy::RelayOnly
            || report.round != s.round
            || (s.state == PathState::Lost && s.family.is_none())
        {
            return;
        }
        match report.state {
            PathState::PunchFailed
                if matches!(s.state, PathState::HandshakeFailed | PathState::Unavailable) =>
            {
                return;
            }
            PathState::NoAnswer
            | PathState::Unavailable
            | PathState::PunchFailed
            | PathState::HandshakeFailed
                if s.family.is_none() => {}
            PathState::Direct
            | PathState::Measuring
            | PathState::RelayFaster
            | PathState::Standby
            | PathState::Lost
                if s.family.is_some() => {}
            _ => return,
        }
        s.state = report.state;
        s.relay_ms = report.relay_us.map(|us| us as f32 / 1000.);
        s.direct_ms = report.direct_us.map(|us| us as f32 / 1000.);
    }

    pub fn snapshot(&self, direct: bool) -> RouteStats {
        let mut s = *self.current.lock().unwrap();
        // 诊断可能比媒体选路通知先到或后到，不能把它当作已经换路的依据。
        if direct {
            s.state = PathState::Direct;
        } else if s.state == PathState::Direct {
            s.state = PathState::Standby;
        } else if s.state == PathState::Waiting
            && self.started.elapsed() > *self.waiting_timeout.lock().unwrap()
        {
            s.state = PathState::Unavailable;
        }
        s
    }
}

/// 控制端会话的直连任务要的东西
pub(crate) struct Session {
    pub diagnostics: Diagnostics,
    pub pool: Arc<DirectPool>,
    pub session_id: u64,
    /// 服务器看到的本机地址（`SessionGrant::observed`）
    pub observed: SocketAddr,
    /// 会话的两条路：直连通了接上去、断了拿下来
    pub paths: Paths,
    /// 直连上来的流、数据报交给这个会话
    pub feed: Feed,
    /// 被控端发来的候选地址（会话的读任务转过来的）
    pub offers: mpsc::Receiver<DirectOffer>,
    /// 回答被控端（`ControllerMsg::Direct`，排进命令队列）
    pub answer: Box<dyn Fn(DirectOffer) + Send + Sync>,
}

/// 会话的直连任务（见模块说明）。被控端不再发候选地址（会话结束）时返回
pub(crate) async fn run(s: Session) {
    let Session {
        diagnostics,
        pool,
        session_id,
        observed,
        paths,
        feed,
        mut offers,
        answer,
    } = s;
    // 即使旧被控端仍发来提议，也不枚举地址、不回答、不打洞。
    if diagnostics.policy == RoutePolicy::RelayOnly {
        return;
    }
    let cert = match Cert::generate() {
        Ok(c) => c,
        Err(e) => {
            diagnostics.failed(PathState::Unavailable);
            warn!(session_id, "direct paths are unavailable: {e:#}");
            return;
        }
    };
    let mut next = None;
    let mut failures = 0u32;
    let mut random_cone_spent = Duration::ZERO;
    loop {
        let offer = match next.take() {
            Some(o) => o,
            None => match offers.recv().await {
                Some(o) => o,
                None => return,
            },
        };
        let ours = pool
            .gather_candidates(observed, paths.relay().remote_address(), offer.round)
            .await;
        diagnostics.begin(&offer, ours.families);
        let remote = pool::usable_candidates(&pool::offer_candidates(&offer));
        let remote_addrs: Vec<SocketAddr> = remote.iter().map(|c| c.addr).collect();
        let fallback_round = failures == 1;
        let plan = plan_for_offer(&ours, &offer, fallback_round);
        let mode = plan.mode();
        let budget = plan.budget();
        diagnostics.set_timeout(budget.duration());
        debug!(
            session_id,
            round = offer.round,
            local_nat = ?ours.nat,
            remote_nat = ?offer.nat,
            remote_capabilities = ?offer.capabilities,
            local_candidates = ours.candidates.len(),
            remote_candidates = remote.len(),
            local_groups = ours.groups.len(),
            stun_successes = ours.stun_successes,
            firewall_blocked = ours.firewall_blocked,
            ?mode,
            selected = ?plan.selected(),
            extra_ports = budget.extra_ports,
            random_targets = budget.random_targets,
            duration_ms = budget.duration().as_millis(),
            ?ours.addrs,
            theirs = ?remote_addrs,
            "the host offers a direct path"
        );
        let token: Token = rand::random();
        let mut listening = pool.listen_with(token, &remote_addrs, offer.punch);
        // 控制端是随机侧时，先绑定额外端口再发 answer，避免对端早期探测落空。
        let round_slots = if budget.extra_ports > 0 {
            match plan.extra_bind() {
                Some(bind) => RoundPunchSlots::bind(&pool, bind, budget.extra_ports),
                None => RoundPunchSlots::empty(),
            }
        } else {
            RoundPunchSlots::empty()
        };
        answer(DirectOffer {
            round: offer.round,
            addrs: ours.addrs.clone(),
            cert: cert.fingerprint,
            punch: Some(token),
            observed: Some(ours.families),
            nat: Some(ours.nat),
            candidates: Some(ours.candidates.clone()),
            capabilities: Some(DIRECT_CAP_ALL),
            group_nats: Some(ours.group_nats()),
        });
        if remote_addrs.is_empty() {
            diagnostics.failed(PathState::Unavailable);
            continue;
        }
        if matches!(mode, PunchMode::RandomCone | PunchMode::BothRandom)
            && random_cone_spent >= RANDOM_CONE_TOTAL_BUDGET
        {
            info!(
                session_id,
                round = offer.round,
                "punch budget exhausted, staying on the relay"
            );
            diagnostics.failed(PathState::Unavailable);
            continue;
        }
        let started = Instant::now();
        let conn = {
            let connect = connect_pool(&pool, &cert, &offer, &mut listening, plan, round_slots);
            tokio::pin!(connect);
            tokio::select! {
                c = &mut connect => c,
                // 被控端已经开始下一轮了
                o = offers.recv() => {
                    next = o;
                    if next.is_none() { return; }
                    continue;
                }
            }
        };
        let (conn, keep) = match conn {
            Ok(c) => c,
            Err(state) => {
                if matches!(mode, PunchMode::RandomCone | PunchMode::BothRandom) {
                    random_cone_spent += started.elapsed();
                }
                failures = failures.saturating_add(1);
                diagnostics.failed(state);
                info!(
                    session_id,
                    round = offer.round,
                    ?state,
                    ?mode,
                    "no direct path this round"
                );
                continue;
            }
        };
        failures = 0;
        random_cone_spent = Duration::ZERO;
        // 被控端用的是这边开了控制通道的那一条：开不了就用不上
        let send = match open_lane(&conn, session_id, SessionLane::Control).await {
            Ok(s) => s,
            Err(e) => {
                diagnostics.failed(PathState::HandshakeFailed);
                debug!(session_id, "can't open the direct lanes: {e:#}");
                conn.close(0u32.into(), b"lanes");
                continue;
            }
        };
        info!(
            session_id,
            peer = %conn.remote_address(),
            ?mode,
            "direct connection established, media path not yet selected"
        );
        let mut tasks = JoinSet::new();
        tasks.spawn(accept_direct(conn.clone(), session_id, feed.clone(), None));
        tasks.spawn(paths.attach(conn.clone(), send));
        {
            let mut s = diagnostics.current.lock().unwrap();
            // 新被控端还会发测量进度。旧端没有诊断时也能准确显示“已建立，未选用”。
            s.state = PathState::Standby;
            s.family = Some(if super::canonical(conn.remote_address()).is_ipv4() {
                4
            } else {
                6
            });
        }
        tokio::select! {
            e = conn.closed() => info!(session_id, "direct path closed: {e}"),
            o = offers.recv() => next = o,
        }
        diagnostics.failed(PathState::Lost);
        paths.detach();
        drop(tasks);
        conn.close(0u32.into(), b"closed");
        drop(keep);
        if next.is_none() && offers.is_closed() {
            return;
        }
    }
}

/// 多网卡/多候选/peer-reflexive 的 QUIC 直连竞速。
async fn connect_pool(
    pool: &DirectPool,
    cert: &Cert,
    host: &DirectOffer,
    listening: &mut Listening,
    plan: PunchPlan,
    round_slots: RoundPunchSlots,
) -> Result<(Connection, Option<Arc<RoundSlot>>), PathState> {
    let config = client_config(cert, host.cert).map_err(|_| PathState::Unavailable)?;
    let initial = plan.initial_dials().to_vec();
    let mode = plan.mode();
    let duration = plan.budget().duration();
    let extra_batch = plan.budget().extra_batch;
    let regular_slot = plan.regular_slot();
    let random_probe_slot = plan.random_probe_slot();
    let extra_targets = plan.extra_targets().to_vec();
    let mut slots: Vec<SlotRef> = pool.slot_refs();
    let extra_slots: Vec<Arc<RoundSlot>> = round_slots.slots().to_vec();
    slots.extend(round_slots.slot_refs());
    drop(round_slots);
    debug!(
        ?mode,
        selected = ?plan.selected(),
        bound_extra = extra_slots.len(),
        random_targets = plan.budget().random_targets,
        duration_ms = duration.as_millis(),
        "controller punch plan ready"
    );

    // 先发一轮打洞包把本端 NAT 映射打开，再启动 QUIC 竞速；ticker 随后继续轮转。
    for &to in &initial {
        send_from_slot(&slots, regular_slot, to, host.punch);
    }
    let mut ticker = PunchTicker::new(plan);

    // 第三项表示 peer-reflexive 插队地址：即使常规并发已满，也要优先启动它。
    let mut pending: VecDeque<(u16, SocketAddr, bool)> = VecDeque::new();
    let mut queued: HashSet<(u16, SocketAddr)> = HashSet::new();
    for (i, addr) in initial.iter().copied().enumerate() {
        if let Some(index) = regular_slot {
            if let Some(slot) = slots.iter().find(|s| s.index == index)
                && family_compatible(slot.local, addr)
                && queued.insert((slot.index, addr))
            {
                pending.push_back((slot.index, addr, false));
            }
        } else {
            for slot in &slots {
                if !family_compatible(slot.local, addr) {
                    continue;
                }
                if (slot.index == 0 || i < 8) && queued.insert((slot.index, addr)) {
                    pending.push_back((slot.index, addr, false));
                }
            }
        }
    }

    let mut attempts: JoinSet<(u16, anyhow::Result<Connection>)> = JoinSet::new();
    let mut handshake = false;
    let deadline = tokio::time::sleep(duration);
    tokio::pin!(deadline);

    loop {
        fill_dials(&mut attempts, &mut pending, &slots, &config);
        enum Event {
            Done(Option<Result<(u16, anyhow::Result<Connection>), tokio::task::JoinError>>),
            Learned(LearnedPeer),
            Tick(super::punch::PunchBatch),
            Deadline,
        }
        let event = tokio::select! {
            done = attempts.join_next(), if !attempts.is_empty() => Event::Done(done),
            Some(peer) = listening.learned.recv() => Event::Learned(peer),
            batch = ticker.tick() => Event::Tick(batch),
            _ = &mut deadline => Event::Deadline,
        };
        match event {
            Event::Done(Some(Ok((slot, Ok(conn))))) => {
                let keep = slots
                    .iter()
                    .find(|s| s.index == slot)
                    .and_then(|s| s.keep.clone());
                return Ok((conn, keep));
            }
            Event::Done(Some(Ok((_slot, Err(e))))) => {
                handshake |= matches!(
                    e.downcast_ref::<quinn::ConnectionError>(),
                    Some(
                        quinn::ConnectionError::TransportError(_)
                            | quinn::ConnectionError::ConnectionClosed(_)
                            | quinn::ConnectionError::ApplicationClosed(_)
                            | quinn::ConnectionError::VersionMismatch
                    )
                );
                debug!("direct candidate failed: {e:#}");
            }
            Event::Done(Some(Err(e))) => debug!("direct candidate task failed: {e}"),
            Event::Done(None) => {}
            Event::Learned(LearnedPeer { slot, addr }) => {
                debug!(slot, %addr, "learned peer-reflexive host address");
                send_all_slots(&slots, addr, host.punch);
                if let Some(s) = slots
                    .iter()
                    .find(|s| s.index == slot && family_compatible(s.local, addr))
                {
                    let idx = s.index;
                    if queued.insert((idx, addr)) {
                        pending.push_front((idx, addr, true));
                    }
                }
                // 必要时同时保留基础 slot 的竞速。
                if slot != 0
                    && let Some(base) = slots
                        .iter()
                        .find(|s| s.index == 0 && family_compatible(s.local, addr))
                    && queued.insert((base.index, addr))
                {
                    pending.push_back((base.index, addr, true));
                }
            }
            Event::Tick(batch) => {
                for to in batch.targets {
                    send_from_slot(&slots, regular_slot, to, host.punch);
                }
                for to in batch.random {
                    send_from_slot(&slots, random_probe_slot, to, host.punch);
                }
                if let Some(step) = batch.extra_step
                    && !extra_slots.is_empty()
                    && !extra_targets.is_empty()
                {
                    let batch_len = extra_batch.min(extra_slots.len());
                    let start = step.wrapping_mul(batch_len) % extra_slots.len();
                    for i in 0..batch_len {
                        let slot = &extra_slots[(start + i) % extra_slots.len()];
                        for &to in &extra_targets {
                            slot.punch.send(to, host.punch);
                        }
                    }
                }
            }
            Event::Deadline => {
                return Err(if handshake || listening.heard() {
                    PathState::HandshakeFailed
                } else {
                    PathState::PunchFailed
                });
            }
        }
    }
}

fn fill_dials(
    attempts: &mut JoinSet<(u16, anyhow::Result<Connection>)>,
    pending: &mut VecDeque<(u16, SocketAddr, bool)>,
    slots: &[SlotRef],
    config: &ClientConfig,
) {
    loop {
        let can_start = attempts.len() < MAX_CONCURRENT_DIALS
            || (pending.front().is_some_and(|(_, _, learned)| *learned)
                && attempts.len() < MAX_CONCURRENT_DIALS + MAX_LEARNED_DIALS);
        if !can_start {
            break;
        }
        let Some((slot_index, addr, _)) = pending.pop_front() else {
            break;
        };
        let Some(slot) = slots.iter().find(|s| s.index == slot_index) else {
            continue;
        };
        let endpoint = slot.endpoint.clone();
        let config = config.clone();
        attempts.spawn(async move {
            let result = async {
                let conn = endpoint.connect_with(config, addr, SERVER_NAME)?.await?;
                Ok(conn)
            }
            .await;
            (slot_index, result)
        });
    }
}

fn family_compatible(local: SocketAddr, remote: SocketAddr) -> bool {
    if local.is_ipv4() {
        remote.is_ipv4()
    } else if local.ip().is_unspecified() {
        true
    } else {
        remote.is_ipv6()
    }
}

#[cfg(test)]
const TEST_CONNECT_TIMEOUT: Duration = Duration::from_secs(12);

/// 先试公告的地址。打洞包来自不同端口时，立即把实际来源也加入竞速（借鉴 ICE 的 peer-reflexive
/// candidate 和 triggered check，RFC 8445 §7.3.1.3–4）。所有候选共用一个截止时间和同一份证书校验。
/// 先连上的胜出，其他连接随之取消（上面一条流也没开过，被控端不会选它们）。
#[cfg(test)]
async fn connect(
    endpoint: &Endpoint,
    cert: &Cert,
    host: &DirectOffer,
    addrs: &[SocketAddr],
    punch: &super::Punch,
    listening: &mut Listening,
) -> Result<Connection, PathState> {
    if addrs.is_empty() {
        return Err(PathState::Unavailable);
    }
    let config = client_config(cert, host.cert).map_err(|_| PathState::Unavailable)?;
    let mut shots = punch.shots(addrs, host.punch);
    let mut handshake = false;
    let mut attempts = JoinSet::new();
    let dial = |addr| {
        let connecting = endpoint.connect_with(config.clone(), addr, SERVER_NAME);
        async move { anyhow::Ok(connecting?.await?) }
    };
    for &addr in addrs {
        attempts.spawn(dial(addr));
    }
    let deadline = tokio::time::sleep(TEST_CONNECT_TIMEOUT);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            // 原候选都已失败也继续等打洞包，不能因某个地址立即报错就取消其他尝试。
            addr = shots.next(&mut listening.learned) => {
                debug!(%addr, "trying the observed direct peer port");
                attempts.spawn(dial(addr));
            }
            Some(done) = attempts.join_next() => match done {
                Ok(Ok(conn)) => return Ok(conn),
                Ok(Err(e)) => {
                    handshake |= matches!(e.downcast_ref::<quinn::ConnectionError>(),
                        Some(quinn::ConnectionError::TransportError(_) | quinn::ConnectionError::ConnectionClosed(_)
                            | quinn::ConnectionError::ApplicationClosed(_) | quinn::ConnectionError::VersionMismatch));
                    debug!("direct candidate failed: {e:#}");
                }
                Err(e) => debug!("direct candidate task failed: {e}"),
            },
            _ = &mut deadline => return Err(if handshake || listening.heard() {
                PathState::HandshakeFailed
            } else {
                PathState::PunchFailed
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::direct::{bind, canonical, tls};
    use quinn::EndpointConfig;

    #[test]
    fn diagnostics_use_evidence_from_both_ends_and_ignore_stale_reports() {
        let diag = Diagnostics::new(RoutePolicy::Auto);
        let mut offer = DirectOffer {
            round: 1,
            addrs: vec![],
            cert: [0; 32],
            punch: None,
            observed: Some(3),
            ..Default::default()
        };
        let mut report = PathReport {
            round: 1,
            state: PathState::HandshakeFailed,
            relay_us: None,
            direct_us: None,
        };
        diag.begin(&offer, 1);
        diag.failed(PathState::PunchFailed);
        assert_eq!(diag.snapshot(false).state, PathState::PunchFailed);
        diag.report(report);
        diag.failed(PathState::PunchFailed);
        assert_eq!(diag.snapshot(false).state, PathState::HandshakeFailed);
        offer.round += 1;
        diag.begin(&offer, 3);
        diag.report(report);
        assert_eq!(diag.snapshot(false).state, PathState::Punching);
        diag.current.lock().unwrap().family = Some(6);
        report.round = 2;
        report.state = PathState::RelayFaster;
        report.relay_us = Some(9_500);
        diag.report(report);
        assert_eq!(diag.snapshot(false).state, PathState::RelayFaster);
        assert_eq!(diag.snapshot(false).relay_ms, Some(9.5));
        assert_eq!(diag.snapshot(true).state, PathState::Direct);
        diag.failed(PathState::Lost);
        diag.report(report);
        assert_eq!(diag.snapshot(false).state, PathState::Lost);
        assert_eq!(diag.snapshot(false).relay_ms, None);
    }

    /// 一个沉默的 UDP 端口和一个只回打洞包、不能完成 QUIC 的端口应得到不同的诊断。
    #[tokio::test]
    async fn silent_and_punch_only_peers_are_not_the_same_failure() {
        let local = SocketAddr::from(([127, 0, 0, 1], 0));
        let (socket, punch, runtime) = bind(local).unwrap();
        let ep =
            Endpoint::new_with_abstract_socket(Default::default(), None, socket, runtime).unwrap();
        let cert = Cert::generate().unwrap();
        for reply in [false, true] {
            let peer = tokio::net::UdpSocket::bind(local).await.unwrap();
            let addrs = [peer.local_addr().unwrap()];
            let mut listener = punch.listen(&addrs);
            let token = listener.token;
            let offer = DirectOffer {
                round: 1,
                addrs: addrs.to_vec(),
                cert: [1; 32],
                punch: Some([3; 16]),
                observed: None,
                ..Default::default()
            };
            let dial = connect(&ep, &cert, &offer, &addrs, &punch, &mut listener);
            tokio::pin!(dial);
            let receive = async {
                let mut packet = [0; 1500];
                loop {
                    let (n, from) = peer.recv_from(&mut packet).await.unwrap();
                    if n != 20 {
                        continue;
                    }
                    assert_eq!(&packet[4..n], &[3; 16]);
                    if reply {
                        packet[4..n].copy_from_slice(&token);
                        peer.send_to(&packet[..n], from).await.unwrap();
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    break;
                }
            };
            tokio::select! {
                _ = &mut dial => panic!("missing controller punch"),
                _ = receive => {}
            }
            tokio::time::pause();
            tokio::time::advance(TEST_CONNECT_TIMEOUT).await;
            let failure = dial.await.unwrap_err();
            tokio::time::resume();
            assert_eq!(
                failure,
                if reply {
                    PathState::HandshakeFailed
                } else {
                    PathState::PunchFailed
                }
            );
        }
    }

    /// 模拟被控端连中转和连控制端时 NAT 映射到不同端口：唯一公告的端口不应答，
    /// 必须从同一个 UDP socket 读出打洞包的来源，才能用真正的 QUIC 双向认证连上。
    #[tokio::test]
    async fn connects_to_the_port_observed_on_the_punch() {
        let localhost = SocketAddr::from(([127, 0, 0, 1], 0));
        let endpoint = |config| {
            let (socket, punch, runtime) = bind(localhost).unwrap();
            let ep = Endpoint::new_with_abstract_socket(
                EndpointConfig::default(),
                config,
                socket,
                runtime,
            )
            .unwrap();
            let addr = SocketAddr::new(localhost.ip(), ep.local_addr().unwrap().port());
            (ep, punch, addr)
        };
        let host_cert = Cert::generate().unwrap();
        let cert = Cert::generate().unwrap();
        let (host, sender, actual) = endpoint(Some(tls::server_config(&host_cert).unwrap()));
        let (controller, punch, to) = endpoint(None);
        let stale = tokio::net::UdpSocket::bind(localhost).await.unwrap();
        let advertised = [stale.local_addr().unwrap()];
        let mut listening = punch.listen(&advertised);
        let token = listening.token;
        let offer = DirectOffer {
            round: 1,
            addrs: advertised.to_vec(),
            cert: host_cert.fingerprint,
            punch: Some(rand::random()),
            observed: Some(1),
            ..Default::default()
        };
        // 被控端拿到的控制端端口也过期了。必须能从控制端回打的同一 socket 学到真实端口。
        let mut host_listener = sender.listen_with(offer.punch.unwrap(), &advertised, Some(token));
        let mut shots = sender.shots(&advertised, Some(token));
        let dial = connect(
            &controller,
            &cert,
            &offer,
            &advertised,
            &punch,
            &mut listening,
        );
        let accept = async {
            let mut buf = [0; 1500];
            stale.recv_from(&mut buf).await.unwrap();
            sender.send(to, Some(token));
            let learned = shots.next(&mut host_listener.learned).await;
            assert_eq!(learned, to);
            host.accept().await.unwrap().await.unwrap()
        };
        let (conn, peer) =
            tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(dial, accept) })
                .await
                .expect("the learned port was not tried");
        assert_eq!(canonical(conn.unwrap().remote_address()), actual);
        assert_eq!(tls::peer_fingerprint(&peer), Some(cert.fingerprint));
    }
}
