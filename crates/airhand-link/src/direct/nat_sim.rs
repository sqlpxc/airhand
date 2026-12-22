//! 基于 `test-hooks` 的用户态 NAT 集成测试：验证 `RandomSymmetric ↔ Cone` 联合探测、
//! 请求/响应、slot 学习、QUIC 竞速和额外端口生命周期。

#![cfg(all(test, feature = "test-hooks"))]

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use airhand_proto::session::{DIRECT_CAP_ALL, DirectOffer, NatType};
use quinn::{Endpoint, EndpointConfig};

use super::pool::{
    CandidateSet, DirectPool, RoundPunchSlots, RoundSlot, SlotRef, send_from_slot,
};
use super::punch::{PunchBatch, PunchTicker, plan_for_offer};
use super::socket::test_net::{NatMode, NatNet};
use super::socket::{Punch, Token, bind};
use super::stun::StunConfig;
use super::tls::{self, Cert, SERVER_NAME};

fn endpoint() -> (Endpoint, Punch) {
    let (socket, punch, runtime) = bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let endpoint = Endpoint::new_with_abstract_socket(
        EndpointConfig::default(),
        None,
        socket,
        runtime,
    )
    .unwrap();
    (endpoint, punch)
}

fn offer(round: u32, cert: [u8; 32], token: Token, candidates: &CandidateSet, nat: NatType) -> DirectOffer {
    DirectOffer {
        round,
        addrs: candidates.addrs.clone(),
        cert,
        punch: Some(token),
        observed: Some(candidates.families),
        nat: Some(nat),
        candidates: Some(candidates.candidates.clone()),
        capabilities: Some(DIRECT_CAP_ALL),
        group_nats: Some(candidates.group_nats()),
    }
}

#[allow(clippy::too_many_arguments)]
fn send_batch(
    slots: &[SlotRef],
    extra_slots: &[Arc<RoundSlot>],
    regular_slot: Option<u16>,
    random_slot: Option<u16>,
    extra_targets: &[SocketAddr],
    extra_batch: usize,
    batch: PunchBatch,
    token: Option<Token>,
) {
    for to in batch.targets {
        send_from_slot(slots, regular_slot, to, token);
    }
    for to in batch.random {
        send_from_slot(slots, random_slot, to, token);
    }
    if let Some(step) = batch.extra_step
        && !extra_slots.is_empty()
        && !extra_targets.is_empty()
    {
        let batch_len = extra_batch.min(extra_slots.len());
        let start = step.wrapping_mul(batch_len) % extra_slots.len();
        for i in 0..batch_len {
            let slot = &extra_slots[(start + i) % extra_slots.len()];
            for &to in extra_targets {
                slot.punch.send(to, token);
            }
        }
    }
}

