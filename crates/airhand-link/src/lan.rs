//! Brokerless QUIC. A fresh TLS connection is one session, not a mini broker.
//! The first client uni stream is a single, FIN-delimited Noise init; the
//! host replies on the normal control lane. No address exchange, probes,
//! registration or extra preflight round trip. Both peers derive the wire
//! session number and a separate Noise channel binding from the TLS exporter.

mod listener;
pub use listener::can_listen_on;
pub(crate) use listener::listen;

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use airhand_proto::handshake::{ControllerIntro, PublicKey};
use anyhow::{Context, Result, ensure};
use quinn::{Connection, ConnectionError, Endpoint, ServerConfig, TransportConfig, VarInt};

use crate::direct::tls;
use crate::secure::{self, Identity, Initiator, Scope};
use crate::{Problem, net, udp};

pub const NAMESPACE: &str = "lan";
pub const DEFAULT_PORT: u16 = 4434;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// RFC 6598 shared address space (100.64.0.0/10). Used by mesh VPNs and
/// carriers alike; an address in this range says nothing about peer identity.
pub fn is_cgnat(ip: Ipv4Addr) -> bool {
    matches!(ip.octets(), [100, 64..=127, ..])
}

fn allowed_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_private() || is_cgnat(ip),
        IpAddr::V6(ip) => ip.is_unique_local(),
    }
}

/// Shared controller, profile and Web allow-list parser. Never resolve names,
/// infer a port from the last hextet, or accept mapped/zone-qualified IPs.
pub fn parse_address(text: &str) -> Result<SocketAddr> {
    let text = text.trim();
    ensure!(
        text.len() <= 64 && !text.contains('%'),
        "invalid LAN address"
    );
    let address = if let Ok(addr) = text.parse::<SocketAddr>() {
        addr
    } else {
        let ip = if let Some(ip) = text.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            IpAddr::V6(ip.parse().context("invalid IPv6 address")?)
        } else {
            text.parse::<IpAddr>()
                .context("expected an IP address or IP:port")?
        };
        SocketAddr::new(ip, DEFAULT_PORT)
    };
    ensure!(
        allowed_ip(address.ip()) && address.port() != 0,
        "expected a private IPv4, CGNAT IPv4 or IPv6 ULA address with a nonzero UDP port"
    );
    Ok(address)
}

/// Kept out of the wire format, logs, device profiles and QR codes.
pub struct Binding([u8; 40]);

impl Binding {
    fn new(conn: &Connection) -> Result<Self> {
        let mut bytes = [0; 40];
        conn.export_keying_material(&mut bytes, b"EXPORTER-airhand-lan", airhand_proto::LAN_ALPN)
            .map_err(|_| anyhow::anyhow!("LAN channel binding unavailable"))?;
        Ok(Self(bytes))
    }

    pub(crate) fn channel(&self) -> &[u8] {
        &self.0[8..]
    }

    fn session_id(&self) -> u64 {
        u64::from_le_bytes(self.0[..8].try_into().unwrap())
    }
}

fn transport() -> TransportConfig {
    let mut t = net::transport_config();
    // No bidi signaling stream. Bound receive credit before authentication,
    // then open the full media window. BBR, stream priorities and datagrams
    // use the same tuned transport as the native remote desktop.
    t.initial_rtt(Duration::from_millis(20))
        .max_concurrent_uni_streams(VarInt::from_u32(4))
        .receive_window(VarInt::from_u32(256 * 1024));
    t
}

pub(crate) fn admitted(conn: &Connection) {
    conn.set_receive_window(VarInt::from_u32(64 * 1024 * 1024));
    conn.set_max_concurrent_uni_streams(VarInt::from_u32(320));
}

fn endpoint(bind: SocketAddr, server: Option<ServerConfig>) -> Result<Endpoint> {
    let socket = udp::bind(bind, false)?;
    Ok(Endpoint::new(
        Default::default(),
        server,
        socket,
        Arc::new(quinn::TokioRuntime),
    )?)
}

pub(crate) async fn dial(
    address: SocketAddr,
    me: &Identity,
    host_key: Option<PublicKey>,
    pairing: Option<&str>,
    intro: &ControllerIntro,
) -> Result<(Connection, u64, Initiator), Problem> {
    let connect = async {
        let local: SocketAddr = if address.is_ipv4() {
            (Ipv4Addr::UNSPECIFIED, 0).into()
        } else {
            (Ipv6Addr::UNSPECIFIED, 0).into()
        };
        let client = endpoint(local, None)?;
        let tls = net::lan_client_config(transport())?;
        let conn = client.connect_with(tls, address, tls::SERVER_NAME)?.await?;
        let binding = Binding::new(&conn)?;
        let (initiator, init) =
            secure::initiate_for(Scope::Lan(&binding), me, host_key, pairing, intro)?;
        let mut stream = conn.open_uni().await?;
        stream.write_all(&init).await?;
        stream.finish()?;
        anyhow::Ok((conn, binding.session_id(), initiator))
    };
    tokio::time::timeout(CONNECT_TIMEOUT, connect)
        .await
        .map_err(|_| Problem::HostUnresponsive)?
        .map_err(|error| setup_error(error, None))
}

/// Preserve typed authentication refusals even when the peer closes
/// immediately. Do not reconnect forever to an incompatible QUIC/TLS peer.
pub(crate) fn setup_error(error: anyhow::Error, closed: Option<ConnectionError>) -> Problem {
    let cause = error
        .chain()
        .find_map(|e| e.downcast_ref::<ConnectionError>())
        .or(closed.as_ref());
    let retryable = match cause {
        Some(
            ConnectionError::TimedOut
            | ConnectionError::Reset
            | ConnectionError::LocallyClosed
            | ConnectionError::ApplicationClosed(_),
        ) => true,
        Some(_) => false,
        None => {
            error.is::<tokio::time::error::Elapsed>()
                || error.chain().any(|e| e.is::<std::io::Error>())
        }
    };
    Problem::from_error(error, |detail| {
        if retryable {
            tracing::debug!(%detail, "LAN connection failed");
            Problem::HostUnresponsive
        } else {
            Problem::failed(detail)
        }
    })
}

#[cfg(test)]
mod tests;
