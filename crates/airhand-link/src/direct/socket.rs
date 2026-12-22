//! 连中转用的 UDP socket：quinn 照常用它收发；打洞、STUN 和直连也用同一个 socket。
//! 即使本地端口不变，NAT 分给直连的公网端口也可能不同于中转看到的端口。两端在这里认出
//! 本轮的打洞包，学习实际来源（包括来源 IP 与公告 IP 不同的 peer-reflexive 候选），并把
//! STUN Binding 响应交给 [`super::stun`]。
//!
//! socket 是双栈的（IPv6，同时收发 IPv4）：中转走哪种地址都行，直连也能两种地址都试。
//! 系统不让开双栈的（关掉了 IPv6）退回按中转的地址族开。收发缓冲区调大了（见 [`crate::udp`]）。

use std::collections::HashMap;
use std::io::{self, IoSliceMut};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll, ready};
#[cfg(test)]
use std::time::Duration;

use quinn::udp::{RecvMeta, Transmit};
use quinn::{AsyncUdpSocket, Endpoint, EndpointConfig, Runtime, UdpPoller};
use tokio::sync::{mpsc, oneshot};

use super::stun;

/// 不是 QUIC 包。带随机标记也只有 20 字节，短于 QUIC 无状态重置的最小长度。
const PUNCH: [u8; 4] = [0, b'a', b'h', b'p'];
pub(super) type Token = [u8; 16];
const TAGGED_LEN: usize = PUNCH.len() + size_of::<Token>();
/// 每轮至多额外尝试这么多个实际收到打洞包的来源。peer-reflexive 候选的来源 IP 可以和
/// 公告 IP 不同（例如公司多出口 NAT），所以这里只受随机 token 和数量上限保护；
/// 真正的身份仍由直连 QUIC 的证书指纹校验。
const MAX_LEARNED: usize = 8;

pub(super) type ListenerRegistry = Arc<Mutex<HashMap<Token, Listener>>>;

/// 标记经加密控制通道交给对方，但会明文出现在 UDP 包里。token 是 128 位随机值，
/// 只用于发现候选地址；连接仍须通过证书指纹校验。
#[derive(Debug)]
pub(super) struct Listener {
    known: Vec<SocketAddr>,
    heard: bool,
    remaining: usize,
    tx: mpsc::Sender<SocketAddr>,
}

impl Listener {
    fn observe(&mut self, from: SocketAddr) {
        let from = super::canonical(from);
        if from.port() == 0 || !super::usable_ip(from.ip()) {
            return;
        }
        // 即使端口没变，也是区分“没收到打洞包”和“QUIC 握手失败”的证据。
        self.heard = true;
        if self.remaining == 0 || self.known.contains(&from) {
            return;
        }
        // peer-reflexive：实际来源 IP 可能和对方公告的 IP 不同（多出口/对称 NAT）。
        // 保留已知地址并追加新来源，交给打洞任务立即回打和竞速 QUIC。
        self.known.push(from);
        self.remaining -= 1;
        let _ = self.tx.try_send(from);
    }
}

/// 每个会话每轮一个。选中连接、超时、新一轮或会话取消时立即注销。
/// registry 由同一个直连池的所有 socket 共享，所以从任意本地 socket 收到的打洞包都能
/// 触发 peer-reflexive 候选学习。
pub(super) struct Listening {
    registry: ListenerRegistry,
    pub token: Token,
    pub learned: mpsc::Receiver<SocketAddr>,
}

impl Listening {
    pub fn heard(&self) -> bool {
        self.registry
            .lock()
            .unwrap()
            .get(&self.token)
            .is_some_and(|l| l.heard)
    }
}

impl Drop for Listening {
    fn drop(&mut self) {
        self.registry.lock().unwrap().remove(&self.token);
    }
}

/// 包了一层的 socket：除了打洞和 STUN，什么都原样交给 quinn 自己的实现
#[derive(Debug)]
struct PunchSocket {
    inner: Arc<dyn AsyncUdpSocket>,
    listeners: ListenerRegistry,
    stun: Mutex<HashMap<[u8; 12], oneshot::Sender<SocketAddr>>>,
    observer: OnceLock<crate::net::Observer>,
    /// 测试用：只往这个地址发，发给别处的悄悄丢掉（模拟直连断了）
    #[cfg(feature = "test-hooks")]
    only_to: Mutex<Option<SocketAddr>>,
}

