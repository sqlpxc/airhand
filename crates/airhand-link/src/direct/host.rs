//! 被控端的直连（见 [`super`] 的模块说明）。
//!
//! * [`DirectHub`]：被控端和服务器的一条连接上一个。在连中转的 endpoint 上接受控制端连过来的直连，按控制端证书的指纹
//!   交给那个会话（有会话在发候选地址时才接受：被控端不是一台随便能连的服务器）；
//! * [`run`]：每个会话一个任务。会话开始之后发一轮候选地址（[`HostMsg::Direct`]，带着本端证书的指纹），等控制端回答
//!   （带着它的指纹）、打洞、等它连过来（它可能从好几个地址都连上了：用它开了流的那一条，见 [`chosen`]）；
//!   通了之后接到会话的 [`Paths`] 上，每 [`PROBE_EVERY`] 在两条路上各探测一次（`HostDatagram::Probe`），
//!   按 [`Selector`] 换路；断了过一会儿再来一轮。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use airhand_proto::SessionLane;
use airhand_proto::handshake::RoutePolicy;
use airhand_proto::session::{
    DIRECT_CAP_ALL, DirectOffer, HostDatagram, HostMsg, PathReport, PathState,
};
use anyhow::{Context, Result};
use quinn::{Connection, Endpoint, RecvStream};
use tokio::sync::{Notify, Semaphore, mpsc};
use tokio::task::JoinSet;
use tokio::time::Instant;
use tracing::{debug, info, warn};

use super::Via;
use super::pool::{
    self, DirectPool, MAX_EXTRA_SOCKETS, RoundPunchSlots, RoundSlot, SlotRef, send_all_slots,
    send_from_slot,
};
use super::punch::{
    PunchMode, PunchTicker, RANDOM_CONE_TOTAL_BUDGET, plan_for_offer,
};
use super::select::{PROBE_EVERY, Selector, Switch};
use super::stun::StunConfig;
use super::tls::{self, Cert};
use crate::clock::now_us;
use crate::host::{Acks, Outbox, Request};
use crate::lanes::{Feed, accept_direct, open_lane};
use crate::paths::{DatagramSender, Paths};
use crate::tasks::OwnedTask;

/// 同时最多这么多条还没交给会话的直连（握手中、等控制端的回答到）
const MAX_ARRIVING: usize = 8;
/// 发了候选地址之后最多等控制端的回答这么久
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);
/// 收到控制端的回答之后最多等它连过来这么久；连过来的连接最多等它的回答这么久（回答和连接谁先到都可能）
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// 直连断了之后过这么久再来一轮
const RETRY_AFTER_LOSS: Duration = Duration::from_secs(2);
/// 打不通（例如对称 NAT）：再试几次，间隔越来越长，之后这个会话不再试。
/// 随机类窗口（RandomCone/BothRandom 6s）失败后的间隔已收紧，避免总等待过长。
const RETRY_AFTER_FAILURE: [Duration; 5] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(3),
    Duration::from_secs(5),
    Duration::from_secs(8),
];

/// 到达的直连连接，以及它落在哪个动态额外端口上（若落在额外端口上，需要把 slot 留给连接）。
struct Arrival {
    conn: Connection,
    keep: Option<Arc<RoundSlot>>,
}

#[derive(Default)]
struct HubState {
    /// 正在发候选地址的会话有几个：只有这时才接受直连
    offering: usize,
    /// 控制端的证书指纹 → 等它连过来的会话
    expecting: HashMap<[u8; 32], mpsc::Sender<Arrival>>,
}

/// 被控端和服务器的一条连接上的直连（见模块说明）
pub struct DirectHub {
    pool: Arc<DirectPool>,
    relay: Connection,
    cert: Cert,
    state: Mutex<HubState>,
    /// 有会话开始等控制端了
    expected: Notify,
}

/// 交给每个会话的直连（[`crate::host::Incoming::direct`]）
#[derive(Clone)]
pub struct HostLink {
    pub hub: Arc<DirectHub>,
    /// 服务器看到的本机地址（`ServerMsg::Incoming::observed`）
    pub observed: SocketAddr,
}

