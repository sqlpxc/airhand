//! RFC 5389 STUN Binding 客户端和 NAT 行为分析。
//!
//! 不只依赖中转服务器看到的一个地址，而是从每个
//! 本地 UDP socket 向多个 STUN 服务器发 Binding 请求，收集多组映射：
//!
//! * 同一映射 → Cone（端点无关）；
//! * 端口随目的地线性变化 → LinearSymmetric（可做端口预测）；
//! * IP 或端口不可预测 → RandomSymmetric（含多出口 NAT，需要 peer-reflexive + 随机探测）；
//! * 所有探测都失败 → Blocked（UDP 出站被防火墙阻断）。
//!
//! STUN 响应由 [`super::socket::PunchSocket`] 在收到非 QUIC 包时截获，按事务 ID
//! 交给这里等待的探测任务；QUIC 数据仍然原样交给 quinn。

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::{Duration, Instant};

use airhand_proto::session::NatType;
use tracing::debug;

const MAGIC_COOKIE: u32 = 0x2112_A442;
const BINDING_REQUEST: u16 = 0x0001;
const BINDING_SUCCESS: u16 = 0x0101;
const BINDING_ERROR: u16 = 0x0111;
const ATTR_MAPPED_ADDRESS: u16 = 0x0001;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;

/// 默认 STUN 服务器：覆盖国内不同运营商线路和海外线路，方便识别 endpoint-dependent NAT。
/// 可以通过 `AIRHAND_STUN_SERVERS` 覆盖（逗号分隔 `host:port`，设为 `off` 关闭）。
pub(crate) const DEFAULT_STUN_SERVERS: &[&str] = &[
    "stun.miwifi.com:3478",
    "stun.chat.bilibili.com:3478",
    "stun.cloudflare.com:3478",
    "stun.nextcloud.com:443",
    "stun.epygi.com:3478",
];

const DEFAULT_TIMEOUT: Duration = Duration::from_millis(1200);
const MAX_RESOLVED_SERVERS: usize = 12;
const MAX_STUN_SERVERS: usize = 16;
const MAX_FIREWALL_TARGETS: usize = 8;
/// 防火墙探测目标（国内公共 DNS 的 UDP/53）：只要有一个回包，说明 UDP 出站没被完全阻断。
const DEFAULT_FIREWALL_TARGETS: &[&str] = &["119.29.29.29:53", "223.5.5.5:53"];
const DEFAULT_FIREWALL_TIMEOUT: Duration = Duration::from_millis(800);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StunServer {
    pub host: String,
    pub port: u16,
}

impl StunServer {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        if value.is_empty() {
            return None;
        }
        if let Ok(addr) = value.parse::<SocketAddr>() {
            return Some(Self {
                host: addr.ip().to_string(),
                port: addr.port(),
            });
        }
        let (host, port) = value.rsplit_once(':')?;
        let port = port.parse().ok()?;
        if host.is_empty() || port == 0 {
            return None;
        }
        Some(Self {
            host: host.trim_matches(['[', ']']).to_string(),
            port,
        })
    }
}

#[derive(Debug, Clone)]
pub(crate) struct StunConfig {
    pub servers: Vec<StunServer>,
    pub timeout: Duration,
    pub firewall_targets: Vec<SocketAddr>,
    pub firewall_timeout: Duration,
}

impl Default for StunConfig {
    fn default() -> Self {
        Self {
            servers: DEFAULT_STUN_SERVERS
                .iter()
                .filter_map(|s| StunServer::parse(s))
                .collect(),
            timeout: DEFAULT_TIMEOUT,
            firewall_targets: DEFAULT_FIREWALL_TARGETS
                .iter()
                .filter_map(|s| s.parse().ok())
                .collect(),
            firewall_timeout: DEFAULT_FIREWALL_TIMEOUT,
        }
    }
}

