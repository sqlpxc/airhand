//! IPv4 广播发现与定向匹配。设备身份仍由 QUIC 会话中的 Noise 握手验证。

use std::collections::BTreeSet;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use airhand_proto::handshake::PublicKey;
use airhand_proto::lan::{LanAnnouncement, LanProbe, MAX_DISCOVERY_PACKET};
use airhand_proto::{DEFAULT_LAN_DISCOVERY_PORT, LAN_VERSION, minicbor};
use serde::Serialize;
use sha2::{Digest, Sha256};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;
use tokio::sync::watch;
use tokio::time::{self, Instant};
use tracing::debug;

const RETRY_AFTER: Duration = Duration::from_millis(120);
const RESOLVE_GRACE: Duration = Duration::from_millis(20);

#[derive(Debug, Clone)]
pub struct LanDiscovery {
    pub discovery_port: u16,
    pub self_host_key_hash: Option<[u8; 16]>,
    /// 指定探测目标时，使用完整的地址与端口。
    pub targets: Option<Vec<SocketAddr>>,
    pub resolve_timeout: Duration,
    pub discover_timeout: Duration,
}

impl Default for LanDiscovery {
    fn default() -> Self {
        Self {
            discovery_port: DEFAULT_LAN_DISCOVERY_PORT,
            self_host_key_hash: None,
            targets: None,
            resolve_timeout: Duration::from_millis(300),
            discover_timeout: Duration::from_millis(400),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LanPeer {
    pub addr: String,
    pub host_name: String,
    pub host_os: String,
    pub host_key_hash: String,
}

#[derive(Debug, Clone)]
pub struct DiscoveryInfo {
    pub host_name: String,
    pub host_os: String,
    pub port: u16,
    pub host_key_hash: [u8; 16],
    pub code: Option<u32>,
}

pub fn host_key_hash(key: &PublicKey) -> [u8; 16] {
    let mut hash = Sha256::new();
    hash.update(b"airhand-lan-key-v1");
    hash.update(key);
    hash.finalize()[..16].try_into().unwrap()
}

pub fn code_tag(nonce: &[u8; 16], code: u32) -> [u8; 16] {
    let mut hash = Sha256::new();
    hash.update(b"airhand-lan-code-v1");
    hash.update(nonce);
    hash.update(code.to_le_bytes());
    hash.finalize()[..16].try_into().unwrap()
}

pub struct DiscoveryResponder(UdpSocket);

impl DiscoveryResponder {
    pub fn bind() -> io::Result<Self> {
        Self::bind_addr((Ipv4Addr::UNSPECIFIED, DEFAULT_LAN_DISCOVERY_PORT).into())
    }

    pub fn bind_addr(addr: SocketAddr) -> io::Result<Self> {
        let socket = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
        socket.set_reuse_address(true)?;
        #[cfg(unix)]
        socket.set_reuse_port(true)?;
        socket.set_nonblocking(true)?;
        socket.bind(&addr.into())?;
        Ok(Self(UdpSocket::from_std(socket.into())?))
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.0.local_addr()
    }

    /// 每次应答使用当前状态。端口为 0 时暂停应答。
    pub async fn run(self, state: watch::Receiver<DiscoveryInfo>) -> io::Result<()> {
        // 多读一个字节以识别被 recv_from 截断的超限数据报。
        let mut packet = [0; MAX_DISCOVERY_PACKET + 1];
        loop {
            let (len, from) = recv_packet(&self.0, &mut packet).await?;
            let Some(probe) = decode_packet::<LanProbe>(&packet[..len]) else {
                continue;
            };
            let Some(reply) = announcement(probe, &state.borrow()) else {
                continue;
            };
            let bytes = minicbor::to_vec(reply).expect("encoding into a Vec cannot fail");
            if bytes.len() <= MAX_DISCOVERY_PACKET {
                if let Err(error) = self.0.send_to(&bytes, from).await {
                    debug!(%from, %error, "sending LAN announcement failed");
                }
            }
        }
    }
}

fn announcement(probe: LanProbe, info: &DiscoveryInfo) -> Option<LanAnnouncement> {
    let (version, nonce) = match probe {
        LanProbe::Discover { version, nonce } => (version, nonce),
        LanProbe::Resolve {
            version,
            nonce,
            code_tag: tag,
            host_key_hash: key,
        } => {
            let code_matches = tag
                .zip(info.code)
                .is_some_and(|(tag, code)| tag == code_tag(&nonce, code));
            if !code_matches && key != Some(info.host_key_hash) {
                return None;
            }
            (version, nonce)
        }
    };
    if version != LAN_VERSION || info.port == 0 {
        return None;
    }
    Some(LanAnnouncement {
        version,
        nonce,
        host_name: info.host_name.chars().take(64).collect(),
        host_os: info.host_os.chars().take(64).collect(),
        port: info.port,
        host_key_hash: info.host_key_hash,
    })
}

pub async fn discover_lan(config: &LanDiscovery, timeout: Duration) -> io::Result<Vec<LanPeer>> {
    let nonce = rand::random();
    let probe = LanProbe::Discover {
        version: LAN_VERSION,
        nonce,
    };
    let replies = exchange(config, probe, nonce, timeout, false).await?;
    let mut keys = BTreeSet::new();
    let mut peers: Vec<_> = replies
        .into_iter()
        .filter(|(_, reply)| keys.insert(reply.host_key_hash))
        .map(|(addr, reply)| LanPeer {
            addr: addr.to_string(),
            host_name: reply.host_name,
            host_os: reply.host_os,
            host_key_hash: crate::secure::hex(&reply.host_key_hash),
        })
        .collect();
    peers.sort_by(|a, b| (&a.host_name, &a.addr).cmp(&(&b.host_name, &b.addr)));
    Ok(peers)
}

pub async fn resolve_lan(
    config: &LanDiscovery,
    code: u32,
    host_key: Option<&PublicKey>,
    timeout: Duration,
) -> io::Result<Vec<SocketAddr>> {
    let nonce = rand::random();
    let probe = LanProbe::Resolve {
        version: LAN_VERSION,
        nonce,
        code_tag: Some(code_tag(&nonce, code)),
        host_key_hash: host_key.map(host_key_hash),
    };
    let replies = exchange(config, probe, nonce, timeout, true).await?;
    let mut addrs = BTreeSet::new();
    Ok(replies
        .into_iter()
        .map(|(addr, _)| addr)
        .filter(|addr| addrs.insert(*addr))
        .collect())
}

fn targets(config: &LanDiscovery) -> BTreeSet<SocketAddr> {
    if let Some(targets) = &config.targets {
        return targets.iter().copied().collect();
    }
    let mut ips = BTreeSet::from([Ipv4Addr::BROADCAST]);
    match if_addrs::get_if_addrs() {
        Ok(interfaces) => {
            for iface in interfaces
                .into_iter()
                .filter(|i| i.is_oper_up() && !i.is_loopback())
            {
                if let if_addrs::IfAddr::V4(addr) = iface.addr {
                    ips.extend(addr.broadcast);
                }
            }
        }
        Err(error) => debug!(%error, "enumerating LAN discovery interfaces failed"),
    }
    ips.into_iter()
        .map(|ip| (ip, config.discovery_port).into())
        .collect()
}

async fn send_probe(socket: &UdpSocket, bytes: &[u8], targets: &BTreeSet<SocketAddr>) {
    for addr in targets {
        if let Err(error) = socket.send_to(bytes, addr).await {
            debug!(%addr, %error, "sending LAN probe failed");
        }
    }
}

fn decode_packet<'a, T: minicbor::Decode<'a, ()>>(packet: &'a [u8]) -> Option<T> {
    if packet.len() > MAX_DISCOVERY_PACKET {
        return None;
    }
    let mut decoder = minicbor::Decoder::new(packet);
    let message = decoder.decode().ok()?;
    (decoder.position() == packet.len()).then_some(message)
}

async fn recv_packet(socket: &UdpSocket, packet: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
    loop {
        match socket.recv_from(packet).await {
            // Winsock returns WSAEMSGSIZE instead of the truncated datagram.
            Err(error) if cfg!(windows) && error.raw_os_error() == Some(10040) => continue,
            result => return result,
        }
    }
}

async fn exchange(
    config: &LanDiscovery,
    probe: LanProbe,
    nonce: [u8; 16],
    timeout: Duration,
    resolve: bool,
) -> io::Result<Vec<(SocketAddr, LanAnnouncement)>> {
    let targets = targets(config);
    if targets.is_empty() {
        return Ok(Vec::new());
    }
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    socket.set_broadcast(true)?;
    let bytes = minicbor::to_vec(probe).expect("encoding into a Vec cannot fail");
    let start = Instant::now();
    let mut deadline = start + timeout;
    let mut retry = true;
    let mut replies = Vec::new();
    let mut seen = BTreeSet::new();
    let mut packet = [0; MAX_DISCOVERY_PACKET + 1];
    send_probe(&socket, &bytes, &targets).await;
    loop {
        let (len, from) = tokio::select! {
            biased;
            _ = time::sleep_until(deadline) => break,
            _ = time::sleep_until(start + RETRY_AFTER), if retry => {
                retry = false;
                send_probe(&socket, &bytes, &targets).await;
                continue;
            }
            result = recv_packet(&socket, &mut packet) => result?,
        };
        let Some(reply) = decode_packet::<LanAnnouncement>(&packet[..len]) else {
            continue;
        };
        if reply.version != LAN_VERSION
            || reply.nonce != nonce
            || reply.port == 0
            || config.self_host_key_hash == Some(reply.host_key_hash)
        {
            continue;
        }
        let addr = SocketAddr::new(from.ip().to_canonical(), reply.port);
        if resolve && replies.is_empty() {
            deadline = deadline.min(Instant::now() + RESOLVE_GRACE);
            retry = false;
        }
        if seen.insert((addr, reply.host_key_hash)) {
            replies.push((addr, reply));
        }
    }
    Ok(replies)
}