/// 一个会话在发候选地址（[`DirectHub::offering`]），丢掉时不再算
struct Offering(Arc<DirectHub>);

impl Drop for Offering {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().offering -= 1;
    }
}

/// 一个会话在等证书指纹是这个的控制端连过来（[`DirectHub::expect`]），丢掉时不再等
struct Expecting(Arc<DirectHub>, [u8; 32]);

impl Drop for Expecting {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().expecting.remove(&self.1);
    }
}

impl DirectHub {
    /// 在被控端和服务器的连接上开始接受直连（`endpoint`、`punch`、`relay` 是 [`crate::net::Signal`] 里的）。
    /// 返回的任务丢掉时停止
    pub fn start(
        endpoint: &Endpoint,
        punch: &super::Punch,
        relay: &Connection,
    ) -> Result<(Arc<Self>, OwnedTask<()>)> {
        let cert = Cert::generate()?;
        let server_config = tls::server_config(&cert)?;
        let pool = Arc::new(DirectPool::new(
            endpoint.clone(),
            punch.clone(),
            Some(server_config),
            StunConfig::from_env(),
            MAX_EXTRA_SOCKETS,
            relay.remote_address(),
        )?);
        let hub = Arc::new(Self {
            pool: pool.clone(),
            relay: relay.clone(),
            cert,
            state: Mutex::default(),
            expected: Notify::new(),
        });
        let accept_hub = hub.clone();
        let task = OwnedTask(tokio::spawn(async move {
            let mut accepts = JoinSet::new();
            for slot in pool.slots() {
                let hub = accept_hub.clone();
                let endpoint = slot.endpoint.clone();
                accepts.spawn(async move { hub.accept_on(endpoint, None).await });
            }
            while accepts.join_next().await.is_some() {}
        }));
        Ok((hub, task))
    }

    fn offering(self: &Arc<Self>) -> Offering {
        self.state.lock().unwrap().offering += 1;
        Offering(self.clone())
    }

    fn expect(self: &Arc<Self>, controller: [u8; 32]) -> (mpsc::Receiver<Arrival>, Expecting) {
        let (tx, rx) = mpsc::channel(1);
        self.state.lock().unwrap().expecting.insert(controller, tx);
        self.expected.notify_waiters();
        (rx, Expecting(self.clone(), controller))
    }

    async fn accept_on(self: Arc<Self>, endpoint: Endpoint, keep: Option<Arc<RoundSlot>>) {
        let arriving = Arc::new(Semaphore::new(MAX_ARRIVING));
        while let Some(incoming) = endpoint.accept().await {
            let wanted = self.state.lock().unwrap().offering > 0;
            let permit = arriving.clone().try_acquire_owned();
            let (true, Ok(permit)) = (wanted, permit) else {
                incoming.refuse();
                continue;
            };
            let hub = self.clone();
            let keep = keep.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let from = incoming.remote_address();
                match tokio::time::timeout(CONNECT_TIMEOUT, hub.arrive(incoming, keep)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => debug!(%from, "refused a direct connection: {e:#}"),
                    Err(_) => debug!(%from, "a direct connection isn't expected by any session"),
                }
            });
        }
    }

    /// 控制端连过来：握手，按它证书的指纹交给在等它的会话（会话可能还没收到它的回答：等一会儿）
    async fn arrive(&self, incoming: quinn::Incoming, keep: Option<Arc<RoundSlot>>) -> Result<()> {
        let conn = incoming.accept()?.await?;
        let fp = tls::peer_fingerprint(&conn).context("no client certificate")?;
        loop {
            let expected = self.expected.notified();
            tokio::pin!(expected);
            // 先登记 waiter 再检查表，避免检查完到 await 之间新会话注册时丢掉通知。
            expected.as_mut().enable();
            let to = self.state.lock().unwrap().expecting.get(&fp).cloned();
            if let Some(to) = to {
                return to
                    .send(Arrival {
                        conn,
                        keep: keep.clone(),
                    })
                    .await
                    .ok()
                    .context("the session ended");
            }
            expected.await;
        }
    }
}