impl StunConfig {
    pub(crate) fn from_env() -> Self {
        let mut cfg = Self::default();
        if let Ok(value) = std::env::var("AIRHAND_STUN_SERVERS") {
            let value = value.trim();
            if value.eq_ignore_ascii_case("off") || value.eq_ignore_ascii_case("none") {
                cfg.servers.clear();
            } else if !value.is_empty() {
                cfg.servers = value
                    .split(',')
                    .filter_map(StunServer::parse)
                    .take(MAX_STUN_SERVERS)
                    .collect();
            }
        }
        if let Ok(value) = std::env::var("AIRHAND_STUN_TIMEOUT_MS")
            && let Ok(ms) = value.trim().parse::<u64>()
        {
            cfg.timeout = Duration::from_millis(ms.clamp(100, 5000));
        }
        if let Ok(value) = std::env::var("AIRHAND_FIREWALL_PROBES") {
            let value = value.trim();
            if value.eq_ignore_ascii_case("off") || value.eq_ignore_ascii_case("none") {
                cfg.firewall_targets.clear();
            } else if !value.is_empty() {
                cfg.firewall_targets = value
                    .split(',')
                    .filter_map(|s| s.trim().parse().ok())
                    .take(MAX_FIREWALL_TARGETS)
                    .collect();
            }
        }
        if let Ok(value) = std::env::var("AIRHAND_FIREWALL_TIMEOUT_MS")
            && let Ok(ms) = value.trim().parse::<u64>()
        {
            cfg.firewall_timeout = Duration::from_millis(ms.clamp(100, 5000));
        }
        cfg
    }

    /// 解析所有 STUN 服务器；同名/同地址去重，最多保留几个。
    pub(crate) async fn resolve(&self) -> Vec<SocketAddr> {
        if self.servers.is_empty() {
            return Vec::new();
        }
        let mut tasks = Vec::new();
        for server in &self.servers {
            let host = server.host.clone();
            let port = server.port;
            tasks.push(tokio::spawn(async move {
                let mut out = Vec::new();
                match tokio::time::timeout(
                    Duration::from_millis(800),
                    tokio::net::lookup_host((host.as_str(), port)),
                )
                .await
                {
                    Ok(Ok(addrs)) => {
                        for addr in addrs.take(2) {
                            let addr = super::canonical(addr);
                            if addr.port() != 0
                                && super::usable_ip(addr.ip())
                                && !out.contains(&addr)
                            {
                                out.push(addr);
                            }
                        }
                    }
                    Ok(Err(e)) => debug!(%host, port, "can't resolve STUN server: {e}"),
                    Err(_) => debug!(%host, port, "STUN server DNS lookup timed out"),
                }
                out
            }));
        }
        let mut out = Vec::new();
        for task in tasks {
            if let Ok(addrs) = task.await {
                for addr in addrs {
                    if out.len() >= MAX_RESOLVED_SERVERS {
                        return out;
                    }
                    if !out.contains(&addr) {
                        out.push(addr);
                    }
                }
            }
        }
        out
    }
}

/// 一次 STUN 探测的结果：本端 socket、STUN 服务器、看到的公网映射和 RTT。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StunObservation {
    pub socket: u8,
    pub local: SocketAddr,
    pub server: SocketAddr,
    pub mapped: SocketAddr,
    pub rtt_ms: u32,
}

pub(crate) fn binding_request(transaction: [u8; 12]) -> [u8; 20] {
    let mut out = [0u8; 20];
    out[0..2].copy_from_slice(&BINDING_REQUEST.to_be_bytes());
    // length = 0
    out[4..8].copy_from_slice(&MAGIC_COOKIE.to_be_bytes());
    out[8..20].copy_from_slice(&transaction);
    out
}

