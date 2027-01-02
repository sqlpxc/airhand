use super::*;
use crate::LinkConfig;
use crate::controller::{Established, FromHost, link::establish_on};
use crate::host::{
    Admission, Gate, HostStreams, Incoming, Origin, Pairing, PairingState, PairingStore, Request,
};
use crate::secure::PairingAttempt;
use airhand_proto::framing;
use airhand_proto::handshake::SEAL_OVERHEAD;
use airhand_proto::media::{self, AudioHeader, VideoHeader};
use airhand_proto::session::{ByeReason, Codec, ControllerDatagram, ControllerMsg, HostMsg};
use airhand_proto::signal::Peer;
use tokio::sync::watch;
use tokio::time::timeout;

#[test]
fn literal_lan_destinations_only() {
    for (input, canonical) in [
        ("192.168.0.14", "192.168.0.14:4434"),
        (" 10.0.0.1:65535 ", "10.0.0.1:65535"),
        ("172.31.0.1:1", "172.31.0.1:1"),
        ("100.64.0.0", "100.64.0.0:4434"),
        ("100.101.102.103:5555", "100.101.102.103:5555"),
        ("100.127.255.255", "100.127.255.255:4434"),
        ("fdab:0::5", "[fdab::5]:4434"),
        ("[fdab::5]", "[fdab::5]:4434"),
        ("[fc00::9]:1234", "[fc00::9]:1234"),
    ] {
        assert_eq!(parse_address(input).unwrap().to_string(), canonical);
    }
    for invalid in [
        "lan",
        "123456",
        "10.0.0.1:0",
        "10.0.0.1:-1",
        "10.0.0.1:65536",
        "127.0.0.1",
        "localhost:4434",
        "169.254.169.254",
        "0.0.0.0",
        "8.8.8.8",
        "172.32.1.1",
        "100.63.255.255",
        "100.128.0.0",
        "100.64.0.1:0",
        "224.0.0.1",
        "example.com:4434",
        "[::1]:4434",
        "ff02::1",
        "fe80::1",
        "2001:db8::1",
        "[fd00::1%3]:4444",
        "[::ffff:127.0.0.1]:4434",
        "[::ffff:10.0.0.1]:4434",
        "[::ffff:100.64.0.1]:4434",
        "10.0.0.1:4434?code=123456",
        "10.0.0.1:99/path",
    ] {
        assert!(parse_address(invalid).is_err(), "{invalid}");
    }
    assert!(LinkConfig::new("lan", "", "bad", "").is_err());
    assert!(net::relay_address("lan").is_err());
}

#[test]
fn lan_setup_keeps_refusals_and_distinguishes_version_errors_from_outages() {
    assert_eq!(
        setup_error(ConnectionError::TimedOut.into(), None),
        Problem::HostUnresponsive
    );
    assert!(matches!(
        setup_error(ConnectionError::VersionMismatch.into(), None),
        Problem::Failed { .. }
    ));
    assert_eq!(
        setup_error(Problem::PairingFailed.into(), Some(ConnectionError::Reset)),
        Problem::PairingFailed
    );
}

struct Store;
impl PairingStore for Store {
    fn changed(&self, _: &PairingState) {}
}

struct Host(Identity, Pairing);
impl Gate for Host {
    fn identity(&self) -> Identity {
        self.0.clone()
    }
    fn is_known(&self, key: &PublicKey) -> bool {
        self.1.is_known(key)
    }
    fn begin_pairing(&self) -> Option<Box<dyn PairingAttempt + '_>> {
        self.1.begin()
    }
}

/// No external network or broker. Exercise real QUIC, including the same
/// pre-auth flow control, TLS binding and single-path stream reader as a LAN.
#[tokio::test]
async fn pair_reconnect_and_exchange_media_without_a_server() {
    timeout(Duration::from_secs(15), exercise_session())
        .await
        .expect("LAN session stalled");
}

