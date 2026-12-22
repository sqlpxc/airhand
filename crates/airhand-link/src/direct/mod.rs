//! 直连：在中转之外再打通一条两端之间的路（协议见 `airhand_proto` 的"直连"）。
//!
//! * [`DirectPool`]（`pool`）：主中转 socket 加每块活动网卡/额外本地端口各自的 UDP socket 和 quinn endpoint；
//!   所有 socket 共享打洞 listener 注册表，每个 socket 独立做 STUN 和打洞；
//! * `stun`：从每个 socket 向多个 STUN 服务器发 RFC 5389 Binding 请求，分析 NAT 类型
//!   （Open / Cone / LinearSymmetric / RandomSymmetric / Blocked），STUN 全部失败时做 UDP 防火墙探测；
//! * [`PunchPlan`] / [`PunchTicker`]（`punch`）：按双方 NAT 类型生成打洞目标——公告候选、线性对称 NAT
//!   端口预测、随机对称 NAT 随机端口探测，以及多本地 socket 轮转发包；
//! * `socket`：打洞包（带本轮 128 位 token）和 STUN 响应拦截；来源 IP 可以和对方公告 IP 不同
//!   （peer-reflexive 候选），真正身份仍由直连 QUIC 证书指纹认证；
//! * `tls`：直连的 QUIC 配置和证书。两端各有一张临时生成的自签名证书，指纹在加密的控制通道上交换
//!   （`DirectOffer::cert`），TLS 双向认证只认它；
//! * 直连上对方的流和数据报由 [`crate::lanes::accept_direct`] 交给会话，和中转上来的放在一起合并（`crate::merge`）；
//! * 本端往哪条路发由会话的 [`Paths`] 决定：直连通了接上去（控制通道每一帧、Ping / Pong / 确认两条路都发），
//!   断了拿下来；画面、声音走哪条路由被控端决定（[`Paths::media`]，`select` 里的规则）；
//! * [`host`]：被控端这边（[`DirectHub`]：一条服务器连接上接受直连；每个会话一个任务：发候选、打洞、换路）；
//!   [`controller`]：控制端这边（回答候选、发起 QUIC 竞速、弹回探测）。
//!
//! 直连断了（换了网络、NAT 的映射变了）会话照常在中转上继续：控制通道中转上本来就有完整的一份，
//! 画面由被控端改回中转、编一个关键帧。之后被控端再发一轮候选地址，通了就接着用。

pub mod controller;
pub mod host;
mod interfaces;
mod pool;
mod punch;
#[cfg(all(test, feature = "test-hooks"))]
mod nat_sim;
pub mod select;
mod socket;
mod stun;
pub(crate) mod tls;

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

pub use crate::lanes::Via;
pub use crate::paths::Paths;
pub use host::{DirectHub, HostLink};
pub(crate) use pool::{DirectPool, MAX_EXTRA_SOCKETS};
pub use socket::Punch;
pub(crate) use socket::bind;
pub(crate) use stun::StunConfig;

/// 问路由用的公网地址（[`route_ip`]：UDP 的 connect 不发包，哪个公网地址都行）
pub(crate) const PUBLIC_V4: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 53);
pub(crate) const PUBLIC_V6: SocketAddr = SocketAddr::new(
    IpAddr::V6(Ipv6Addr::new(0x2606, 0x4700, 0x4700, 0, 0, 0, 0, 0x1111)),
    53,
);

/// 往 `to` 去时本机用哪个地址：UDP 的 connect 不发包，只是选好路由。
/// 没有路由、只有链路本地地址或未指定地址时为 `None`。
pub(crate) fn route_ip(to: SocketAddr) -> Option<IpAddr> {
    let bind: SocketAddr = if to.is_ipv4() {
        (Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        (Ipv6Addr::UNSPECIFIED, 0).into()
    };
    let s = std::net::UdpSocket::bind(bind).ok()?;
    s.connect(to).ok()?;
    let ip = s.local_addr().ok()?.ip().to_canonical();
    usable_ip(ip).then_some(ip)
}

/// 可用的单播地址。IPv6 链路本地地址需要接收端自己的网卡作用域，不能直接交换。
pub(crate) fn usable_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => !(ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast()),
        IpAddr::V6(ip) => !(ip.is_unspecified() || ip.is_multicast() || ip.is_unicast_link_local()),
    }
}

/// 私网/本机/链路本地地址：旧端没有候选类型时用它区分 host 与 srflx，
/// 也避免把私网 host 端口当成 NAT 映射做端口预测。
pub(crate) fn is_private_host_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            ip.is_unspecified() || ip.is_loopback() || ip.is_private() || ip.is_link_local()
        }
        IpAddr::V6(ip) => {
            ip.is_unspecified()
                || ip.is_loopback()
                || ip.is_unicast_link_local()
                || (ip.segments()[0] & 0xfe00) == 0xfc00
        }
    }
}

/// IPv4 映射的 IPv6 地址（双栈的 socket 看到的 IPv4 对端）写成 IPv4
pub(crate) fn canonical(a: SocketAddr) -> SocketAddr {
    SocketAddr::new(a.ip().to_canonical(), a.port())
}