/// 会话的直连任务要的东西（[`crate::host::HostStreams`] 给）
pub(crate) struct Session {
    pub policy: RoutePolicy,
    pub link: HostLink,
    pub session_id: u64,
    /// 会话的两条路：直连通了接上去、断了拿下来，画面、声音走哪条由这里决定
    pub paths: Paths,
    /// 发探测（控制数据报，每条路各一个）
    pub datagrams: DatagramSender,
    /// 弹回来的探测：从哪条路来、发出的时刻（`ControllerDatagram::Echo`，读任务转过来的）
    pub echoes: mpsc::Receiver<(Via, u64)>,
    /// 直连上来的流、数据报交给会话
    pub feed: Feed,
    /// 发 [`HostMsg::Direct`]
    pub out: Outbox,
    /// 控制端的回答（[`airhand_proto::session::ControllerMsg::Direct`]，读任务转过来的）
    pub answers: mpsc::Receiver<DirectOffer>,
    /// 画面的确认交给谁（平台的，会话开始时才有）：换路时告诉它
    pub acks: Arc<OnceLock<Arc<dyn Acks>>>,
    /// 直连断了要一个关键帧：交给会话
    pub keyframe: mpsc::WeakSender<Request>,
    /// 会话开始了（发了 Hello）才开始：之前不把本机的地址告诉控制端
    pub started: Arc<Notify>,
}

/// 会话的直连任务（见模块说明）。会话结束时被丢掉
pub(crate) async fn run(mut s: Session) {
    s.started.notified().await;
    let mut round = 0;
    let mut failures = 0;
    let mut random_cone_spent = Duration::ZERO;
    loop {
        round += 1;
        let hub = s.link.hub.clone();
        let candidates = hub
            .pool
            .gather_candidates(s.link.observed, hub.relay.remote_address(), round)
            .await;
        debug!(
            session_id = s.session_id,
            round,
            candidates = candidates.candidates.len(),
            groups = candidates.groups.len(),
            stun_successes = candidates.stun_successes,
            firewall_blocked = candidates.firewall_blocked,
            nat = ?candidates.nat,
            ?candidates.addrs,
            "offering a direct path"
        );
        // 先开始接受再发：控制端一收到就会连过来
        let offering = hub.offering();
        let token = rand::random();
        let offer = DirectOffer {
            round,
            addrs: candidates.addrs.clone(),
            cert: hub.cert.fingerprint,
            punch: Some(token),
            observed: Some(candidates.families),
            nat: Some(candidates.nat),
            candidates: Some(candidates.candidates.clone()),
            capabilities: Some(DIRECT_CAP_ALL),
            group_nats: Some(candidates.group_nats()),
        };
        if s.out.send(&HostMsg::Direct(offer)).is_err() {
            return;
        }
        let fallback_round = failures == 1;
        let conn = establish(
            &mut s,
            round,
            token,
            &candidates,
            fallback_round,
            &mut random_cone_spent,
        )
        .await;
        drop(offering);
        let used = match conn {
            Ok((conn, first, keep)) => {
                info!(
                    session_id = s.session_id,
                    peer = %conn.remote_address(),
                    "direct connection established, media path not yet selected"
                );
                let used = serve(&mut s, round, conn, first).await;
                drop(keep);
                used
            }
            Err(state) => {
                info!(
                    session_id = s.session_id,
                    round,
                    ?state,
                    "direct path attempt failed"
                );
                let _ = s.out.send(&HostMsg::PathReport(PathReport {
                    round,
                    state,
                    relay_us: None,
                    direct_us: None,
                }));
                if random_cone_spent >= RANDOM_CONE_TOTAL_BUDGET {
                    info!(
                        session_id = s.session_id,
                        "punch budget exhausted, staying on the relay"
                    );
                    return;
                }
                false
            }
        };
        if used {
            failures = 0;
            random_cone_spent = Duration::ZERO;
            tokio::time::sleep(RETRY_AFTER_LOSS).await;
            continue;
        }
        // 没连上，或者连上了却用不了：都算没打通，间隔越来越长（不能每轮都当成"通过又断了"，那样会一直重来）
        let Some(wait) = RETRY_AFTER_FAILURE.get(failures) else {
            info!(
                session_id = s.session_id,
                "no direct path, staying on the relay"
            );
            return;
        };
        failures += 1;
        debug!(
            session_id = s.session_id,
            round, "no direct path this round"
        );
        tokio::time::sleep(*wait).await;
    }
}

