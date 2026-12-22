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
/// 打洞响应包前缀：必须与请求前缀不同，避免旧端把响应当成请求再回包。
const PUNCH_RESP: [u8; 4] = [0, b'a', b'h', b'q'];
pub(super) type Token = [u8; 16];
const TAGGED_LEN: usize = PUNCH.len() + size_of::<Token>();
/// 每轮至多额外尝试这么多个实际收到打洞包的来源。peer-reflexive 候选的来源 IP 可以和
/// 公告 IP 不同（例如公司多出口 NAT），所以这里只受随机 token 和数量上限保护；
/// 真正的身份仍由直连 QUIC 的证书指纹校验。
const MAX_LEARNED: usize = 8;

pub(super) type ListenerRegistry = Arc<Mutex<HashMap<Token, Listener>>>;

/// 收到打洞包的实际来源，以及是在哪个本地 socket（slot）上收到的。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct LearnedPeer {
    pub slot: u16,
    pub addr: SocketAddr,
}

/// 标记经加密控制通道交给对方，但会明文出现在 UDP 包里。token 是 128 位随机值，
/// 只用于发现候选地址；连接仍须通过证书指纹校验。
#[derive(Debug)]
pub(super) struct Listener {
    known: Vec<SocketAddr>,
    /// 已通知过（或已判定不需要通知）的 (slot, 来源地址) 对。
    notified: Vec<(u16, SocketAddr)>,
    heard: bool,
    remaining: usize,
    tx: mpsc::Sender<LearnedPeer>,
    /// 发给对方时用的 token；收到请求时用它回响应。旧端 `punch: None` 时没有。
    peer_token: Option<Token>,
}

impl Listener {
    fn observe(&mut self, from: SocketAddr, slot: u16) {
        let from = super::canonical(from);
        if from.port() == 0 || !super::usable_ip(from.ip()) {
            return;
        }
        // 即使端口没变，也是区分“没收到打洞包”和“QUIC 握手失败”的证据。
        self.heard = true;
        let pair = (slot, from);
        if self.notified.contains(&pair) {
            return;
        }
        // 公告地址从主 socket 收到时不需要再当成 peer-reflexive 候选；但同一地址如果从
        // 额外端口收到，需要把 slot 通知上层，让控制端从该端口回打/竞速。
        if self.known.contains(&from) && slot == 0 {
            self.notified.push(pair);
            return;
        }
        if self.remaining == 0 {
            return;
        }
        // peer-reflexive：实际来源 IP 可能和对方公告的 IP 不同（多出口/对称 NAT）。
        // 保留已知地址并追加新来源，交给打洞任务立即回打和竞速 QUIC。
        self.notified.push(pair);
        self.remaining -= 1;
        let _ = self.tx.try_send(LearnedPeer { slot, addr: from });
    }
}