/// Return the reconnected pair so a benchmark can use the identical session
/// and encrypted video path without including setup in the measurements.
async fn exercise_session() -> (HostStreams, Established) {
    let server = endpoint(
        (Ipv4Addr::LOCALHOST, 0).into(),
        Some(
            tls::Cert::generate()
                .unwrap()
                .lan_listener(transport())
                .unwrap(),
        ),
    )
    .unwrap();
    let address = server.local_addr().unwrap();
    let gate = Host(
        Identity::generate(),
        Pairing::new(
            Some(PairingState {
                code: "023456".into(),
                ..Default::default()
            }),
            Store,
        ),
    );
    let controller = Identity::generate();
    let intro = secure::controller_intro(
        "phone",
        "Android",
        Default::default(),
        true,
        Vec::new(),
        false,
    );
    let config = Arc::new(LinkConfig::lan(address.port(), "office", "Linux"));
    let (kick, _) = watch::channel(ByeReason::Kicked);
    let key = *gate.0.public();
    for (pin, pairing, expected) in [
        (None, None, Some(Problem::PairingRequired)),
        (None, Some("123456"), Some(Problem::PairingFailed)),
        (None, Some("023456"), None),
        (
            Some(*Identity::generate().public()),
            None,
            Some(Problem::HostKeyChanged),
        ),
        (None, None, Some(Problem::PairingRequired)),
        (Some(key), None, None),
    ] {
        let (dialed, request) =
            tokio::join!(dial(address, &controller, pin, pairing, &intro), async {
                listener::begin(server.accept().await.unwrap()).await
            });
        let (client, id, initiator) = dialed.unwrap();
        let (conn, binding, init) = request.unwrap();
        assert_eq!(binding.session_id(), id);
        let inc = Incoming {
            origin: Origin::Lan {
                config: config.clone(),
                binding,
            },
            session_id: id,
            conn,
            init,
            peer: Peer {
                ip: address.ip(),
                name: String::new(),
            },
            kick: kick.subscribe(),
            direct: None,
            file_limit: None,
            manager_limit: None,
        };
        let (host, control) = tokio::join!(
            HostStreams::open(&inc, 2, 2, &gate),
            establish_on(None, &client, id, initiator)
        );
        if let Some(expected) = expected {
            assert!(host.is_err());
            let err = control.err().expect("unexpected admission");
            assert_eq!(err.downcast_ref::<Problem>(), Some(&expected), "{err:#}");
            continue;
        }
        let (mut host, admitted) = host.unwrap();
        let mut control = control.unwrap();
        host.incoming.confirmation().await.unwrap();
        assert_eq!(admitted.key, *controller.public());
        assert_eq!(
            admitted.admission,
            if pairing.is_some() {
                Admission::Paired
            } else {
                Admission::Known
            }
        );
        assert_eq!(control.peer, key);
        assert_eq!(admitted.safety, control.safety);
        assert_eq!(control.host, Some(("office".into(), "Linux".into())));
        assert!(control.paths.is_lan());
        assert!(control.paths.direct().is_none() && control.paths.media().is_none());
        let mut command =
            framing::encode_with_spare(&ControllerMsg::Audio { enabled: true }, SEAL_OVERHEAD);
        control.control.1.seal_frame(&mut command).unwrap();
        control.control.0.write_all(&command).await.unwrap();
        assert!(matches!(
            host.incoming.recv().await,
            Some(Request::Audio(true))
        ));
        host.out
            .send(&HostMsg::Clipboard {
                text: "bulk".into(),
            })
            .unwrap();
        assert!(
            matches!(control.receiver.recv().await.unwrap(), FromHost::Control(HostMsg::Clipboard { text }) if text == "bulk")
        );
        control.datagrams.send(&ControllerDatagram::Ping { t: 42 });
        assert!(matches!(
            control.receiver.recv().await.unwrap(),
            FromHost::Pong { t: 42, .. }
        ));
        let h = AudioHeader {
            seq: 1,
            start: true,
            capture_us: 505,
        };
        host.audio
            .send(media::frame(&h.encode(), &[b"audio"]).into())
            .await
            .unwrap();
        assert!(
            matches!(control.receiver.recv().await.unwrap(), FromHost::Audio(p) if p.ends_with(b"audio"))
        );
        let video = VideoHeader {
            seq: 1,
            generation: 0,
            stream: 0,
            key: true,
            codec: Codec::H264,
            width: 1920,
            height: 1080,
            capture_us: 1,
            reference: None,
        };
        // Larger than the unauthenticated window; credit must be expanded.
        let payload = vec![0x35; 512 * 1024];
        host.video[0]
            .send(media::frame(&video.encode(), &[&payload]).into())
            .await
            .unwrap();
        assert!(
            matches!(control.receiver.recv().await.unwrap(), FromHost::Video { packet, direct: true, .. } if packet.ends_with(&payload))
        );
        if admitted.admission == Admission::Known {
            assert_eq!(gate.1.state().paired.len(), 1);
            return (host, control);
        }
        drop(control);
        client.close(0u32.into(), b"done");
    }
    panic!("the pinned reconnect did not complete")
}