/// 等控制端回答这一轮、打洞、等它连过来。返回它用的那条连接、它在上面开的第一条流，
/// 以及连接若落在动态额外端口上需要保留到连接关闭的 slot。
async fn establish(
    s: &mut Session,
    round: u32,
    token: [u8; 16],
    local: &pool::CandidateSet,
    fallback_round: bool,
    random_cone_spent: &mut Duration,
) -> Result<(Connection, RecvStream, Option<Arc<RoundSlot>>), PathState> {
    let answer = tokio::time::timeout(ANSWER_TIMEOUT, async {
        loop {
            let a = s.answers.recv().await?;
            if a.round == round {
                return Some(a);
            }
        }
    })
    .await
    .ok()
    .flatten()
    .ok_or(PathState::NoAnswer)?;
    let hub = s.link.hub.clone();
    let (mut arrived, _expecting) = hub.expect(answer.cert);
    let remote = pool::usable_candidates(&pool::offer_candidates(&answer));
    let remote_addrs: Vec<SocketAddr> = remote.iter().map(|c| c.addr).collect();
    if remote_addrs.is_empty() {
        return Err(PathState::Unavailable);
    }
    let plan = plan_for_offer(local, &answer, fallback_round);
    let mode = plan.mode();
    let budget = plan.budget();
    if matches!(mode, PunchMode::RandomCone | PunchMode::BothRandom)
        && *random_cone_spent >= RANDOM_CONE_TOTAL_BUDGET
    {
        return Err(PathState::Unavailable);
    }
    debug!(
        session_id = s.session_id,
        round,
        local_nat = ?local.nat,
        remote_nat = ?answer.nat,
        remote_capabilities = ?answer.capabilities,
        ?mode,
        selected = ?plan.selected(),
        extra_ports = budget.extra_ports,
        random_targets = budget.random_targets,
        duration_ms = budget.duration().as_millis(),
        ?remote_addrs,
        "punching"
    );
    let mut listening = hub.pool.listen_with(token, &remote_addrs, answer.punch);
    let round_slots = if budget.extra_ports > 0 {
        match plan.extra_bind() {
            Some(bind) => RoundPunchSlots::bind(&hub.pool, bind, budget.extra_ports),
            None => RoundPunchSlots::empty(),
        }
    } else {
        RoundPunchSlots::empty()
    };
    let mut slots: Vec<SlotRef> = hub.pool.slot_refs();
    let extra_slots: Vec<Arc<RoundSlot>> = round_slots.slots().to_vec();
    slots.extend(round_slots.slot_refs());
    drop(round_slots);
    debug!(
        session_id = s.session_id,
        round,
        ?mode,
        bound_extra = extra_slots.len(),
        "host punch plan ready"
    );

    // 动态额外端口也要在本轮期间接受 QUIC；本轮结束未承载连接的 accept 任务和 socket 一起释放。
    let mut extra_accepts = JoinSet::new();
    for slot in &extra_slots {
        let hub = hub.clone();
        let endpoint = slot.endpoint.clone();
        let keep = slot.clone();
        extra_accepts.spawn(async move { hub.accept_on(endpoint, Some(keep)).await });
    }

    let initial = plan.initial_dials().to_vec();
    let regular_slot = plan.regular_slot();
    let random_probe_slot = plan.random_probe_slot();
    let extra_targets = plan.extra_targets().to_vec();
    let extra_batch = budget.extra_batch;
    let duration = budget.duration();
    for &to in &initial {
        send_from_slot(&slots, regular_slot, to, answer.punch);
    }
    let mut ticker = PunchTicker::new(plan);
    let pick = chosen(&mut arrived);
    tokio::pin!(pick);
    let started = Instant::now();
    let result = tokio::time::timeout(duration, async {
        loop {
            tokio::select! {
                batch = ticker.tick() => {
                    for to in batch.targets {
                        send_from_slot(&slots, regular_slot, to, answer.punch);
                    }
                    for to in batch.random {
                        send_from_slot(&slots, random_probe_slot, to, answer.punch);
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
                                slot.punch.send(to, answer.punch);
                            }
                        }
                    }
                }
                Some(peer) = listening.learned.recv() => {
                    debug!(
                        session_id = s.session_id,
                        slot = peer.slot,
                        addr = %peer.addr,
                        "learned peer-reflexive controller address"
                    );
                    // 学习到新地址后从本轮所有 slot 回打是有意行为：在对称 NAT 上多开映射。
                    send_all_slots(&slots, peer.addr, answer.punch);
                }
                c = &mut pick => return c,
            }
        }
    }).await.ok().flatten();
    extra_accepts.abort_all();
    if matches!(mode, PunchMode::RandomCone | PunchMode::BothRandom) {
        *random_cone_spent += started.elapsed();
    }
    result.ok_or_else(|| {
        if listening.heard() {
            PathState::HandshakeFailed
        } else {
            PathState::PunchFailed
        }
    })
}