/// 判断一个 UDP 包是不是 STUN Binding 响应；是的话返回事务 ID 和映射地址。
pub(crate) fn parse_response(packet: &[u8]) -> Option<([u8; 12], SocketAddr)> {
    if packet.len() < 20 {
        return None;
    }
    let typ = u16::from_be_bytes([packet[0], packet[1]]);
    if typ != BINDING_SUCCESS && typ != BINDING_ERROR {
        return None;
    }
    let body_len = u16::from_be_bytes([packet[2], packet[3]]) as usize;
    if packet.len() < 20 + body_len {
        return None;
    }
    if u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]) != MAGIC_COOKIE {
        return None;
    }
    let mut transaction = [0u8; 12];
    transaction.copy_from_slice(&packet[8..20]);

    let mut mapped = None;
    let mut xor_mapped = None;
    let end = 20 + body_len;
    let mut pos = 20;
    while pos + 4 <= end {
        let attr = u16::from_be_bytes([packet[pos], packet[pos + 1]]);
        let len = u16::from_be_bytes([packet[pos + 2], packet[pos + 3]]) as usize;
        let value_start = pos + 4;
        let value_end = value_start.checked_add(len)?;
        if value_end > end {
            return None;
        }
        let value = &packet[value_start..value_end];
        match attr {
            ATTR_XOR_MAPPED_ADDRESS => xor_mapped = parse_xor_mapped(value, &transaction),
            ATTR_MAPPED_ADDRESS => mapped = parse_mapped(value),
            _ => {}
        }
        pos = value_start + ((len + 3) & !3);
    }
    xor_mapped.or(mapped).map(|addr| (transaction, addr))
}

fn parse_mapped(value: &[u8]) -> Option<SocketAddr> {
    if value.len() < 8 {
        return None;
    }
    let port = u16::from_be_bytes([value[2], value[3]]);
    match value[1] {
        0x01 => {
            let ip = Ipv4Addr::new(value[4], value[5], value[6], value[7]);
            Some(SocketAddr::new(IpAddr::V4(ip), port))
        }
        0x02 => {
            if value.len() < 20 {
                return None;
            }
            let mut bytes = [0u8; 16];
            bytes.copy_from_slice(&value[4..20]);
            Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(bytes)), port))
        }
        _ => None,
    }
}

fn parse_xor_mapped(value: &[u8], transaction: &[u8; 12]) -> Option<SocketAddr> {
    if value.len() < 8 {
        return None;
    }
    let port = u16::from_be_bytes([value[2], value[3]]) ^ 0x2112;
    match value[1] {
        0x01 => {
            let magic = MAGIC_COOKIE.to_be_bytes();
            let ip = Ipv4Addr::new(
                value[4] ^ magic[0],
                value[5] ^ magic[1],
                value[6] ^ magic[2],
                value[7] ^ magic[3],
            );
            Some(SocketAddr::new(IpAddr::V4(ip), port))
        }
        0x02 => {
            if value.len() < 20 {
                return None;
            }
            let mut key = [0u8; 16];
            key[0..4].copy_from_slice(&MAGIC_COOKIE.to_be_bytes());
            key[4..16].copy_from_slice(transaction);
            let mut bytes = [0u8; 16];
            for i in 0..16 {
                bytes[i] = value[4 + i] ^ key[i];
            }
            Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(bytes)), port))
        }
        _ => None,
    }
}

/// 根据同一本地 socket 对多个目的地的 STUN 结果分类 NAT。
///
/// IPv4 和 IPv6 的映射是两套独立的 NAT 行为，必须分开分类后再汇总；否则双栈 socket
/// 同时拿到 IPv4/IPv6 映射时会被误判成“多出口随机对称 NAT”。
#[cfg(test)]
pub(crate) fn classify_nat(observations: &[StunObservation], local: SocketAddr) -> NatType {
    let mut v4 = Vec::new();
    let mut v6 = Vec::new();
    for &obs in observations {
        if obs.mapped.is_ipv4() {
            v4.push(obs);
        } else {
            v6.push(obs);
        }
    }
    let mut types = Vec::new();
    if let Some(nat) = classify_family(&v4, local) {
        types.push(nat);
    }
    if let Some(nat) = classify_family(&v6, local) {
        types.push(nat);
    }
    overall_nat(&types)
}

