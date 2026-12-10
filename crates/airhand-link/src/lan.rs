//! 不经信令服务器的局域网 QUIC 连接和引导消息。

mod discovery;

pub use discovery::{
    DiscoveryInfo, DiscoveryResponder, LanDiscovery, LanPeer, code_tag, discover_lan,
    host_key_hash, resolve_lan,
};

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::time::Duration;

use airhand_proto::handshake::MAX_MSG;
use airhand_proto::lan::{LanConnect, LanReply};
use airhand_proto::{DEFAULT_LAN_PORT, LAN_VERSION, MAX_SIGNAL_MSG};
use anyhow::{Context, Result, anyhow, ensure};
use quinn::{Connection, Endpoint, EndpointConfig, ServerConfig, TokioRuntime, VarInt};

use crate::direct::{self, tls};
use crate::wire::{read_msg, write_msg};

pub(crate) const BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(5);
/// CBOR 的 map、版本与字节串长度前缀。
pub(crate) const MAX_CONNECT: usize = MAX_MSG + 16;

/// 接受 IP 或 IP 与端口。IPv6 地址带端口时使用方括号。
pub fn parse_lan_addr(input: &str) -> Result<SocketAddr> {
    let input = input.trim();
    if let Ok(addr) = input.parse::<SocketAddr>() {
        ensure!(addr.port() != 0, "the LAN destination port must be nonzero");
        return Ok(addr);
    }
    let ip = if let Some(ip) = input.strip_prefix('[').and_then(|ip| ip.strip_suffix(']')) {
        ip.parse::<Ipv6Addr>().map(IpAddr::V6)
    } else {
        input.parse::<IpAddr>()
    }
    .context("expected an IP address, optionally with a port")?;
    Ok(SocketAddr::new(ip, DEFAULT_LAN_PORT))
}

/// 活动网卡上可供对端输入的地址。IPv4 优先，同地址族按网卡名称、地址排序。
pub fn local_addrs(port: u16) -> Result<Vec<SocketAddr>> {
    let mut addresses = Vec::new();
    for iface in if_addrs::get_if_addrs()?
        .into_iter()
        .filter(|i| i.is_oper_up())
    {
        let ip = iface.ip().to_canonical();
        if !direct::usable_ip(ip)
            || ip.is_loopback()
            || matches!(ip, IpAddr::V4(ip) if ip.is_link_local())
        {
            continue;
        }
        addresses.push((ip.is_ipv6(), iface.name, SocketAddr::new(ip, port)));
    }
    addresses.sort_unstable();
    let mut seen = BTreeSet::new();
    Ok(addresses
        .into_iter()
        .map(|(_, _, addr)| addr)
        .filter(|addr| seen.insert(*addr))
        .collect())
}

/// 绑定地址后可立即查询实际端口，再把监听器交给 [`crate::host::run_lan`]。
pub struct Listener(pub(crate) Endpoint);

impl Listener {
    /// 尝试双栈 `[::]:port`，失败时用 IPv4。`0` 由系统选择端口。
    pub fn bind(port: u16) -> Result<Self> {
        let socket = crate::udp::bind((Ipv6Addr::UNSPECIFIED, port).into(), true)
            .or_else(|_| crate::udp::bind((Ipv4Addr::UNSPECIFIED, port).into(), false))?;
        Self::from_socket(socket)
    }

    /// 绑定指定地址，例如只监听回环接口。
    pub fn bind_addr(addr: SocketAddr) -> Result<Self> {
        Self::from_socket(crate::udp::bind(addr, false)?)
    }

    fn from_socket(socket: UdpSocket) -> Result<Self> {
        let config = tls::lan_server_config(&tls::Cert::generate()?)?;
        Ok(Self(endpoint(socket, Some(config))?))
    }

    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.0.local_addr()
    }
}

fn endpoint(socket: UdpSocket, server: Option<ServerConfig>) -> Result<Endpoint> {
    Ok(Endpoint::new(
        EndpointConfig::default(),
        server,
        socket,
        Arc::new(TokioRuntime),
    )?)
}

/// 持有独占连接与本端 endpoint。出错、取消、会话结束时都关闭连接。
pub(crate) struct Client {
    pub conn: Connection,
    _endpoint: Endpoint,
}

impl Drop for Client {
    fn drop(&mut self) {
        close(&self.conn);
    }
}

pub(crate) fn close(conn: &Connection) {
    conn.close(VarInt::from_u32(0), b"LAN session ended");
}

pub(crate) async fn connect(addr: SocketAddr, init: Vec<u8>) -> Result<(Client, LanReply)> {
    ensure!(init.len() <= MAX_MSG, "LAN handshake init is too large");
    let local = if addr.is_ipv4() {
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))
    } else {
        SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))
    };
    let endpoint = endpoint(crate::udp::bind(local, false)?, None)?;
    let conn = endpoint
        .connect_with(tls::lan_client_config()?, addr, tls::SERVER_NAME)?
        .await?;
    let client = Client {
        conn,
        _endpoint: endpoint,
    };
    let (mut send, mut recv) = client.conn.open_bi().await?;
    write_msg(
        &mut send,
        &LanConnect {
            version: LAN_VERSION,
            init,
        },
    )
    .await?;
    send.finish()?;
    let reply = read_msg(&mut recv, MAX_SIGNAL_MSG, &mut Vec::new())
        .await?
        .ok_or_else(|| anyhow!("LAN host closed the bootstrap stream without replying"))?;
    Ok((client, reply))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ip_literals_and_optional_ports() {
        for (input, expected) in [
            (" 192.168.1.10 ", "192.168.1.10:4434"),
            ("192.168.1.10:5555", "192.168.1.10:5555"),
            ("fd00::42", "[fd00::42]:4434"),
            ("[fd00::42]", "[fd00::42]:4434"),
            ("[fd00::42]:5555", "[fd00::42]:5555"),
        ] {
            assert_eq!(parse_lan_addr(input).unwrap(), expected.parse().unwrap());
        }
        for input in [
            "",
            "example.org",
            "127.0.0.1:0",
            "[127.0.0.1]",
            "[::1]:99999",
        ] {
            assert!(parse_lan_addr(input).is_err(), "{input}");
        }
    }
}