impl PunchSocket {
    fn inspect(&self, buf: &[u8], meta: &RecvMeta) {
        if meta.len == 0 {
            return;
        }
        // 通常只有一个数据报。GRO 可能把同一来源的多个包合在一起，最后一个还可能短一些。
        let len = meta.len.min(buf.len());
        if len == 0 {
            return;
        }
        let stride = if meta.stride == 0 { len } else { meta.stride };
        for packet in buf[..len].chunks(stride.max(1)) {
            if packet.len() == TAGGED_LEN && packet.starts_with(&PUNCH) {
                let token = &packet[PUNCH.len()..];
                if let Some(l) = self.listeners.lock().unwrap().get_mut(token) {
                    l.observe(meta.addr);
                }
                continue;
            }
            if packet.len() >= 20
                && packet[0] == 0x01
                && (packet[1] == 0x01 || packet[1] == 0x11)
                && let Some((transaction, mapped)) = stun::parse_response(packet)
            {
                let tx = self.stun.lock().unwrap().remove(&transaction);
                if let Some(tx) = tx {
                    let _ = tx.send(mapped);
                }
            }
        }
    }
}

impl AsyncUdpSocket for PunchSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        self.inner.clone().create_io_poller()
    }

    fn try_send(&self, transmit: &Transmit) -> io::Result<()> {
        #[cfg(feature = "test-hooks")]
        if self
            .only_to
            .lock()
            .unwrap()
            .is_some_and(|a| super::canonical(a) != super::canonical(transmit.destination))
        {
            return Ok(());
        }
        self.inner.try_send(transmit)
    }

    fn poll_recv(
        &self,
        cx: &mut Context,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let n = ready!(self.inner.poll_recv(cx, bufs, meta))?;
        for (buf, m) in bufs.iter().zip(meta.iter()).take(n) {
            self.inspect(buf, m);
        }
        // 不另开读任务，也不改 quinn 的批次、分段和其他包。quinn 会丢掉这些短包。
        Poll::Ready(Ok(n))
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    fn max_transmit_segments(&self) -> usize {
        self.inner.max_transmit_segments()
    }

    fn max_receive_segments(&self) -> usize {
        self.inner.max_receive_segments()
    }

    fn may_fragment(&self) -> bool {
        self.inner.may_fragment()
    }
}

/// 从连中转的那个 socket 发打洞包、STUN 包
#[derive(Clone, Debug)]
pub struct Punch(Arc<PunchSocket>);

impl Punch {
    pub(crate) fn set_observer(&self, observer: crate::net::Observer) {
        let _ = self.0.observer.set(observer);
    }

    pub(super) async fn mapped(&self, endpoint: &quinn::Endpoint) -> Option<SocketAddr> {
        self.0.observer.get()?.mapped(endpoint).await
    }

    pub(super) fn registry(&self) -> ListenerRegistry {
        self.0.listeners.clone()
    }

    pub(super) fn local_addr(&self) -> io::Result<SocketAddr> {
        self.0.local_addr()
    }

    /// 先登记再回答候选，以免错过比握手更早到达的打洞包。
    #[cfg(test)]
    pub(super) fn listen(&self, addrs: &[SocketAddr]) -> Listening {
        self.listen_with(rand::random(), addrs)
    }

    /// 被控端先把随机标记放进提议。收到加密回答后才知道哪些来源 IP 可以接受。
    pub(super) fn listen_with(&self, token: Token, addrs: &[SocketAddr]) -> Listening {
        let (tx, learned) = mpsc::channel(MAX_LEARNED);
        self.0.listeners.lock().unwrap().insert(
            token,
            Listener {
                known: addrs.to_vec(),
                heard: false,
                remaining: MAX_LEARNED,
                tx,
            },
        );
        Listening {
            registry: self.0.listeners.clone(),
            token,
            learned,
        }
    }