/// 按“网卡 + 地址族”分组后的 NAT 分类。
///
/// 同一块网卡上可能有多个本地端口（主 socket + 额外端口）：不同本地端口的映射端口
/// 天然不同，不能混在一起比较。先按本地端口分别分类，再在组内合并各端口的结论；
/// 单个端口观测不足（`Unclassified`）不会盖掉同组其它端口的明确结论。
pub(crate) fn classify_group(observations: &[StunObservation], family: u8) -> NatType {
    let want_v4 = family == 1;
    let mut by_local: BTreeMap<(u8, SocketAddr), Vec<&StunObservation>> = BTreeMap::new();
    for o in observations {
        if o.mapped.is_ipv4() != want_v4 {
            continue;
        }
        by_local
            .entry((o.socket, super::canonical(o.local)))
            .or_default()
            .push(o);
    }
    if by_local.is_empty() {
        return NatType::Unclassified;
    }
    let types: Vec<NatType> = by_local
        .values()
        .map(|obs| classify_local(obs))
        .collect();
    let definitive: Vec<NatType> = types
        .iter()
        .copied()
        .filter(|t| *t != NatType::Unclassified)
        .collect();
    if definitive.is_empty() {
        NatType::Unclassified
    } else {
        overall_nat(&definitive)
    }
}

/// 对同一个本地端口（socket）的 STUN 观测分类。
fn classify_local(obs: &[&StunObservation]) -> NatType {
    if obs.is_empty() {
        return NatType::Unclassified;
    }
    let local = super::canonical(obs[0].local);
    let mut mapped: Vec<SocketAddr> = Vec::new();
    for o in obs {
        let m = super::canonical(o.mapped);
        if !mapped.contains(&m) {
            mapped.push(m);
        }
    }
    if mapped.iter().all(|m| *m == local) {
        return NatType::Open;
    }
    if obs.len() == 1 {
        return NatType::Unclassified;
    }
    if mapped.len() == 1 {
        return NatType::Cone;
    }
    let ips: BTreeSet<IpAddr> = mapped.iter().map(|a| a.ip()).collect();
    if ips.len() > 1 {
        return NatType::RandomSymmetric;
    }
    let mut pairs: Vec<(u16, u16)> = obs
        .iter()
        .map(|o| (o.server.port(), o.mapped.port()))
        .collect();
    pairs.sort_unstable();
    pairs.dedup();
    if pairs.len() >= 2 {
        let deltas: Vec<i32> = pairs
            .iter()
            .map(|(server, mapped)| *mapped as i32 - *server as i32)
            .collect();
        if deltas.windows(2).all(|w| w[0] == w[1]) {
            return NatType::LinearSymmetric;
        }
        let steps: Vec<i32> = pairs
            .windows(2)
            .map(|w| w[1].1 as i32 - w[0].1 as i32)
            .collect();
        if let Some(&step) = steps.first()
            && step != 0
            && step.abs() <= 64
            && steps.iter().all(|d| *d == step)
        {
            return NatType::LinearSymmetric;
        }
        if steps.iter().all(|d| d.abs() == 1) {
            return NatType::LinearSymmetric;
        }
    }
    NatType::RandomSymmetric
}

