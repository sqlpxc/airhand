#![cfg(feature = "client")]

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use airhand_link::Problem;
use airhand_link::controller::{
    Command, ConnectOptions, ControllerService, Frontend, LanDiscovery, SessionEvent, SessionUi,
    UiClosed,
};
use airhand_link::flow::MAX_INFLIGHT_BYTES;
use airhand_link::host::{self, Admission, Flows, Gate, Pairing, PairingState, PairingStore};
use airhand_link::lan::{
    DiscoveryInfo, DiscoveryResponder, LanPeer, Listener, code_tag, host_key_hash,
};
use airhand_link::net::{LinkConfig, MemoryTrust, Trust};
use airhand_link::secure::{self, Identity, PairingAttempt};
use airhand_link::tasks::OwnedTask;
use airhand_link::wire::{read_msg, write_msg};
use airhand_proto::framing;
use airhand_proto::handshake::{HandshakeInit, Pattern, PublicKey};
use airhand_proto::lan::{LanAnnouncement, LanProbe, MAX_DISCOVERY_PACKET};
use airhand_proto::media::{self, VideoHeader};
use airhand_proto::session::{ByeReason, Codec, QualitySettings};
use airhand_proto::signal::{ClientHello, ClientMsg, Peer, ServerHello, ServerMsg, SessionGrant};
use airhand_proto::{ALPN, LAN_PAIRING_CODE, LAN_VERSION, MAX_SIGNAL_MSG, Role, minicbor};
use anyhow::Result;
use bytes::Bytes;
use tokio::net::UdpSocket;
use tokio::runtime::Handle;
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;

const PAIRING: &str = "012345";
const CODE: u32 = 482913;
const LOOPBACK: &str = "127.0.0.1:0";
const DEADLINE: Duration = Duration::from_secs(5);

struct MemoryStore;

impl PairingStore for MemoryStore {
    fn changed(&self, _state: &PairingState) {}
}

struct HostGate {
    identity: Identity,
    pairing: Pairing,
}

impl Gate for HostGate {
    fn identity(&self) -> Identity {
        self.identity.clone()
    }

    fn begin_pairing(&self) -> Option<Box<dyn PairingAttempt + '_>> {
        self.pairing.begin()
    }

    fn is_known(&self, key: &PublicKey) -> bool {
        self.pairing.is_known(key)
    }
}

struct TestPlatform {
    media: mpsc::Sender<Bytes>,
    reports: mpsc::UnboundedSender<(u64, u32)>,
    session_id: u64,
    flows: Arc<Flows>,
    lan: bool,
}

impl host::Platform for TestPlatform {
    type Event = ();

    fn acks(&self) -> Arc<dyn host::Acks> {
        self.flows.clone()
    }

    async fn start(&mut self, start: host::Start) -> Result<()> {
        // 500 Mbps 在默认 RTT 下的窗口应足够容纳已有一帧之后的 4 MiB。
        let flow = self.flows.get(0).unwrap();
        let seq = flow.sent(1);
        if self.lan {
            flow.set_target(500_000, false);
            assert!(flow.wait_room(MAX_INFLIGHT_BYTES, &AtomicBool::new(false), Duration::ZERO));
        }
        self.reports
            .send((self.session_id, start.settings.bitrate_kbps))?;
        let header = VideoHeader {
            seq,
            stream: 0,
            key: true,
            codec: Codec::H264,
            width: 8,
            height: 8,
            capture_us: 0,
            reference: None,
        };
        self.media
            .send(Bytes::from(media::frame(&header.encode(), &[b"frame"])))
            .await?;
        Ok(())
    }

    async fn request(&mut self, req: host::Request) -> Result<()> {
        if let host::Request::Settings(settings) = req {
            self.reports
                .send((self.session_id, settings.bitrate_kbps))?;
        }
        Ok(())
    }

    async fn next_event(&mut self) {
        std::future::pending().await
    }

    async fn event(&mut self, _: ()) -> Result<()> {
        Ok(())
    }

    async fn stop(self) {}
}

enum UiMessage {
    Packet(Vec<u8>),
    Event(SessionEvent),
}

struct Ui(mpsc::UnboundedSender<UiMessage>);

impl SessionUi for Ui {
    fn packet(&self, packet: Vec<u8>) -> Result<(), UiClosed> {
        self.0.send(UiMessage::Packet(packet)).map_err(|_| UiClosed)
    }