/// 每个会话每轮一个。选中连接、超时、新一轮或会话取消时立即注销。
/// registry 由同一个直连池的所有 socket 共享，所以从任意本地 socket 收到的打洞包都能
/// 触发 peer-reflexive 候选学习。
pub(super) struct Listening {
    registry: ListenerRegistry,
    pub token: Token,
    pub learned: mpsc::Receiver<LearnedPeer>,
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
    /// 这个 socket 在本轮本地 socket 列表里的编号（动态额外端口的编号可能大于 255）。
    slot: u16,
    /// 测试用：只往这个地址发，发给别处的悄悄丢掉（模拟直连断了）
    #[cfg(feature = "test-hooks")]
    only_to: Mutex<Option<SocketAddr>>,
    /// 测试用：把收发接到内存中的用户态 NAT 网络
    #[cfg(feature = "test-hooks")]
    test_link: Mutex<Option<test_net::TestLink>>,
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
                let reply = {
                    let mut listeners = self.listeners.lock().unwrap();
                    let Some(l) = listeners.get_mut(token) else {
                        continue;
                    };
                    l.observe(meta.addr, self.slot);
                    l.peer_token
                };
                // 收到请求：从同一个 socket 回响应，让对端也能学习到本端这个端口的映射。
                if let Some(reply_token) = reply {
                    self.send_tagged(meta.addr, &PUNCH_RESP, &reply_token);
                }
                continue;
            }
            if packet.len() == TAGGED_LEN && packet.starts_with(&PUNCH_RESP) {
                let token = &packet[PUNCH_RESP.len()..];
                if let Some(l) = self.listeners.lock().unwrap().get_mut(token) {
                    // 收到响应只学习地址，不再回包。
                    l.observe(meta.addr, self.slot);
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

    fn send_tagged(&self, to: SocketAddr, prefix: &[u8; 4], token: &Token) {
        let mut tagged = [0u8; TAGGED_LEN];
        tagged[..prefix.len()].copy_from_slice(prefix);
        tagged[prefix.len()..].copy_from_slice(token);
        #[cfg(feature = "test-hooks")]
        {
            let link = self.test_link.lock().unwrap().clone();
            if let Some(link) = link {
                link.net.send(link.node, to, &tagged);
                return;
            }
        }
        let to = match (to, self.inner.local_addr()) {
            (SocketAddr::V4(v4), Ok(SocketAddr::V6(_))) => {
                SocketAddr::new(v4.ip().to_ipv6_mapped().into(), v4.port())
            }
            _ => to,
        };
        let _ = self.inner.try_send(&Transmit {
            destination: to,
            ecn: None,
            contents: &tagged,
            segment_size: None,
            src_ip: None,
        });
    }
}

impl AsyncUdpSocket for PunchSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        self.inner.clone().create_io_poller()
    }

    fn try_send(&self, transmit: &Transmit) -> io::Result<()> {
        #[cfg(feature = "test-hooks")]
        {
            let link = self.test_link.lock().unwrap().clone();
            if let Some(link) = link {
                link.net.send(link.node, transmit.destination, transmit.contents);
                return Ok(());
            }
        }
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
        #[cfg(feature = "test-hooks")]
        {
            let link = self.test_link.lock().unwrap().clone();
            if let Some(link) = link {
                let n = ready!(link.net.poll_recv(link.node, cx, bufs, meta))?;
                for (buf, m) in bufs.iter().zip(meta.iter()).take(n) {
                    self.inspect(buf, m);
                }
                return Poll::Ready(Ok(n));
            }
        }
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
        self.listen_with(rand::random(), addrs, None)
    }

    /// 被控端先把随机标记放进提议。收到加密回答后才知道哪些来源 IP 可以接受。
    pub(super) fn listen_with(
        &self,
        token: Token,
        addrs: &[SocketAddr],
        peer_token: Option<Token>,
    ) -> Listening {
        let (tx, learned) = mpsc::channel(MAX_LEARNED);
        self.0.listeners.lock().unwrap().insert(
            token,
            Listener {
                known: addrs.to_vec(),
                notified: Vec::new(),
                heard: false,
                remaining: MAX_LEARNED,
                tx,
                peer_token,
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

    /// 测试用：把这个 socket 的收发接到用户态 NAT 网络，返回它的虚拟公网地址。
    #[cfg(feature = "test-hooks")]
    pub(crate) fn attach_test_net(
        &self,
        net: &test_net::NatNet,
        mode: test_net::NatMode,
        public_ips: Vec<std::net::IpAddr>,
        preferred_port: Option<u16>,
    ) -> io::Result<SocketAddr> {
        let local = super::canonical(self.0.inner.local_addr()?);
        let public = net.register(local, mode, public_ips, preferred_port);
        *self.0.test_link.lock().unwrap() = Some(test_net::TestLink {
            net: net.clone(),
            node: local,
        });
        Ok(public)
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
    pub async fn next(&mut self, learned: &mut mpsc::Receiver<LearnedPeer>) -> SocketAddr {
        loop {
            tokio::select! {
                _ = self.tick.tick(), if self.left > 0 => {
                    self.left -= 1;
                    for &addr in &self.addrs {
                        self.socket.send(addr, self.token);
                    }
                }
                Some(peer) = learned.recv() => {
                    let addr = peer.addr;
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

fn wrap(socket: std::net::UdpSocket, registry: ListenerRegistry, slot: u16) -> io::Result<Bound> {
    let runtime =
        quinn::default_runtime().ok_or_else(|| io::Error::other("no async runtime found"))?;
    let socket = Arc::new(PunchSocket {
        inner: runtime.wrap_udp_socket(socket)?,
        listeners: registry,
        stun: Mutex::default(),
        observer: OnceLock::new(),
        slot,
        #[cfg(feature = "test-hooks")]
        only_to: Default::default(),
        #[cfg(feature = "test-hooks")]
        test_link: Mutex::new(None),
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
    wrap(socket, Arc::new(Mutex::default()), 0)
}

/// 为直连池额外绑定一个本地 socket（通常绑定到某个具体网卡地址），和主 socket 共享打洞 listener 注册表。
/// 返回它的 quinn endpoint 和 [`Punch`] 句柄。
pub(crate) fn bind_at(
    addr: SocketAddr,
    registry: ListenerRegistry,
    slot: u16,
) -> io::Result<(Endpoint, Punch)> {
    let socket = crate::udp::bind(addr, false)?;
    let (socket, punch, runtime) = wrap(socket, registry, slot)?;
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
        assert_eq!(
            round.learned.try_recv().unwrap(),
            LearnedPeer {
                slot: 0,
                addr: reflex
            }
        );

        // 合并的 UDP 数据报要逐包检查。映射地址和 IPv4 的同一端口只算一个。
        inspect(
            "[::ffff:192.0.2.1]:5001".parse().unwrap(),
            &[packet(expired), valid.clone()].concat(),
        );
        assert_eq!(
            round.learned.try_recv().unwrap(),
            LearnedPeer {
                slot: 0,
                addr: addr(5001)
            }
        );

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
    async fn request_gets_response_from_same_extra_socket_and_reports_slot() {
        let (_, main, _) = bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let registry = main.registry();
        let (_, extra) = bind_at("127.0.0.1:0".parse().unwrap(), registry, 321).unwrap();
        let own: Token = rand::random();
        let peer: Token = rand::random();
        let mut listening = main.listen_with(own, &[], Some(peer));
        let receiver = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let from = receiver.local_addr().unwrap();
        // 让额外端口的 endpoint 驱动先跑起来，tokio socket 进入可写就绪状态。
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        let packet = [&PUNCH[..], &own].concat();
        extra.0.inspect(
            &packet,
            &RecvMeta {
                addr: from,
                len: packet.len(),
                stride: TAGGED_LEN,
                ..Default::default()
            },
        );
        let learned = listening.learned.try_recv().unwrap();
        assert_eq!(
            learned,
            LearnedPeer {
                slot: 321,
                addr: super::super::canonical(from)
            }
        );
        let mut buf = [0u8; 64];
        let (n, src) = tokio::time::timeout(Duration::from_secs(1), receiver.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(n, TAGGED_LEN);
        assert_eq!(&buf[..4], &PUNCH_RESP);
        assert_eq!(&buf[4..n], &peer);
        assert_eq!(src.port(), extra.local_addr().unwrap().port());
    }

    #[tokio::test]
    async fn response_is_learned_without_reply_and_bad_token_is_ignored() {
        let (_, main, _) = bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let own: Token = rand::random();
        let peer: Token = rand::random();
        let mut listening = main.listen_with(own, &[], Some(peer));
        let receiver = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let from = receiver.local_addr().unwrap();
        let inspect = |packet: &[u8]| {
            main.0.inspect(
                packet,
                &RecvMeta {
                    addr: from,
                    len: packet.len(),
                    stride: TAGGED_LEN,
                    ..Default::default()
                },
            );
        };
        // token 不匹配：不学习、不回包。
        inspect(&[&PUNCH[..], &rand::random::<Token>()].concat());
        assert!(listening.learned.try_recv().is_err());
        // 响应：学习地址但不回包。
        inspect(&[&PUNCH_RESP[..], &own].concat());
        assert_eq!(
            listening.learned.try_recv().unwrap(),
            LearnedPeer {
                slot: 0,
                addr: super::super::canonical(from)
            }
        );
        let mut buf = [0u8; 64];
        assert!(
            tokio::time::timeout(Duration::from_millis(120), receiver.recv_from(&mut buf))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn request_without_peer_token_is_learned_but_not_answered() {
        let (_, main, _) = bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let own: Token = rand::random();
        let mut listening = main.listen_with(own, &[], None);
        let receiver = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let from = receiver.local_addr().unwrap();
        let packet = [&PUNCH[..], &own].concat();
        main.0.inspect(
            &packet,
            &RecvMeta {
                addr: from,
                len: packet.len(),
                stride: TAGGED_LEN,
                ..Default::default()
            },
        );
        assert_eq!(
            listening.learned.try_recv().unwrap(),
            LearnedPeer {
                slot: 0,
                addr: super::super::canonical(from)
            }
        );
        let mut buf = [0u8; 64];
        assert!(
            tokio::time::timeout(Duration::from_millis(120), receiver.recv_from(&mut buf))
                .await
                .is_err()
        );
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

/// 测试钩子：内存中的用户态 NAT 网络。只用于 `test-hooks` 下的联合探测集成测试。
#[cfg(feature = "test-hooks")]
#[allow(dead_code)]
pub(crate) mod test_net {
    use std::collections::{HashMap, HashSet, VecDeque};
    use std::io::{self, IoSliceMut};
    use std::net::{IpAddr, SocketAddr};
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, Waker};

    use quinn::udp::RecvMeta;

    use super::super::canonical;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[allow(dead_code)]
    pub(crate) enum NatMode {
        /// 无过滤，单映射。
        Open,
        /// 端点无关映射 + 端口受限过滤：只放行之前主动发过包的目的地址。
        ConePortRestricted,
        /// 端点无关映射 + 地址受限过滤。
        ConeAddressRestricted,
        /// 端点相关映射：每个目的地分配一个新的公网端口。
        RandomSymmetric,
        /// 端点相关映射 + 地址受限过滤：每个目的地分配新公网端口，只按来源 IP 过滤。
        RandomSymmetricAddressRestricted,
    }

    #[derive(Clone)]
    pub(crate) struct TestLink {
        pub(super) net: NatNet,
        pub(super) node: SocketAddr,
    }

    impl std::fmt::Debug for TestLink {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("TestLink").field("node", &self.node).finish()
        }
    }

    #[derive(Clone)]
    pub(crate) struct NatNet {
        inner: Arc<Mutex<Net>>,
    }

    struct Net {
        nodes: HashMap<SocketAddr, Node>,
        public_owner: HashMap<SocketAddr, SocketAddr>,
        next_port: u16,
    }

    struct Node {
        mode: NatMode,
        public_ips: Vec<IpAddr>,
        single: Option<SocketAddr>,
        mappings: HashMap<SocketAddr, SocketAddr>,
        allowed: HashMap<SocketAddr, HashSet<SocketAddr>>,
        queue: VecDeque<(Vec<u8>, SocketAddr)>,
        waker: Option<Waker>,
    }

    impl NatNet {
        pub(crate) fn new() -> Self {
            Self {
                inner: Arc::new(Mutex::new(Net {
                    nodes: HashMap::new(),
                    public_owner: HashMap::new(),
                    next_port: 40000,
                })),
            }
        }

        /// 设置随机对称 NAT 顺序分配公网端口的起点（便于测试让额外端口落在邻近范围）。
        pub(crate) fn set_next_port(&self, port: u16) {
            self.inner.lock().unwrap().next_port = port;
        }

        pub(crate) fn register(
            &self,
            private: SocketAddr,
            mode: NatMode,
            public_ips: Vec<IpAddr>,
            preferred_port: Option<u16>,
        ) -> SocketAddr {
            let private = canonical(private);
            let mut net = self.inner.lock().unwrap();
            let public_ips = if public_ips.is_empty() {
                vec![IpAddr::V4(std::net::Ipv4Addr::new(203, 0, 113, 1))]
            } else {
                public_ips
            };
            let advertised = match mode {
                NatMode::Open | NatMode::ConePortRestricted | NatMode::ConeAddressRestricted => {
                    let port = preferred_port.unwrap_or_else(|| alloc_port(&mut net, None));
                    let public = SocketAddr::new(public_ips[0], port);
                    net.public_owner.insert(public, private);
                    net.nodes.insert(
                        private,
                        Node {
                            mode,
                            public_ips,
                            single: Some(public),
                            mappings: HashMap::new(),
                            allowed: HashMap::new(),
                            queue: VecDeque::new(),
                            waker: None,
                        },
                    );
                    return public;
                }
                NatMode::RandomSymmetric | NatMode::RandomSymmetricAddressRestricted => {
                    let port = preferred_port.unwrap_or_else(|| alloc_port(&mut net, None));
                    SocketAddr::new(public_ips[0], port)
                }
            };
            net.nodes.insert(
                private,
                Node {
                    mode,
                    public_ips,
                    single: None,
                    mappings: HashMap::new(),
                    allowed: HashMap::new(),
                    queue: VecDeque::new(),
                    waker: None,
                },
            );
            advertised
        }

        pub(crate) fn send(&self, from_private: SocketAddr, dest: SocketAddr, payload: &[u8]) {
            let from_private = canonical(from_private);
            let dest = canonical(dest);
            let mut net = self.inner.lock().unwrap();
            let via_public = net.public_owner.contains_key(&dest);
            let (mode, public_ips, existing) = {
                let Some(node) = net.nodes.get(&from_private) else {
                    return;
                };
                let existing = match node.mode {
                    NatMode::Open
                    | NatMode::ConePortRestricted
                    | NatMode::ConeAddressRestricted => node.single,
                    NatMode::RandomSymmetric | NatMode::RandomSymmetricAddressRestricted => {
                        node.mappings.get(&dest).copied()
                    }
                };
                (node.mode, node.public_ips.clone(), existing)
            };
            let source_public = match existing {
                Some(p) => p,
                None => {
                    let p = SocketAddr::new(
                        public_ips[0],
                        alloc_port(&mut net, Some(&public_ips)),
                    );
                    net.public_owner.insert(p, from_private);
                    p
                }
            };
            if let Some(node) = net.nodes.get_mut(&from_private) {
                match mode {
                    NatMode::Open
                    | NatMode::ConePortRestricted
                    | NatMode::ConeAddressRestricted => {
                        if node.single.is_none() {
                            node.single = Some(source_public);
                        }
                    }
                    NatMode::RandomSymmetric | NatMode::RandomSymmetricAddressRestricted => {
                        node.mappings.insert(dest, source_public);
                    }
                }
                node.allowed
                    .entry(source_public)
                    .or_default()
                    .insert(dest);
            }

            let target_private = if via_public {
                let Some(&target_private) = net.public_owner.get(&dest) else {
                    return;
                };
                let allowed = net.nodes.get(&target_private).is_some_and(|target| {
                    match target.mode {
                        NatMode::Open => true,
                        NatMode::ConePortRestricted | NatMode::RandomSymmetric => target
                            .allowed
                            .get(&dest)
                            .is_some_and(|set| set.contains(&source_public)),
                        NatMode::ConeAddressRestricted
                        | NatMode::RandomSymmetricAddressRestricted => target
                            .allowed
                            .get(&dest)
                            .is_some_and(|set| set.iter().any(|a| a.ip() == source_public.ip())),
                    }
                });
                if !allowed {
                    return;
                }
                target_private
            } else if net.nodes.contains_key(&dest) {
                dest
            } else {
                return;
            };
            let mut source = if via_public {
                source_public
            } else {
                from_private
            };
            // 双栈 socket（绑定在 [::]）在系统里收到 IPv4 来源时看到的是 v4-mapped 地址。
            if target_private.is_ipv6()
                && let SocketAddr::V4(v4) = source
            {
                source = SocketAddr::new(v4.ip().to_ipv6_mapped().into(), v4.port());
            }
            if let Some(target) = net.nodes.get_mut(&target_private) {
                target.queue.push_back((payload.to_vec(), source));
                if let Some(waker) = target.waker.take() {
                    waker.wake();
                }
            }
        }

        pub(super) fn poll_recv(
            &self,
            node: SocketAddr,
            cx: &mut Context<'_>,
            bufs: &mut [IoSliceMut<'_>],
            meta: &mut [RecvMeta],
        ) -> Poll<io::Result<usize>> {
            let node = canonical(node);
            let mut net = self.inner.lock().unwrap();
            let Some(state) = net.nodes.get_mut(&node) else {
                return Poll::Ready(Ok(0));
            };
            if let Some((payload, from)) = state.queue.pop_front() {
                if bufs.is_empty() || meta.is_empty() {
                    return Poll::Ready(Ok(0));
                }
                let len = payload.len().min(bufs[0].len());
                bufs[0][..len].copy_from_slice(&payload[..len]);
                meta[0] = RecvMeta {
                    addr: from,
                    len,
                    stride: len,
                    ..Default::default()
                };
                return Poll::Ready(Ok(1));
            }
            state.waker = Some(cx.waker().clone());
            Poll::Pending
        }
    }

    fn alloc_port(net: &mut Net, _ips: Option<&[IpAddr]>) -> u16 {
        for _ in 0..60_000 {
            let p = net.next_port;
            net.next_port = if net.next_port >= 65000 {
                20000
            } else {
                net.next_port + 1
            };
            let used = net.public_owner.keys().any(|a| a.port() == p);
            if !used {
                return p;
            }
        }
        20000
    }
}