#[cfg(test)]
fn classify_family(observations: &[StunObservation], local: SocketAddr) -> Option<NatType> {
    if observations.is_empty() {
        return None;
    }
    let family_is_v4 = observations[0].mapped.is_ipv4();
    let mut mapped: Vec<SocketAddr> = Vec::new();
    for obs in observations {
        if obs.mapped.is_ipv4() != family_is_v4 {
            continue;
        }
        if !mapped.contains(&obs.mapped) {
            mapped.push(obs.mapped);
        }
    }
    if mapped.is_empty() {
        return None;
    }
    if local.is_ipv4() == family_is_v4 && mapped.iter().all(|a| *a == local) {
        return Some(NatType::Open);
    }
    if observations.len() == 1 {
        return Some(NatType::Unclassified);
    }
    if mapped.len() == 1 {
        return Some(NatType::Cone);
    }

    let ips: BTreeSet<IpAddr> = mapped.iter().map(|a| a.ip()).collect();
    if ips.len() > 1 {
        // 同一个本地端口被 NAT 映射到多个公网 IP：这是 endpoint-dependent/multi-egress，
        // 端口预测不可靠，按随机对称 NAT 处理。
        return Some(NatType::RandomSymmetric);
    }

    // 公网 IP 相同但端口不同：检查是否是线性/可预测分配。
    let mut pairs: Vec<(u16, u16)> = observations
        .iter()
        .map(|o| (o.server.port(), o.mapped.port()))
        .collect();
    pairs.sort_unstable();
    pairs.dedup();
    if pairs.len() >= 2 {
        let deltas: Vec<i32> = pairs
            .iter()
            .map(|(server, mapped)| *mapped as i32 - *server as i32)
            .collect();
        if deltas.windows(2).all(|w| w[0] == w[1]) {
            return Some(NatType::LinearSymmetric);
        }
        let steps: Vec<i32> = pairs
            .windows(2)
            .map(|w| w[1].1 as i32 - w[0].1 as i32)
            .collect();
        if let Some(&step) = steps.first()
            && step != 0
            && step.abs() <= 64
            && steps.iter().all(|d| *d == step)
        {
            return Some(NatType::LinearSymmetric);
        }
        if steps.iter().all(|d| d.abs() == 1) {
            return Some(NatType::LinearSymmetric);
        }
    }
    Some(NatType::RandomSymmetric)
}

fn nat_severity(t: NatType) -> u8 {
    match t {
        NatType::Open => 0,
        NatType::Cone => 1,
        NatType::Unclassified => 2,
        NatType::LinearSymmetric => 3,
        NatType::RandomSymmetric => 4,
        NatType::Blocked => 5,
        _ => 2,
    }
}

/// 汇总多个 socket/地址族的 NAT 类型。
///
/// 取“最保守的可打洞分类”：只要有一个出口是对称 NAT，就按对称 NAT 处理，让对端做端口
/// 预测/随机探测；`Unclassified` 只在一组里没有更明确类型时保留；某一块网卡 UDP 被阻断
/// 不会覆盖其它可用网卡的结论。
pub(crate) fn overall_nat(types: &[NatType]) -> NatType {
    if types.is_empty() {
        return NatType::Unclassified;
    }
    let non_blocked: Vec<NatType> = types
        .iter()
        .copied()
        .filter(|t| *t != NatType::Blocked)
        .collect();
    let considered = if non_blocked.is_empty() {
        types
    } else {
        &non_blocked[..]
    };
    considered
        .iter()
        .copied()
        .max_by_key(|t| nat_severity(*t))
        .unwrap_or(NatType::Unclassified)
}

/// STUN 事务的 RAII 清理：probe future 被取消时也要从 socket 的等待表里删掉。
struct StunGuard<'a> {
    punch: &'a super::socket::Punch,
    transaction: [u8; 12],
}

impl Drop for StunGuard<'_> {
    fn drop(&mut self) {
        self.punch.unregister_stun(self.transaction);
    }
}

/// 一次 STUN 探测：注册事务、发送 Binding 请求、等待响应。
pub(crate) async fn probe(
    punch: &super::socket::Punch,
    socket_index: u8,
    server: SocketAddr,
    timeout: Duration,
) -> Option<StunObservation> {
    let transaction: [u8; 12] = rand::random();
    let request = binding_request(transaction);
    let rx = punch.register_stun(transaction);
    let _guard = StunGuard { punch, transaction };
    let started = Instant::now();
    punch.send_raw(server, &request);
    let mapped = match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(mapped)) => mapped,
        _ => return None,
    };
    let local = punch.local_addr().ok()?;
    Some(StunObservation {
        socket: socket_index,
        local,
        server,
        mapped,
        rtt_ms: started.elapsed().as_millis().min(u32::MAX as u128) as u32,
    })
}