    fn event(&self, event: SessionEvent) -> Result<(), UiClosed> {
        self.0.send(UiMessage::Event(event)).map_err(|_| UiClosed)
    }
}

async fn recv<T>(rx: &mut mpsc::UnboundedReceiver<T>, expected: &str) -> T {
    timeout(DEADLINE, rx.recv())
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {expected}"))
        .unwrap_or_else(|| panic!("test channel closed while waiting for {expected}"))
}

fn quality(bitrate_kbps: u32) -> QualitySettings {
    QualitySettings {
        bitrate_kbps,
        ..QualitySettings::default()
    }
}

fn discovery(targets: Vec<std::net::SocketAddr>) -> LanDiscovery {
    LanDiscovery {
        targets: Some(targets),
        ..Default::default()
    }
}

fn link_config(server: String) -> Arc<LinkConfig> {
    Arc::new(LinkConfig {
        server,
        trust: Trust::FirstUse(Arc::new(MemoryTrust::default())),
        name: "controller".into(),
        os: "test".into(),
    })
}

#[tokio::test]
async fn lan_quic_pairs_reconnects_streams_and_kicks_without_a_server() {
    let listener = Listener::bind_addr(LOOPBACK.parse().unwrap()).unwrap();
    let addr = listener.local_addr().unwrap();
    let gate = Arc::new(HostGate {
        identity: Identity::generate(),
        pairing: Pairing::new(
            Some(PairingState {
                code: PAIRING.into(),
                ..Default::default()
            }),
            MemoryStore,
        ),
    });
    let responder = DiscoveryResponder::bind_addr(LOOPBACK.parse().unwrap()).unwrap();
    let config = discovery(vec![responder.local_addr().unwrap()]);
    let (discovery_state, state) = watch::channel(DiscoveryInfo {
        host_name: "LAN host".into(),
        host_os: "test OS".into(),
        port: addr.port(),
        host_key_hash: host_key_hash(gate.identity.public()),
        code: Some(CODE),
    });
    let _discovery = OwnedTask(tokio::spawn(responder.run(state)));
    let (commands, cmds) = mpsc::unbounded_channel();
    let (admissions, mut admitted) = mpsc::unbounded_channel();
    let (reports, mut settings) = mpsc::unbounded_channel();
    let (ended, mut endings) = mpsc::unbounded_channel();
    let mut host = OwnedTask(tokio::spawn(host::run_lan(
        listener,
        "LAN host",
        "test OS",
        move |inc| {
            let gate = gate.clone();
            let admissions = admissions.clone();
            let reports = reports.clone();
            let ended = ended.clone();
            async move {
                assert!(inc.lan);
                assert_eq!(inc.code, LAN_PAIRING_CODE);
                assert!(inc.peer.ip.is_loopback());
                assert!(inc.direct.is_none() && inc.file_limit.is_none());
                let session_id = inc.session_id;
                let pattern = framing::decode_known::<HandshakeInit>(&inc.init)
                    .unwrap()
                    .pattern;
                let conn = inc.conn.clone();
                let result = host::serve(inc, &*gate, 4, 4, |admitted, out| {
                    admissions
                        .send((session_id, pattern, admitted.admission, conn.clone()))
                        .unwrap();
                    TestPlatform {
                        media: out.video[0].clone(),
                        reports,
                        session_id,
                        flows: Arc::default(),
                        lan: true,
                    }
                })
                .await;
                ended.send((session_id, result)).unwrap();
            }
        },
        cmds,
    )));
    let offline = UdpSocket::bind(LOOPBACK).await.unwrap();
    let mut svc = ControllerService::start(
        link_config(offline.local_addr().unwrap().to_string()),
        Handle::current(),
        Arc::new(|_| {}),
        Arc::new(|_| {}),
        Identity::generate(),
    );
    svc.set_lan_discovery(Some(config));
    let (ui_tx, mut ui) = mpsc::unbounded_channel();

    let error = svc
        .connect(
            "482913",
            ConnectOptions::default(),
            Arc::new(Ui(ui_tx.clone())),
            Frontend::Browser,
        )
        .await
        .unwrap_err();
    assert_eq!(error, Problem::PairingRequired);
    let (refused, result) = recv(&mut endings, "host session completion").await;
    assert_eq!(refused, (1 << 40) + 1);
    assert!(result.is_err());

    let first = svc
        .connect(
            "482913",
            ConnectOptions {
                pairing: Some(PAIRING.into()),
                settings: quality(300_000),
                ..Default::default()
            },
            Arc::new(Ui(ui_tx)),
            Frontend::Browser,
        )
        .await
        .unwrap();
    assert!(first.lan);
    assert_eq!(first.code, "482 913");
    assert_eq!(first.host_name, "LAN host");
    assert_eq!(first.host_os, "test OS");
    assert_eq!(first.resume, [0; 16]);
    let (id, pattern, admission, first_conn) = recv(&mut admitted, "host admission").await;
    assert!(((1 << 40)..((1 << 53) - 1)).contains(&id));
    assert_ne!(id, refused);
    assert_eq!((pattern, admission), (Pattern::Pairing, Admission::Paired));
    assert_eq!(
        recv(&mut settings, "host quality settings").await,
        (id, 300_000)
    );
    timeout(DEADLINE, async {
        let mut video = false;
        loop {
            match recv(&mut ui, "controller event").await {
                UiMessage::Packet(packet) => {
                    let header = VideoHeader::decode(&packet).unwrap();
                    assert!(header.key);
                    svc.ack(first.sid, header.stream, header.seq).unwrap();
                    video = true;
                }
                UiMessage::Event(SessionEvent::Stats {
                    frames,
                    direct,
                    rtt_ms,
                    ..
                }) if frames > 0 && rtt_ms.is_some() => {
                    assert!(direct && video);
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("did not receive a video frame and direct stats with RTT");
    for (sent, expected) in [(300_000, 300_000), (500_000, 500_000), (900_000, 500_000)] {
        svc.command(Command::Settings {
            sid: first.sid,
            settings: quality(sent),
        })
        .unwrap();
        assert_eq!(
            recv(&mut settings, "host quality settings").await,
            (id, expected)
        );
    }
    svc.disconnect(first.sid);
    timeout(DEADLINE, first_conn.closed()).await.unwrap();
    assert_eq!(recv(&mut endings, "host session completion").await.0, id);

    discovery_state.send_modify(|info| info.code = None);
    let mut active = Vec::new();
    for (initial, expected) in [(500_000, 500_000), (900_000, 500_000)] {
        let (tx, rx) = mpsc::unbounded_channel();
        let opts = ConnectOptions {
            host_key: Some(first.host_key.clone()),
            settings: quality(initial),
            ..Default::default()
        };
        let ui = Arc::new(Ui(tx));
        let resumed = if active.is_empty() {
            let info = svc
                .connect("482913", opts, ui, Frontend::Browser)
                .await
                .unwrap();
            assert_eq!(info.code, "482 913");
            info
        } else {
            let info = svc
                .connect_lan(&addr.to_string(), opts, ui, Frontend::Browser)
                .await
                .unwrap();
            assert_eq!(info.code, addr.to_string());
            info
        };
        assert!(resumed.lan);
        assert_eq!(resumed.host_key, first.host_key);
        let (session_id, pattern, admission, conn) = recv(&mut admitted, "host admission").await;
        assert_ne!(session_id, id);
        assert_eq!((pattern, admission), (Pattern::Known, Admission::Known));
        assert_eq!(
            recv(&mut settings, "host quality settings").await,
            (session_id, expected)
        );
        active.push((session_id, conn, rx));
    }
    assert_ne!(active[0].0, active[1].0);
    commands.send(host::HostCmd::KickAll).unwrap();
    for (_, conn, mut ui) in active {
        timeout(DEADLINE, async {
            loop {
                if let UiMessage::Event(SessionEvent::Closed { reason, retry }) =
                    recv(&mut ui, "controller event").await
                {
                    assert_eq!(reason, Problem::Kicked);
                    assert!(!retry);
                    break;
                }
            }
        })
        .await
        .expect("controller did not receive Bye after KickAll");
        timeout(DEADLINE, conn.closed()).await.unwrap();
    }
    for _ in 0..2 {
        recv(&mut endings, "host session completion")
            .await
            .1
            .unwrap();
    }
    drop(commands);
    timeout(DEADLINE, &mut host.0).await.unwrap().unwrap();
}

#[tokio::test]
async fn discovery_reports_other_devices_and_only_resolves_matching_probes() {
    let remote = DiscoveryResponder::bind_addr(LOOPBACK.parse().unwrap()).unwrap();
    let local = DiscoveryResponder::bind_addr(LOOPBACK.parse().unwrap()).unwrap();
    let remote_addr = remote.local_addr().unwrap();
    let local_addr = local.local_addr().unwrap();
    let key = host_key_hash(&[1; 32]);
    let own_key = host_key_hash(&[2; 32]);
    let (state, remote_info) = watch::channel(DiscoveryInfo {
        host_name: "发现的设备".into(),
        host_os: "test OS".into(),
        port: 54321,
        host_key_hash: key,
        code: Some(CODE),
    });
    let (_local_state, local_info) = watch::channel(DiscoveryInfo {
        host_name: "本机".into(),
        host_key_hash: own_key,
        ..state.borrow().clone()
    });
    let _remote = OwnedTask(tokio::spawn(remote.run(remote_info)));
    let _local = OwnedTask(tokio::spawn(local.run(local_info)));
    let mut svc = ControllerService::start_lan(
        "controller",
        "test",
        Handle::current(),
        Identity::generate(),
    );
    assert!(svc.discover_lan().await.unwrap().is_empty());
    svc.set_lan_discovery(Some(LanDiscovery {
        self_host_key_hash: Some(own_key),
        ..discovery(vec![remote_addr, local_addr])
    }));
    assert_eq!(
        svc.discover_lan().await.unwrap(),
        vec![LanPeer {
            addr: "127.0.0.1:54321".into(),
            host_name: "发现的设备".into(),
            host_os: "test OS".into(),
            host_key_hash: secure::hex(&key),
        }]
    );

    let socket = UdpSocket::bind(LOOPBACK).await.unwrap();
    let nonce = [17; 16];
    let discover = LanProbe::Discover {
        version: LAN_VERSION,
        nonce,
    };
    let discover = minicbor::to_vec(discover).unwrap();
    socket.send_to(&discover, remote_addr).await.unwrap();
    let mut bytes = [0; MAX_DISCOVERY_PACKET];
    let (len, from) = timeout(DEADLINE, socket.recv_from(&mut bytes))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(from, remote_addr);
    let mut decoder = minicbor::Decoder::new(&bytes[..len]);
    assert_eq!(decoder.map().unwrap(), Some(6));
    let reply: LanAnnouncement = framing::decode_known(&bytes[..len]).unwrap();
    assert_eq!(reply.nonce, nonce);
    assert_eq!(reply.port, 54321);
    assert_eq!(reply.host_key_hash, key);

    for probe in [
        LanProbe::Resolve {
            version: LAN_VERSION,
            nonce,
            code_tag: Some(code_tag(&nonce, CODE + 1)),
            host_key_hash: Some(own_key),
        },
        LanProbe::Discover {
            version: LAN_VERSION + 1,
            nonce,
        },
    ] {
        socket
            .send_to(&minicbor::to_vec(probe).unwrap(), remote_addr)
            .await
            .unwrap();
    }
    let mut oversized = discover.clone();
    oversized.resize(MAX_DISCOVERY_PACKET + 1, 0);
    socket.send_to(&oversized, remote_addr).await.unwrap();
    assert!(
        timeout(Duration::from_millis(100), socket.recv_from(&mut bytes))
            .await
            .is_err()
    );

    state.send_modify(|info| info.port = 0);
    socket.send_to(&discover, remote_addr).await.unwrap();
    assert!(
        timeout(Duration::from_millis(100), socket.recv_from(&mut bytes))
            .await
            .is_err()
    );
}

struct KnownGate(Identity);

impl Gate for KnownGate {
    fn identity(&self) -> Identity {
        self.0.clone()
    }

    fn is_known(&self, _: &PublicKey) -> bool {
        true
    }
}

/// 在本地 QUIC 连接的另一端模拟信令及转发后的被控端，使用真实的会话握手与通道。
async fn mock_relay(
    endpoint: quinn::Endpoint,
    gate: KnownGate,
    reports: mpsc::UnboundedSender<(u64, u32)>,
) -> Result<()> {
    let conn = endpoint.accept().await.unwrap().await?;
    let (mut send, mut recv) = conn.accept_bi().await?;
    let mut buf = Vec::new();
    let hello: ClientHello = read_msg(&mut recv, MAX_SIGNAL_MSG, &mut buf)
        .await?
        .unwrap();
    assert_eq!(hello.role, Role::Controller);
    write_msg(&mut send, &ServerHello::new(None)).await?;
    let Some(ClientMsg::Connect {
        req_id, code, init, ..
    }) = read_msg(&mut recv, MAX_SIGNAL_MSG, &mut buf).await?
    else {
        panic!("expected a signal connection request");
    };
    assert_eq!(code, CODE);
    let (router, _router) = host::Router::start(&conn);
    let session_id = 1;
    write_msg(
        &mut send,
        &ServerMsg::ConnectResult {
            req_id,
            grant: Some(SessionGrant {
                session_id,
                host_name: "Relay host".into(),
                host_os: "test OS".into(),
                resume: [8; 16],
                observed: conn.remote_address(),
            }),
            error: None,
        },
    )
    .await?;
    let (_kick, kick) = watch::channel(ByeReason::Kicked);
    let incoming = host::Incoming {
        peer: Peer {
            name: "controller".into(),
            ip: conn.remote_address().ip(),
        },
        conn,
        router,
        session_id,
        init,
        code,
        kick,
        direct: None,
        file_limit: None,
        lan: false,
    };
    host::serve(incoming, &gate, 4, 4, |_, out| TestPlatform {
        media: out.video[0].clone(),
        reports,
        session_id,
        flows: Arc::default(),
        lan: false,
    })
    .await
}

async fn assert_relay_fallback(lan_matches: bool) {
    let cert = rcgen::generate_simple_self_signed(vec!["airhand".into()]).unwrap();
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
    let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![cert.cert.der().clone()], key.into())
    .unwrap();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(tls).unwrap();
    let endpoint = quinn::Endpoint::server(
        quinn::ServerConfig::with_crypto(Arc::new(crypto)),
        LOOPBACK.parse().unwrap(),
    )
    .unwrap();

    // 占住端口但不响应 QUIC，保证匹配场景的候选确实无法建链。
    let unreachable = UdpSocket::bind(LOOPBACK).await.unwrap();
    let responder = DiscoveryResponder::bind_addr(LOOPBACK.parse().unwrap()).unwrap();
    let config = discovery(vec![responder.local_addr().unwrap()]);
    let gate = KnownGate(Identity::generate());
    let (_state, state) = watch::channel(DiscoveryInfo {
        host_name: "LAN host".into(),
        host_os: "test OS".into(),
        port: unreachable.local_addr().unwrap().port(),
        host_key_hash: host_key_hash(gate.0.public()),
        code: Some(if lan_matches { CODE } else { CODE + 1 }),
    });
    let _responder = OwnedTask(tokio::spawn(responder.run(state)));
    let matches = airhand_link::lan::resolve_lan(&config, CODE, None, config.resolve_timeout)
        .await
        .unwrap();
    if lan_matches {
        assert_eq!(matches, vec![unreachable.local_addr().unwrap()]);
    } else {
        assert!(matches.is_empty());
    }

    let server_addr = endpoint.local_addr().unwrap().to_string();
    let (reports, mut settings) = mpsc::unbounded_channel();
    let _relay = OwnedTask(tokio::spawn(mock_relay(endpoint, gate, reports)));
    let (states, mut status) = mpsc::unbounded_channel();
    let mut svc = ControllerService::start(
        link_config(server_addr),
        Handle::current(),
        Arc::new(move |state| {
            let _ = states.send(state);
        }),
        Arc::new(|_| {}),
        Identity::generate(),
    );
    svc.set_lan_discovery(Some(config));
    timeout(DEADLINE, async {
        while !matches!(
            status.recv().await.unwrap(),
            airhand_link::ServerState::Connected
        ) {}
    })
    .await
    .expect("controller did not connect to local signaling");
    let (tx, _ui) = mpsc::unbounded_channel();
    let opts = ConnectOptions {
        settings: quality(500_000),
        ..Default::default()
    };
    let info = timeout(
        Duration::from_secs(15),
        svc.connect("482913", opts, Arc::new(Ui(tx)), Frontend::Browser),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!info.lan);
    assert_eq!(info.code, "482 913");
    assert_eq!(info.host_name, "Relay host");
    assert_eq!(info.resume, [8; 16]);
    assert_eq!(
        recv(&mut settings, "relayed initial quality").await,
        (1, 100_000)
    );
    svc.command(Command::Settings {
        sid: info.sid,
        settings: quality(500_000),
    })
    .unwrap();
    assert_eq!(
        recv(&mut settings, "relayed quality update").await,
        (1, 100_000)
    );
}

#[tokio::test]
async fn falls_back_to_signaling_when_no_lan_host_matches() {
    assert_relay_fallback(false).await;
}

#[tokio::test]
async fn falls_back_to_signaling_when_matching_lan_port_is_unreachable() {
    assert_relay_fallback(true).await;
}