#[tokio::test]
#[ignore = "run in release mode to measure encrypted LAN loopback latency"]
async fn lan_video_bench() {
    use std::time::Instant;
    const WARMUP: usize = 32;
    const SAMPLES: usize = 512;
    let (host, mut controller) = timeout(Duration::from_secs(15), exercise_session())
        .await
        .unwrap();
    let mut seq = 1;
    for size in [16 * 1024, 256 * 1024] {
        let payload = vec![0x73; size];
        let mut times = Vec::with_capacity(SAMPLES);
        for i in 0..WARMUP + SAMPLES {
            seq += 1;
            let video = VideoHeader {
                seq,
                generation: 0,
                stream: 0,
                key: true,
                codec: Codec::H264,
                width: 1920,
                height: 1080,
                capture_us: 1,
                reference: None,
            };
            let frame = media::frame(&video.encode(), &[&payload]).into();
            let start = Instant::now();
            host.video[0].send(frame).await.unwrap();
            let received = timeout(Duration::from_secs(3), controller.receiver.recv())
                .await
                .unwrap()
                .unwrap();
            let elapsed = start.elapsed();
            let FromHost::Video {
                packet,
                arrived,
                direct: true,
                ..
            } = received
            else {
                panic!("expected a LAN video frame");
            };
            assert_eq!(VideoHeader::decode(&packet).unwrap().seq, seq);
            controller.datagrams.send(&ControllerDatagram::Ack {
                stream: 0,
                seq,
                arrived,
            });
            if i >= WARMUP {
                times.push(elapsed);
            }
        }
        times.sort_unstable();
        println!(
            "LAN loopback, {size} B/frame, {SAMPLES} samples: p50={} us, p95={} us",
            times[SAMPLES / 2].as_micros(),
            times[SAMPLES * 95 / 100].as_micros()
        );
    }
}

#[tokio::test]
async fn an_init_is_bound_to_one_quic_connection() {
    let (first, _) = crate::tests::quic_pair().await;
    let (second, _) = crate::tests::quic_pair().await;
    let a = Binding::new(&first).unwrap();
    let b = Binding::new(&second).unwrap();
    let gate = Host(Identity::generate(), Pairing::new(None, Store));
    let intro = secure::controller_intro("phone", "", Default::default(), false, Vec::new(), false);
    let (_, init) = secure::initiate_for(
        Scope::Lan(&a),
        &Identity::generate(),
        Some(*gate.0.public()),
        None,
        &intro,
    )
    .unwrap();
    let mut out = Vec::new();
    let result = secure::respond_for(
        &init,
        &mut out,
        async { Ok(tokio::io::empty()) },
        Scope::Lan(&b),
        &gate,
        None,
    )
    .await;
    assert!(result.is_err());
    let (reply, _) = framing::split(&out, 16384).unwrap().unwrap();
    let reply: airhand_proto::handshake::HandshakeReply = framing::decode_known(reply).unwrap();
    assert_eq!(
        reply.error,
        Some(airhand_proto::handshake::HandshakeError::UnknownKey)
    );
}