    #[cfg(test)]
    pub(super) fn shots(&self, addrs: &[SocketAddr], token: Option<Token>) -> Shots<'_> {
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        Shots {
            socket: self,
            addrs: addrs.to_vec(),
            token,
            tick,
            left: 30,
        }
    }

    /// 往 `to` 发一个打洞包（打开本端 NAT 上通往它的映射）。发不出去就算了：过一会儿还会再发
    pub(super) fn send(&self, to: SocketAddr, token: Option<Token>) {
        let mut tagged = [0u8; TAGGED_LEN];
        let contents = if let Some(token) = token {
            tagged[..PUNCH.len()].copy_from_slice(&PUNCH);
            tagged[PUNCH.len()..].copy_from_slice(&token);
            &tagged[..]
        } else {
            &PUNCH[..]
        };
        self.send_raw(to, contents);
    }

    /// 发任意 UDP 负载（STUN Binding 请求、防火墙探测等），走 quinn 的 socket。
    pub(super) fn send_raw(&self, to: SocketAddr, contents: &[u8]) {
        // 双栈的 socket 只认 IPv6 的地址（IPv4 写成映射地址），quinn 自己发的包也是这样
        let to = match (to, self.0.local_addr()) {
            (SocketAddr::V4(v4), Ok(SocketAddr::V6(_))) => {
                SocketAddr::new(v4.ip().to_ipv6_mapped().into(), v4.port())
            }
            _ => to,
        };
        let _ = self.0.try_send(&Transmit {
            destination: to,
            ecn: None,
            contents,
            segment_size: None,
            src_ip: None,
        });
    }

    pub(super) fn register_stun(&self, transaction: [u8; 12]) -> oneshot::Receiver<SocketAddr> {
        let (tx, rx) = oneshot::channel();
        self.0.stun.lock().unwrap().insert(transaction, tx);
        rx
    }

    pub(super) fn unregister_stun(&self, transaction: [u8; 12]) {
        self.0.stun.lock().unwrap().remove(&transaction);
    }

    /// 测试用：这个 socket 只往 `addr` 发包（`None`：恢复正常），发给别处的悄悄丢掉。
    /// 让被控端只能和中转说话，就模拟出直连突然断了
    #[cfg(feature = "test-hooks")]
    pub fn only_to(&self, addr: Option<SocketAddr>) {
        *self.0.only_to.lock().unwrap() = addr;
    }
}

/// 两端各发 30 轮；发现新端口/新来源立即向它回打，控制端还会向它发起带指纹校验的 QUIC。
/// 到时只停止定时发包，仍可学习端口。外层会话统一限制这轮的总时长。
#[cfg(test)]
pub(super) struct Shots<'a> {
    socket: &'a Punch,
    addrs: Vec<SocketAddr>,
    token: Option<Token>,
    tick: tokio::time::Interval,
    left: u8,
}

#[cfg(test)]
impl Shots<'_> {
    pub async fn next(&mut self, learned: &mut mpsc::Receiver<SocketAddr>) -> SocketAddr {
        loop {
            tokio::select! {
                _ = self.tick.tick(), if self.left > 0 => {
                    self.left -= 1;
                    for &addr in &self.addrs {
                        self.socket.send(addr, self.token);
                    }
                }
                Some(addr) = learned.recv() => {
                    self.socket.send(addr, self.token);
                    self.addrs.push(addr);
                    return addr;
                }
                else => std::future::pending().await,
            }
        }
    }
}

/// [`bind`] 的结果：交给 quinn 的 socket、打洞用的句柄、quinn 的运行时
pub(crate) type Bound = (Arc<dyn AsyncUdpSocket>, Punch, Arc<dyn Runtime>);

fn wrap(socket: std::net::UdpSocket, registry: ListenerRegistry) -> io::Result<Bound> {
    let runtime =
        quinn::default_runtime().ok_or_else(|| io::Error::other("no async runtime found"))?;
    let socket = Arc::new(PunchSocket {
        inner: runtime.wrap_udp_socket(socket)?,
        listeners: registry,
        stun: Mutex::default(),
        observer: OnceLock::new(),
        #[cfg(feature = "test-hooks")]
        only_to: Default::default(),
    });
    Ok((socket.clone(), Punch(socket), runtime))
}

/// 绑定一个给 quinn 用、也能打洞的 UDP socket：双栈的；开不了双栈时按 `peer`（要连的服务器）的地址族开
pub(crate) fn bind(peer: SocketAddr) -> io::Result<Bound> {
    let socket = crate::udp::bind((Ipv6Addr::UNSPECIFIED, 0).into(), true).or_else(|_| {
        let any: SocketAddr = if peer.is_ipv6() {
            (Ipv6Addr::UNSPECIFIED, 0).into()
        } else {
            (Ipv4Addr::UNSPECIFIED, 0).into()
        };
        crate::udp::bind(any, false)
    })?;
    wrap(socket, Arc::new(Mutex::default()))
}