/// 控制端连过来的直连里它用的那一条，和它在上面开的第一条流。
///
/// 它往本端的每个地址都发起连接，好几个地址通到这里时（同一台电脑的不同地址、局域网的 IPv4 和 IPv6……）会连上好几条。
/// 它用它那边先连上的那条，马上在上面开控制通道，其余的关掉；这边要是也拿先连上的那条，两边的"先"不一定是同一条：
/// 这边用着它已经关掉的那条，它用着这边不要的那条，直连通了却用不上。所以这边等的是第一条开了流的连接。
/// 其余的连接随之丢掉（关掉）。`arrived` 没有连接要来了时返回 `None`
async fn chosen(
    arrived: &mut mpsc::Receiver<Arrival>,
) -> Option<(Connection, RecvStream, Option<Arc<RoundSlot>>)> {
    let mut opened = JoinSet::new();
    loop {
        tokio::select! {
            Some(arrival) = arrived.recv() => {
                let Arrival { conn, keep } = arrival;
                opened.spawn(async move {
                    let first = conn.accept_uni().await;
                    (conn, first, keep)
                });
            }
            // 只匹配 `Some(_)`：没被选中、被关掉的连接不能让这个分支在这一轮 select 里停用（见 lanes 的 Router::run）
            Some(r) = opened.join_next() => {
                if let Ok((conn, Ok(first), keep)) = r {
                    return Some((conn, first, keep));
                }
            }
            else => return None,
        }
    }
}