/// 跑一次 RandomSymmetric ↔ Cone 联合打洞。`controller_is_random` 为 true 时控制端是随机侧，
/// 否则被控端是随机侧；返回连接是否落在额外 socket 上。
async fn run_joint_punch(controller_is_random: bool) {
    let net = NatNet::new();
    net.set_next_port(6000);
    let random_ip: IpAddr = "203.0.113.10".parse().unwrap();
    let cone_ip: IpAddr = "198.51.100.20".parse().unwrap();

    let random_cert = Cert::generate().unwrap();
    let cone_cert = Cert::generate().unwrap();
    let (host_cert, client_cert) = if controller_is_random {
        (&cone_cert, &random_cert)
    } else {
        (&random_cert, &cone_cert)
    };
    let host_server = tls::server_config(host_cert).unwrap();

    let (random_ep, random_punch) = endpoint();
    let random_pool = DirectPool::new(
        random_ep,
        random_punch,
        if controller_is_random {
            None
        } else {
            Some(host_server.clone())
        },
        StunConfig::default(),
        0,
        "127.0.0.1:4433".parse().unwrap(),
    )
    .unwrap();
    let (cone_ep, cone_punch) = endpoint();
    let cone_pool = DirectPool::new(
        cone_ep,
        cone_punch,
        if controller_is_random {
            Some(host_server)
        } else {
            None
        },
        StunConfig::default(),
        0,
        "127.0.0.1:4433".parse().unwrap(),
    )
    .unwrap();

    let random_publics = random_pool.set_test_net(
        net.clone(),
        NatMode::RandomSymmetric,
        vec![random_ip],
        Some(5000),
    );
    let cone_publics = cone_pool.set_test_net(
        net.clone(),
        NatMode::ConePortRestricted,
        vec![cone_ip],
        Some(7000),
    );
    let random_public = random_publics[0];
    let cone_public = cone_publics[0];
    random_pool.set_test_nat(NatType::RandomSymmetric);
    cone_pool.set_test_group_nat(None, 1, NatType::Cone);

    let random_set = random_pool
        .gather_candidates(random_public, "127.0.0.1:4433".parse().unwrap(), 1)
        .await;
    let cone_set = cone_pool
        .gather_candidates(cone_public, "127.0.0.1:4433".parse().unwrap(), 1)
        .await;
    assert_eq!(random_set.groups[0].nat, NatType::RandomSymmetric);
    assert_eq!(cone_set.groups[0].nat, NatType::Cone);

    let random_token: Token = rand::random();
    let cone_token: Token = rand::random();
    let random_offer = offer(
        1,
        random_cert.fingerprint,
        random_token,
        &random_set,
        NatType::RandomSymmetric,
    );
    let cone_offer = offer(
        1,
        cone_cert.fingerprint,
        cone_token,
        &cone_set,
        NatType::Cone,
    );

    let random_plan = plan_for_offer(&random_set, &cone_offer, false);
    let cone_plan = plan_for_offer(&cone_set, &random_offer, false);
    assert_eq!(random_plan.budget().extra_ports, 150);
    assert_eq!(cone_plan.random().len(), 500);

    let round_slots = RoundPunchSlots::bind(
        &random_pool,
        random_plan.extra_bind().unwrap(),
        random_plan.budget().extra_ports,
    );
    assert!(round_slots.len() >= 100);

    let mut random_listening = random_pool.listen_with(random_token, &[cone_public], Some(cone_token));
    let mut cone_listening = cone_pool.listen_with(cone_token, &[random_public], Some(random_token));

    let random_regular = random_plan.regular_slot();
    let random_random_slot = random_plan.random_probe_slot();
    let random_extra_targets = random_plan.extra_targets().to_vec();
    let random_extra_batch = random_plan.budget().extra_batch;
    let random_initial = random_plan.initial_dials().to_vec();
    let cone_regular = cone_plan.regular_slot();
    let cone_random_slot = cone_plan.random_probe_slot();
    let cone_initial = cone_plan.initial_dials().to_vec();

    let mut random_slots = random_pool.slot_refs();
    let extra_slots: Vec<Arc<RoundSlot>> = round_slots.slots().to_vec();
    random_slots.extend(round_slots.slot_refs());
    let cone_slots = cone_pool.slot_refs();

    // 先让随机侧主 socket 建立到 Cone 的映射（分配到一个不落在邻近探测范围的端口）。
    for &to in &random_initial {
        send_from_slot(&random_slots, random_regular, to, Some(cone_token));
    }
    for &to in &cone_initial {
        send_from_slot(&cone_slots, cone_regular, to, Some(random_token));
    }
    // 随机侧额外端口从 5001 开始分配，落在 Cone 侧 ±16 邻近探测范围内。
    net.set_next_port(5001);

    let mut random_ticker = PunchTicker::new(random_plan);
    let mut cone_ticker = PunchTicker::new(cone_plan);
    let mut random_learned = None;
    let mut cone_learned = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while (random_learned.is_none() || cone_learned.is_none())
        && tokio::time::Instant::now() < deadline
    {
        tokio::select! {
            Some(peer) = random_listening.learned.recv(), if random_learned.is_none() => {
                random_learned = Some(peer);
            }
            Some(peer) = cone_listening.learned.recv(), if cone_learned.is_none() => {
                cone_learned = Some(peer);
            }
            batch = random_ticker.tick() => {
                send_batch(
                    &random_slots,
                    &extra_slots,
                    random_regular,
                    random_random_slot,
                    &random_extra_targets,
                    random_extra_batch,
                    batch,
                    Some(cone_token),
                );
            }
            batch = cone_ticker.tick() => {
                send_batch(
                    &cone_slots,
                    &[],
                    cone_regular,
                    cone_random_slot,
                    &[],
                    0,
                    batch,
                    Some(random_token),
                );
            }
        }
    }
    let random_peer = random_learned.expect("random side did not learn Cone peer");
    let cone_peer = cone_learned.expect("Cone side did not learn random extra port");
    assert_ne!(random_peer.slot, 0, "expected the hit on an extra socket");

    let config = tls::client_config(client_cert, host_cert.fingerprint).unwrap();
    let controller_conn = if controller_is_random {
        let slot = random_slots
            .iter()
            .find(|s| s.index == random_peer.slot)
            .cloned()
            .expect("learned slot");
        let keep = slot.keep.clone().expect("extra slot keep");
        let endpoint = slot.endpoint.clone();
        // 模拟本轮结束：额外端口集合和未选中的 slot 全部释放，只保留承载连接的 slot。
        drop(random_slots);
        drop(round_slots);
        let host_endpoint = cone_pool.main_endpoint().clone();
        let host_accept = tokio::spawn(async move {
            let incoming = host_endpoint.accept().await.unwrap();
            incoming.await.unwrap()
        });
        let conn = tokio::time::timeout(
            Duration::from_secs(5),
            endpoint
                .connect_with(config, random_peer.addr, SERVER_NAME)
                .unwrap(),
        )
        .await
        .expect("controller connect timed out")
        .unwrap();
        let host_conn = tokio::time::timeout(Duration::from_secs(5), host_accept)
            .await
            .expect("host accept timed out")
            .unwrap();
        assert_eq!(tls::peer_fingerprint(&host_conn), Some(client_cert.fingerprint));
        (conn, host_conn, Some(keep))
    } else {
        let host_slot = random_slots
            .iter()
            .find(|s| s.index == random_peer.slot)
            .cloned()
            .expect("host extra slot");
        let keep = host_slot.keep.clone().expect("extra slot keep");
        let host_endpoint = host_slot.endpoint.clone();
        // 模拟本轮结束：只有收到连接的额外 slot 由连接任务保留。
        drop(random_slots);
        drop(round_slots);
        let host_accept = tokio::spawn(async move {
            let incoming = host_endpoint.accept().await.unwrap();
            incoming.await.unwrap()
        });
        let controller_endpoint = cone_pool.main_endpoint().clone();
        let conn = tokio::time::timeout(
            Duration::from_secs(5),
            controller_endpoint
                .connect_with(config, cone_peer.addr, SERVER_NAME)
                .unwrap(),
        )
        .await
        .expect("controller connect timed out")
        .unwrap();
        let host_conn = tokio::time::timeout(Duration::from_secs(5), host_accept)
            .await
            .expect("host accept timed out")
            .unwrap();
        assert_eq!(tls::peer_fingerprint(&host_conn), Some(client_cert.fingerprint));
        (conn, host_conn, Some(keep))
    };

    let (conn, host_conn, keep) = controller_conn;
    assert!(keep.is_some());
    // 额外 slot 的 endpoint 仍由 keep 持有：连接关闭前流数据照常通过。
    let mut send = conn.open_uni().await.unwrap();
    send.write_all(b"still-alive").await.unwrap();
    let mut recv = host_conn.accept_uni().await.unwrap();
    let mut buf = [0u8; 11];
    recv.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"still-alive");
    conn.close(0u32.into(), b"done");
    drop(keep);
}

#[tokio::test]
async fn random_cone_joint_punch_works_for_both_roles() {
    run_joint_punch(true).await;
    run_joint_punch(false).await;
}