/// 向几个公共 DNS 服务器发最小 UDP DNS 查询，判断 UDP 出站是否被防火墙完全阻断。
/// 返回 true：至少一个目标有响应（或没有配置探测目标）；false：全部超时。
pub(crate) async fn firewall_probe(targets: &[SocketAddr], timeout: Duration) -> bool {
    firewall_probe_from(&[], targets, timeout).await
}

/// 从每个本地网卡地址（以及默认路由）向同地址族的探测目标发 UDP DNS 查询。
/// 这样某一块 VPN/网卡被阻断时，不会把整个机器的 UDP 出站误判为不可用。
pub(crate) async fn firewall_probe_from(
    local_ips: &[IpAddr],
    targets: &[SocketAddr],
    timeout: Duration,
) -> bool {
    if targets.is_empty() {
        return true;
    }
    let mut tasks = Vec::new();
    for &target in targets {
        if local_ips.is_empty() {
            tasks.push(tokio::spawn(async move {
                probe_dns(target, None, timeout).await
            }));
            continue;
        }
        for &ip in local_ips {
            if ip.is_ipv4() != target.is_ipv4() {
                continue;
            }
            tasks.push(tokio::spawn(async move {
                probe_dns(target, Some(ip), timeout).await
            }));
        }
    }
    if tasks.is_empty() {
        // 没有与探测目标同族的本地地址：退回到默认路由探测。
        for &target in targets {
            tasks.push(tokio::spawn(async move {
                probe_dns(target, None, timeout).await
            }));
        }
    }
    for task in tasks {
        if matches!(task.await, Ok(true)) {
            return true;
        }
    }
    false
}

async fn probe_dns(target: SocketAddr, local_ip: Option<IpAddr>, timeout: Duration) -> bool {
    let bind_ip = local_ip.unwrap_or_else(|| {
        if target.is_ipv4() {
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        } else {
            IpAddr::V6(Ipv6Addr::UNSPECIFIED)
        }
    });
    let Ok(socket) = tokio::net::UdpSocket::bind(SocketAddr::new(bind_ip, 0)).await else {
        return false;
    };
    let id: [u8; 2] = rand::random();
    if socket.send_to(&dns_query(id), target).await.is_err() {
        return false;
    }
    let deadline = tokio::time::Instant::now() + timeout;
    let mut buf = [0u8; 512];
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            return false;
        }
        match tokio::time::timeout(left, socket.recv_from(&mut buf)).await {
            Ok(Ok((n, from))) if n >= 2 && buf[..2] == id && from.ip() == target.ip() => {
                return true;
            }
            Ok(Ok(_)) => continue,
            _ => return false,
        }
    }
}

fn dns_query(id: [u8; 2]) -> Vec<u8> {
    let mut q = Vec::with_capacity(33);
    q.extend_from_slice(&id);
    q.extend_from_slice(&[0x01, 0x00]); // RD
    q.extend_from_slice(&[0x00, 0x01]); // QDCOUNT
    q.extend_from_slice(&[0, 0, 0, 0, 0, 0]); // AN/NS/AR
    for label in ["www", "example", "com"] {
        q.push(label.len() as u8);
        q.extend_from_slice(label.as_bytes());
    }
    q.push(0);
    q.extend_from_slice(&[0x00, 0x01, 0x00, 0x01]); // A, IN
    q
}

#[cfg(test)]
mod tests {
    use super::*;

    fn xor_mapped_attr(addr: SocketAddr, txid: &[u8; 12]) -> Vec<u8> {
        let mut v = Vec::new();
        match addr {
            SocketAddr::V4(a) => {
                v.push(0);
                v.push(1);
                v.extend_from_slice(&(a.port() ^ 0x2112).to_be_bytes());
                let magic = MAGIC_COOKIE.to_be_bytes();
                for (i, b) in a.ip().octets().iter().enumerate() {
                    v.push(b ^ magic[i]);
                }
            }
            SocketAddr::V6(a) => {
                v.push(0);
                v.push(2);
                v.extend_from_slice(&(a.port() ^ 0x2112).to_be_bytes());
                let mut key = [0u8; 16];
                key[0..4].copy_from_slice(&MAGIC_COOKIE.to_be_bytes());
                key[4..16].copy_from_slice(txid);
                for (i, b) in a.ip().octets().iter().enumerate() {
                    v.push(b ^ key[i]);
                }
            }
        }
        v
    }