/// 直连通着的时候：两条路上探测，按 [`Selector`] 换路，直到直连断了。`first`：控制端在它上面开的第一条流。
/// 本端的通道开不了（直连没用上）时返回 false
async fn serve(s: &mut Session, round: u32, conn: Connection, first: RecvStream) -> bool {
    let mut tasks = JoinSet::new();
    tasks.spawn(accept_direct(
        conn.clone(),
        s.session_id,
        s.feed.clone(),
        Some(first),
    ));
    match open_lane(&conn, s.session_id, SessionLane::Control).await {
        Ok(send) => {
            tasks.spawn(s.paths.attach(conn.clone(), send));
        }
        Err(e) => {
            warn!(
                session_id = s.session_id,
                "can't open the direct lanes: {e:#}"
            );
            conn.close(0u32.into(), b"lanes");
            return false;
        }
    }
    // 直连已接上，但还没有量过往返时延，媒体仍走中转。
    select_media(s, Via::Relay);
    let mut sel = Selector::new(s.policy);
    let connected = Instant::now();
    let mut last_report: Option<(PathReport, Instant)> = None;
    // 往这条直连上写画面失败了（之前报告的都是别的直连的）
    let mut broken = s.paths.broken();
    let mut tick = tokio::time::interval(PROBE_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let switch = tokio::select! {
            _ = tick.tick() => {
                // 两条路上各发一个探测，控制端从同一条路弹回来
                let probe = HostDatagram::Probe { t: now_us() };
                s.datagrams.send_on(Via::Relay, &probe);
                s.datagrams.send_on(Via::Direct, &probe);
                sel.decide(Instant::now())
            }
            e = s.echoes.recv() => {
                let Some((via, t)) = e else { break };
                let rtt = now_us().saturating_sub(t) as f64 / 1000.0;
                sel.sample(via, rtt, Instant::now());
                continue;
            }
            r = broken.changed() => {
                if r.is_err() {
                    break;
                }
                Some(sel.broken(Instant::now()))
            }
            e = conn.closed() => {
                info!(session_id = s.session_id, "direct path closed: {e}");
                break;
            }
        };
        if let Some(sw) = switch {
            info!(
                session_id = s.session_id,
                to = ?sw.to,
                lost = sw.lost,
                relay_ms = ?sel.rtt(Via::Relay),
                direct_ms = ?sel.rtt(Via::Direct),
                "video and audio switch paths"
            );
            apply(s, sw);
        }
        let now = Instant::now();
        let mut report = sel.report(round, now);
        if report.state == PathState::Measuring
            && now.duration_since(connected) >= Duration::from_secs(3)
        {
            report.state = PathState::Standby;
        }
        if last_report.is_none_or(|(old, sent)| {
            old.state != report.state
                || (old != report && now.duration_since(sent) >= Duration::from_secs(2))
        }) {
            if last_report.is_none_or(|(old, _)| old.state != report.state) {
                info!(session_id = s.session_id, ?report, "direct path status");
            }
            let _ = s.out.send(&HostMsg::PathReport(report));
            last_report = Some((report, now));
        }
    }
    if sel.media() == Via::Direct {
        apply(
            s,
            Switch {
                to: Via::Relay,
                lost: true,
            },
        );
    }
    s.paths.detach();
    conn.close(0u32.into(), b"closed");
    true
}

/// 控制通道可靠有序，且中转上始终有一份。即使直连刚断、画面不动，控制端也能跟上选路。
fn select_media(s: &Session, via: Via) {
    let direct = s.paths.set_media(via);
    let _ = s.out.send(&HostMsg::MediaPath { direct });
}

/// 换路：画面、声音的写任务下一帧走新的路，告诉平台的码率控制（新的路时延不一样；断了的话在途的帧不会确认了），
/// 断了的话要一个关键帧（接收端不再等断在直连上的帧）
fn apply(s: &Session, sw: Switch) {
    select_media(s, sw.to);
    if let Some(acks) = s.acks.get() {
        acks.path_changed(sw.lost);
    }
    if sw.lost
        && let Some(tx) = s.keyframe.upgrade()
    {
        let _ = tx.try_send(Request::Keyframe(None));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::quic_pair;

    /// 控制端从两个地址都连上了：先到这边的那条它没选（还没来得及关），它在后到的那条上开了控制通道。
    /// 这边要用后那条，而不是先连上的那条（那样两边用的不是同一条，直连通了却用不上）
    #[tokio::test]
    async fn the_host_uses_the_connection_the_controller_chose() {
        let (_ignored, first) = quic_pair().await;
        let (picked, second) = quic_pair().await;
        let want = second.stable_id();
        let (tx, mut arrived) = mpsc::channel(1);
        tokio::spawn(async move {
            tx.send(Arrival { conn: first, keep: None }).await.unwrap();
            tx.send(Arrival { conn: second, keep: None }).await.unwrap();
        });
        let controller = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let mut lane = picked.open_uni().await.unwrap();
            lane.write_all(b"lane").await.unwrap();
            lane
        };
        let (got, _lane) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(5), chosen(&mut arrived)),
            controller
        );
        let (conn, mut stream, keep) = got.unwrap().unwrap();
        assert!(keep.is_none());
        assert_eq!(conn.stable_id(), want);
        let mut b = [0u8; 4];
        stream.read_exact(&mut b).await.unwrap();
        assert_eq!(&b, b"lane");
    }

    /// 一条连接也没来、也不会再来了：不等
    #[tokio::test]
    async fn no_connection_no_choice() {
        let (tx, mut arrived) = mpsc::channel::<Arrival>(1);
        drop(tx);
        assert!(chosen(&mut arrived).await.is_none());
    }
}