/// 为直连池额外绑定一个本地 socket（通常绑定到某个具体网卡地址），和主 socket 共享打洞 listener 注册表。
/// 返回它的 quinn endpoint 和 [`Punch`] 句柄。
pub(crate) fn bind_at(
    addr: SocketAddr,
    registry: ListenerRegistry,
) -> io::Result<(Endpoint, Punch)> {
    let socket = crate::udp::bind(addr, false)?;
    let (socket, punch, runtime) = wrap(socket, registry)?;
    let endpoint =
        Endpoint::new_with_abstract_socket(EndpointConfig::default(), None, socket, runtime)?;
    Ok((endpoint, punch))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_this_rounds_tag_can_add_peer_reflexive_candidates() {
        let addr = |port| SocketAddr::from(([192, 0, 2, 1], port));
        let (_, punch, _) = bind(addr(5000)).unwrap();
        let expired = punch.listen(&[addr(5000)]).token;
        assert!(punch.0.listeners.lock().unwrap().is_empty());
        let mut round = punch.listen(&[addr(5000)]);
        let other = punch.listen(&[addr(5000)]);
        let inspect = |from, buf: &[u8]| {
            punch.0.inspect(
                buf,
                &RecvMeta {
                    addr: from,
                    len: buf.len(),
                    stride: TAGGED_LEN,
                    ..Default::default()
                },
            );
        };
        let packet = |token: Token| [&PUNCH[..], &token].concat();
        let valid = packet(round.token);
        inspect(addr(5001), &packet(expired));
        inspect(addr(5001), &packet(other.token));
        inspect(addr(5001), &PUNCH);
        inspect(addr(5001), &[0; TAGGED_LEN]);
        inspect(addr(0), &valid);
        assert!(!round.heard());

        // 同一来源 IP 的新端口：旧行为（triggered check）。
        inspect(addr(5000), &valid);
        assert!(round.heard());
        assert!(round.learned.try_recv().is_err());

        // peer-reflexive：来源 IP 与公告 IP 不同，也必须学习，并立即通知上层。
        let reflex = "192.0.2.2:5001".parse().unwrap();
        inspect(reflex, &valid);
        assert_eq!(round.learned.try_recv().unwrap(), reflex);

        // 合并的 UDP 数据报要逐包检查。映射地址和 IPv4 的同一端口只算一个。
        inspect(
            "[::ffff:192.0.2.1]:5001".parse().unwrap(),
            &[packet(expired), valid.clone()].concat(),
        );
        assert_eq!(round.learned.try_recv().unwrap(), addr(5001));

        // 学习数量有上限，不能无限被重放灌满。
        for port in 5002..5030 {
            inspect(addr(port), &valid);
        }
        let mut learned = 0;
        while round.learned.try_recv().is_ok() {
            learned += 1;
        }
        assert_eq!(learned, MAX_LEARNED - 2);
    }

    #[tokio::test]
    async fn stun_response_is_routed_by_transaction() {
        let local = SocketAddr::from(([127, 0, 0, 1], 0));
        let (_, punch, _) = bind(local).unwrap();
        let txid = [7u8; 12];
        let rx = punch.register_stun(txid);
        let mapped: SocketAddr = "203.0.113.9:5000".parse().unwrap();
        let mut packet = Vec::new();
        packet.extend_from_slice(&0x0101u16.to_be_bytes());
        packet.extend_from_slice(&12u16.to_be_bytes());
        packet.extend_from_slice(&0x2112A442u32.to_be_bytes());
        packet.extend_from_slice(&txid);
        packet.extend_from_slice(&0x0020u16.to_be_bytes());
        packet.extend_from_slice(&8u16.to_be_bytes());
        packet.push(0);
        packet.push(1);
        let port = mapped.port() ^ 0x2112;
        packet.extend_from_slice(&port.to_be_bytes());
        let magic = 0x2112A442u32.to_be_bytes();
        for (i, b) in [203u8, 0, 113, 9].iter().enumerate() {
            packet.push(b ^ magic[i]);
        }
        punch.0.inspect(
            &packet,
            &RecvMeta {
                addr: "198.51.100.1:3478".parse().unwrap(),
                len: packet.len(),
                stride: 0,
                ..Default::default()
            },
        );
        assert!(punch.0.stun.lock().unwrap().is_empty());
        assert_eq!(rx.await.unwrap(), mapped);
    }
}