    fn response(addr: SocketAddr) -> ([u8; 12], Vec<u8>) {
        let txid: [u8; 12] = rand::random();
        let value = xor_mapped_attr(addr, &txid);
        let mut packet = Vec::new();
        packet.extend_from_slice(&BINDING_SUCCESS.to_be_bytes());
        packet.extend_from_slice(&(4 + value.len() as u16).to_be_bytes());
        packet.extend_from_slice(&MAGIC_COOKIE.to_be_bytes());
        packet.extend_from_slice(&txid);
        packet.extend_from_slice(&ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
        packet.extend_from_slice(&(value.len() as u16).to_be_bytes());
        packet.extend_from_slice(&value);
        while packet.len() % 4 != 0 {
            packet.push(0);
        }
        (txid, packet)
    }

    #[test]
    fn parses_ipv4_and_ipv6_xor_mapped() {
        let v4: SocketAddr = "203.0.113.9:5000".parse().unwrap();
        let (txid, pkt) = response(v4);
        assert_eq!(parse_response(&pkt), Some((txid, v4)));
        let v6: SocketAddr = "[2001:db8::7]:4433".parse().unwrap();
        let (txid, pkt) = response(v6);
        assert_eq!(parse_response(&pkt), Some((txid, v6)));
        assert!(parse_response(&[0u8; 20]).is_none());
    }

    #[tokio::test]
    async fn firewall_probe_detects_udp_egress() {
        let server = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let target = server.local_addr().unwrap();
        let reply = tokio::spawn(async move {
            let mut buf = [0u8; 512];
            let (n, from) = server.recv_from(&mut buf).await.unwrap();
            assert!(n >= 12);
            server.send_to(&buf[..n.min(12)], from).await.unwrap();
        });
        assert!(firewall_probe(&[target], Duration::from_millis(500)).await);
        reply.await.unwrap();
        // 没有响应的目标必须超时返回 false。
        let silent = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let target = silent.local_addr().unwrap();
        assert!(!firewall_probe(&[target], Duration::from_millis(80)).await);
    }

    #[test]
    fn classifies_nat_types() {
        let local: SocketAddr = "192.168.1.2:5000".parse().unwrap();
        let server = |p| SocketAddr::from(([203, 0, 113, 1], p));
        let obs = |server_port, mapped: &str| StunObservation {
            socket: 0,
            local,
            server: server(server_port),
            mapped: mapped.parse().unwrap(),
            rtt_ms: 10,
        };
        assert_eq!(classify_nat(&[], local), NatType::Unclassified);
        assert_eq!(
            classify_nat(&[obs(3478, "192.168.1.2:5000")], local),
            NatType::Open
        );
        assert_eq!(
            classify_nat(
                &[
                    obs(3478, "203.0.113.10:5000"),
                    obs(443, "203.0.113.10:5000"),
                ],
                local
            ),
            NatType::Cone
        );
        assert_eq!(
            classify_nat(
                &[
                    obs(3478, "203.0.113.10:6000"),
                    obs(443, "203.0.113.10:6001"),
                ],
                local
            ),
            NatType::LinearSymmetric
        );
        assert_eq!(
            classify_nat(
                &[
                    obs(3478, "203.0.113.10:6000"),
                    obs(443, "203.0.113.10:6123"),
                ],
                local
            ),
            NatType::RandomSymmetric
        );
        assert_eq!(
            classify_nat(
                &[
                    obs(3478, "124.232.146.136:5000"),
                    obs(443, "124.219.23.235:5000"),
                ],
                local
            ),
            NatType::RandomSymmetric
        );
    }

    #[test]
    fn recognizes_fixed_step_linear_symmetric_ports() {
        let local: SocketAddr = "192.168.1.2:5000".parse().unwrap();
        let server = |p| SocketAddr::from(([203, 0, 113, 1], p));
        let obs = |server_port, mapped: &str| StunObservation {
            socket: 0,
            local,
            server: server(server_port),
            mapped: mapped.parse().unwrap(),
            rtt_ms: 10,
        };
        assert_eq!(
            classify_nat(
                &[
                    obs(3478, "203.0.113.10:6000"),
                    obs(443, "203.0.113.10:6002"),
                ],
                local
            ),
            NatType::LinearSymmetric
        );
        assert_eq!(
            classify_nat(
                &[
                    obs(3478, "203.0.113.10:6000"),
                    obs(443, "203.0.113.10:6003"),
                    obs(80, "203.0.113.10:6006"),
                ],
                local
            ),
            NatType::LinearSymmetric
        );
    }

    #[test]
    fn ipv4_and_ipv6_mappings_are_classified_separately() {
        let local_v4: SocketAddr = "192.168.1.2:5000".parse().unwrap();
        let local_v6: SocketAddr = "[2001:db8::2]:5000".parse().unwrap();
        let v4_cone = [
            StunObservation {
                socket: 0,
                local: local_v4,
                server: "203.0.113.1:3478".parse().unwrap(),
                mapped: "203.0.113.10:5000".parse().unwrap(),
                rtt_ms: 10,
            },
            StunObservation {
                socket: 0,
                local: local_v4,
                server: "203.0.113.1:443".parse().unwrap(),
                mapped: "203.0.113.10:5000".parse().unwrap(),
                rtt_ms: 12,
            },
        ];
        let v6_open = [
            StunObservation {
                socket: 0,
                local: local_v6,
                server: "[2001:db8::1]:3478".parse().unwrap(),
                mapped: local_v6,
                rtt_ms: 5,
            },
            StunObservation {
                socket: 0,
                local: local_v6,
                server: "[2001:db8::1]:443".parse().unwrap(),
                mapped: local_v6,
                rtt_ms: 6,
            },
        ];
        let mut observations = v4_cone.to_vec();
        observations.extend_from_slice(&v6_open);
        assert_eq!(classify_nat(&observations, local_v4), NatType::Cone);

        // IPv4 多出口映射是随机对称，IPv6 直通不能把它盖掉。
        let mut v4_multi_egress = vec![
            StunObservation {
                socket: 0,
                local: local_v4,
                server: "203.0.113.1:3478".parse().unwrap(),
                mapped: "124.232.146.136:5000".parse().unwrap(),
                rtt_ms: 10,
            },
            StunObservation {
                socket: 0,
                local: local_v4,
                server: "203.0.113.1:443".parse().unwrap(),
                mapped: "124.219.23.235:5000".parse().unwrap(),
                rtt_ms: 12,
            },
        ];
        v4_multi_egress.extend_from_slice(&v6_open);
        assert_eq!(
            classify_nat(&v4_multi_egress, local_v4),
            NatType::RandomSymmetric
        );
    }

    #[test]
    fn overall_nat_is_conservative() {
        assert_eq!(overall_nat(&[]), NatType::Unclassified);
        assert_eq!(overall_nat(&[NatType::Open, NatType::Cone]), NatType::Cone);
        assert_eq!(
            overall_nat(&[NatType::Cone, NatType::LinearSymmetric]),
            NatType::LinearSymmetric
        );
        assert_eq!(
            overall_nat(&[NatType::LinearSymmetric, NatType::RandomSymmetric]),
            NatType::RandomSymmetric
        );
        assert_eq!(
            overall_nat(&[NatType::Blocked, NatType::Cone]),
            NatType::Cone
        );
        assert_eq!(
            overall_nat(&[NatType::Blocked, NatType::Blocked]),
            NatType::Blocked
        );
        assert_eq!(
            overall_nat(&[NatType::Cone, NatType::Unclassified]),
            NatType::Unclassified
        );
    }
}
