//! 被控端的远程终端（协议见 `airhand_proto::terminal`）：协议层的事都在这里，平台只管开伪终端（[`Shells`]）。
//!
//! * [`TermHost`]：被控端所有的终端，整个被控端服务一份（平台建好，[`super::Platform::terminals`] 交给终端会话）。
//!   断线之后留着的终端也在这里，等同一个控制端接回来（最多 [`GRACE`]）；
//! * [`SessionTerms`]：一个终端会话开的终端。会话结束时 [`SessionTerms::end`]：正常结束（控制端断开、被控端踢人）的
//!   马上结束，断掉的（网络断了、失联）留着；会话的任务被中止了（与服务器的连接断了）也算断掉的（`Drop`）。
//!
//! 每个终端三个线程（伪终端的读写都是阻塞的）：读输出、写输入（和改大小）、等里面的程序退出。读到的输出放进一个缓冲区
//! （[`State`]），会话里的一个任务（[`pump`]）按窗口（`WINDOW`）发给控制端，控制端确认了的从缓冲区里去掉：
//!
//! ```text
//!   start（控制端确认到这里，之前的丢掉）   sent（发到这里）        end（读到这里）
//!   |—— 已发出、没确认（≤ WINDOW）——————|—— 读了、还没发 ——————|
//! ```
//!
//! 连着的时候"读了、还没发"的超过 [`READ_AHEAD`] 就不再读（终端里的程序写不进去就等着）；断开的时候一直读，
//! 缓冲区超过 `KEEP` 就丢掉最早的：不让程序卡住，接回来时补上最近的输出。

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::Duration;

use airhand_proto::handshake::PublicKey;
use airhand_proto::session::HostMsg;
use airhand_proto::terminal::{
    CHUNK, KEEP, MAX_TERMINALS, Resume, TermError, TermEvent, TermRequest, TermSize, TermToken,
    WINDOW,
};
use tokio::sync::Notify;
use tracing::{debug, info, warn};

use super::queue::{Outbox, SendError};
use crate::tasks::OwnedTask;

/// 断线之后终端最多留这么久，等同一个控制端接回来
pub const GRACE: Duration = Duration::from_secs(30 * 60);
/// 一台被控端最多同时有这么多个终端（开着的、断线后留着的都算）
pub const MAX_HOST_TERMINALS: usize = 64;
/// 连着的时候读了、还没发出去的输出最多这么多：再多就不读了（见模块说明）
pub const READ_AHEAD: u64 = 64 * 1024;
/// 程序退出之后最多等这么久，把伪终端里剩下的输出读完（Unix 上后台进程拿着伪终端时读不到结尾）
const DRAIN: Duration = Duration::from_secs(1);
/// 写输入的线程最多排着这么多条（输入、改大小）。排满了（程序一直不读输入）丢掉
const FEED_QUEUE: usize = 256;
/// 控制通道排满了，隔这么久再试
const FULL_RETRY: Duration = Duration::from_millis(20);

/// 平台开终端用的（桌面版：伪终端 + 登录的用户的 shell）
pub trait Shells: Send + Sync + 'static {
    /// 开一个 `size` 大小的终端，跑登录的用户的 shell。在阻塞的线程上调用（可以慢）
    fn spawn(&self, size: TermSize) -> Result<Pty, SpawnError>;
}

/// 开好的终端。读写都是阻塞的，各在自己的线程里
pub struct Pty {
    /// 终端的输出。读到结尾（0）或出错：伪终端关了
    pub reader: Box<dyn Read + Send>,
    /// 往终端里写（键盘输入）
    pub writer: Box<dyn Write + Send>,
    pub control: Arc<dyn PtyControl>,
}

/// 终端里的程序
pub trait PtyControl: Send + Sync {
    /// 改终端的大小
    fn resize(&self, size: TermSize) -> std::io::Result<()>;
    /// 等程序退出，返回退出码（阻塞，只调用一次）。退出之后伪终端的读要能读到结尾
    /// （Windows 的 ConPTY 要在这里关掉伪终端）
    fn wait(&self) -> Option<i32>;
    /// 结束程序（挂断）。可以调用好几次，程序已经退出了也没关系。之后读端要很快读到结尾（读线程一直在读，
    /// 读到结尾才退出）
    fn kill(&self);
}

/// 开不了终端
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnError {
    pub error: TermError,
    /// 给排查问题用的技术信息（英文）
    pub detail: Option<String>,
}

impl SpawnError {
    pub fn new(error: TermError) -> Self {
        Self {
            error,
            detail: None,
        }
    }

    /// 启动 shell 失败
    pub fn failed(e: impl std::fmt::Display) -> Self {
        Self {
            error: TermError::SpawnFailed,
            detail: Some(e.to_string()),
        }
    }
}

/// 一个终端连在哪个会话上
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Attach {
    session: u64,
    id: u32,
}

/// 终端的输出和状态（见模块说明）
#[derive(Default)]
struct State {
    /// `start..end` 的输出
    buf: VecDeque<u8>,
    start: u64,
    /// 连着的时候发到了哪里（`start..=end`）
    sent: u64,
    /// 读到了结尾（伪终端关了）
    eof: bool,
    /// 程序退出了：退出码
    exit: Option<Option<i32>>,
    /// 程序退出了、剩下的输出也读完了（或者等够了）：发完输出就告诉控制端
    done: bool,
    /// 结束了（关掉、过期、踢人）：不再读、不再发
    killed: bool,
    attached: Option<Attach>,
    /// 每次连上、断开都加一：过期的检查认得出终端在这期间被接回去过
    generation: u64,
}

impl State {
    fn end(&self) -> u64 {
        self.start + self.buf.len() as u64
    }

    /// 去掉 `to` 之前的
    fn drain_to(&mut self, to: u64) {
        let n = to.saturating_sub(self.start).min(self.buf.len() as u64);
        self.buf.drain(..n as usize);
        self.start += n;
        self.sent = self.sent.max(self.start);
    }

    fn attached_to(&self, a: Attach) -> bool {
        !self.killed && self.attached == Some(a)
    }
}

/// 写输入的线程要做的
enum Feed {
    Data(Vec<u8>),
    Resize(TermSize),
}

/// 一个终端
struct Term {
    token: TermToken,
    /// 开它的控制端：只有它接得回来
    controller: PublicKey,
    control: Arc<dyn PtyControl>,
    feed: std::sync::mpsc::SyncSender<Feed>,
    state: Mutex<State>,
    /// 读线程等着读的地方、退出线程等着读完的地方
    cond: Condvar,
    /// 叫醒发输出的任务
    wake: Notify,
}

impl Term {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 状态变了：叫醒读线程、退出线程和发输出的任务（接回去的时候旧会话的任务可能还在等：都叫醒，
    /// 它们先登记了等待再看状态，不会错过）
    fn changed(&self) {
        self.cond.notify_all();
        self.wake.notify_waiters();
    }

    /// 结束它（重复调用没关系）
    fn kill(&self) {
        {
            let mut s = self.lock();
            if s.killed {
                return;
            }
            s.killed = true;
            s.attached = None;
            s.buf.clear();
        }
        self.control.kill();
        self.changed();
    }
}

/// 读输出的线程（见模块说明）。终端结束了也一直读到结尾，读到的扔掉：Windows 的 ConPTY 输出没人读的话关不掉
/// （平台的读端要在程序结束之后读得到结尾，见 [`PtyControl::wait`]）
fn read_output(term: Arc<Term>, mut reader: Box<dyn Read + Send>) {
    let mut chunk = vec![0u8; CHUNK];
    loop {
        {
            let mut s = term.lock();
            while !s.killed && s.attached.is_some() && s.end() - s.sent >= READ_AHEAD {
                s = term.cond.wait(s).unwrap_or_else(|e| e.into_inner());
            }
        }
        let n = match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                debug!("terminal output ended: {e}");
                break;
            }
        };
        {
            let mut s = term.lock();
            if s.killed {
                continue;
            }
            s.buf.extend(&chunk[..n]);
            // 断开着：只留最近的 KEEP 字节，程序照常运行
            if s.attached.is_none() && s.buf.len() > KEEP {
                let over = (s.buf.len() - KEEP) as u64;
                let to = s.start + over;
                s.drain_to(to);
            }
        }
        term.changed();
    }
    term.lock().eof = true;
    term.changed();
}

/// 写输入的线程
fn write_input(
    control: Arc<dyn PtyControl>,
    mut writer: Box<dyn Write + Send>,
    feed: std::sync::mpsc::Receiver<Feed>,
) {
    for f in feed {
        match f {
            Feed::Data(d) => {
                if let Err(e) = writer.write_all(&d).and_then(|()| writer.flush()) {
                    debug!("can't write to the terminal: {e}");
                    break;
                }
            }
            Feed::Resize(size) => {
                if let Err(e) = control.resize(size) {
                    debug!("can't resize the terminal: {e}");
                }
            }
        }
    }
}

/// 等程序退出的线程：退出之后最多等 [`DRAIN`] 把剩下的输出读完
fn wait_exit(term: Arc<Term>) {
    let code = term.control.wait();
    let mut s = term.lock();
    s.exit = Some(code);
    let deadline = std::time::Instant::now() + DRAIN;
    while !s.eof && !s.killed {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            break;
        }
        s = term
            .cond
            .wait_timeout(s, left)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
    s.done = true;
    drop(s);
    term.changed();
}

/// 被控端所有的终端（见模块说明）
pub struct TermHost {
    shells: Arc<dyn Shells>,
    terms: Mutex<HashMap<TermToken, Arc<Term>>>,
    me: Weak<TermHost>,
}

impl TermHost {
    pub fn new(shells: Arc<dyn Shells>) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            shells,
            terms: Mutex::default(),
            me: me.clone(),
        })
    }

    fn terms(&self) -> MutexGuard<'_, HashMap<TermToken, Arc<Term>>> {
        self.terms.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 结束所有终端（本机用户断开所有控制端、更换控制码：断线后留着的也不能再接回去）
    pub fn kill_all(&self) {
        let all: Vec<_> = self.terms().drain().map(|(_, t)| t).collect();
        if !all.is_empty() {
            info!(terminals = all.len(), "ending all remote terminals");
        }
        for t in all {
            t.kill();
        }
    }

    /// 现在有几个终端（开着的、断线后留着的）
    pub fn count(&self) -> usize {
        self.terms().len()
    }

    /// 一个终端会话的终端：控制端是 `controller`，消息发到 `out`
    pub fn session(
        self: &Arc<Self>,
        controller: PublicKey,
        session: u64,
        out: Outbox,
    ) -> SessionTerms {
        SessionTerms {
            host: self.clone(),
            controller,
            session,
            out: Some(out),
            open: HashMap::new(),
        }
    }

    fn remove(&self, t: &Term) {
        let mut terms = self.terms();
        if terms.get(&t.token).is_some_and(|x| std::ptr::eq(&**x, t)) {
            terms.remove(&t.token);
        }
    }

    /// 开一个新终端（三个线程都起来了），登记好
    async fn spawn(&self, controller: PublicKey, size: TermSize) -> Result<Arc<Term>, SpawnError> {
        if self.count() >= MAX_HOST_TERMINALS {
            return Err(SpawnError::new(TermError::TooMany));
        }
        let shells = self.shells.clone();
        let pty = tokio::task::spawn_blocking(move || shells.spawn(size.sanitized()))
            .await
            .map_err(SpawnError::failed)??;
        let (feed, feed_rx) = std::sync::mpsc::sync_channel(FEED_QUEUE);
        let term = Arc::new(Term {
            token: rand::random(),
            controller,
            control: pty.control.clone(),
            feed,
            state: Mutex::default(),
            cond: Condvar::new(),
            wake: Notify::new(),
        });
        let started = (|| {
            let t = term.clone();
            let reader = pty.reader;
            std::thread::Builder::new()
                .name("terminal-out".into())
                .spawn(move || read_output(t, reader))?;
            let (control, writer) = (pty.control.clone(), pty.writer);
            std::thread::Builder::new()
                .name("terminal-in".into())
                .spawn(move || write_input(control, writer, feed_rx))?;
            let t = term.clone();
            std::thread::Builder::new()
                .name("terminal-wait".into())
                .spawn(move || wait_exit(t))?;
            std::io::Result::Ok(())
        })();
        if let Err(e) = started {
            term.kill();
            return Err(SpawnError::failed(format!(
                "can't start the terminal's threads: {e}"
            )));
        }
        self.terms().insert(term.token, term.clone());
        Ok(term)
    }

    /// 断线后留着的、`controller` 开的终端（接回去）
    fn find(&self, token: &TermToken, controller: &PublicKey) -> Option<Arc<Term>> {
        self.terms()
            .get(token)
            .filter(|t| t.controller == *controller)
            .cloned()
    }

    /// 断开了：留 [`GRACE`]，没被接回去就结束它
    fn detached(&self, term: Arc<Term>, generation: u64) {
        let Some(me) = self.me.upgrade() else {
            term.kill();
            return;
        };
        let expire = async move {
            tokio::time::sleep(GRACE).await;
            if term.lock().generation == generation {
                info!("a detached remote terminal expired");
                term.kill();
                me.remove(&term);
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(rt) => drop(rt.spawn(expire)),
            Err(_) => warn!("no runtime to expire a detached terminal"),
        }
    }
}

/// 不是终端会话（或者这个被控端开不了终端）时回答控制端的请求：要开的告诉它开不了，别的不理
pub fn unavailable(out: &Outbox, req: &TermRequest) {
    if let TermRequest::Open { id, .. } = *req {
        let _ = out.send(&HostMsg::Terminal(Some(TermEvent::Failed {
            id,
            error: TermError::Unavailable,
            detail: None,
        })));
    }
}

/// 一个终端会话开的终端（见模块说明）
pub struct SessionTerms {
    host: Arc<TermHost>,
    controller: PublicKey,
    session: u64,
    /// 会话的发送端（[`SessionTerms::suspend`] 之后没有了）
    out: Option<Outbox>,
    /// 控制端分配的编号 → 终端、往控制端发它的输出的任务
    open: HashMap<u32, (Arc<Term>, Option<OwnedTask<()>>)>,
}

impl SessionTerms {
    /// 执行控制端的请求
    pub async fn handle(&mut self, req: TermRequest) {
        // 自己结束了的（程序退出了，告诉过控制端）不再算数
        self.open.retain(|_, (t, _)| !t.lock().killed);
        match req {
            TermRequest::Open { id, size, resume } => self.open_term(id, size, resume).await,
            TermRequest::Input { id, data } => {
                if let Some((t, _)) = self.open.get(&id)
                    && let Err(std::sync::mpsc::TrySendError::Full(_)) =
                        t.feed.try_send(Feed::Data(data))
                {
                    warn!(id, "the terminal isn't reading its input, dropped some");
                }
            }
            TermRequest::Resize { id, size } => {
                if let Some((t, _)) = self.open.get(&id) {
                    let _ = t.feed.try_send(Feed::Resize(size.sanitized()));
                }
            }
            TermRequest::Ack { id, offset } => {
                if let Some((t, _)) = self.open.get(&id) {
                    let a = self.attach(id);
                    let mut s = t.lock();
                    if s.attached_to(a) {
                        // 不能确认还没发的
                        let to = offset.min(s.sent);
                        s.drain_to(to);
                    }
                    drop(s);
                    t.changed();
                }
            }
            TermRequest::Close { id } => {
                if let Some((t, task)) = self.open.remove(&id) {
                    drop(task);
                    info!(
                        session_id = self.session,
                        id, "the controller closed a remote terminal"
                    );
                    t.kill();
                    self.host.remove(&t);
                }
            }
        }
    }

    fn attach(&self, id: u32) -> Attach {
        Attach {
            session: self.session,
            id,
        }
    }

    fn send(&self, e: TermEvent) {
        if let Some(out) = &self.out {
            let _ = out.send(&HostMsg::Terminal(Some(e)));
        }
    }

    fn fail(&self, id: u32, e: SpawnError) {
        warn!(id, error = ?e.error, detail = ?e.detail, "can't open a remote terminal");
        self.send(TermEvent::Failed {
            id,
            error: e.error,
            detail: e.detail,
        });
    }

    async fn open_term(&mut self, id: u32, size: TermSize, resume: Option<Resume>) {
        if self.out.is_none() {
            return;
        }
        if self.open.contains_key(&id) {
            return self.fail(
                id,
                SpawnError {
                    error: TermError::Unavailable,
                    detail: Some(format!("terminal {id} is already open")),
                },
            );
        }
        if self.open.len() >= MAX_TERMINALS {
            return self.fail(id, SpawnError::new(TermError::TooMany));
        }
        let (term, want) = match resume {
            Some(r) => match self.host.find(&r.token, &self.controller) {
                Some(t) => (t, Some(r.offset)),
                None => return self.fail(id, SpawnError::new(TermError::Expired)),
            },
            None => match self.host.spawn(self.controller, size).await {
                Ok(t) => (t, None),
                Err(e) => return self.fail(id, e),
            },
        };
        let a = self.attach(id);
        let offset = {
            let mut s = term.lock();
            if s.killed {
                drop(s);
                return self.fail(id, SpawnError::new(TermError::Expired));
            }
            // 接回来：从控制端收到的地方接着发（太早的已经丢了，从还留着的最早的开始；比读到的还晚的不对，从头）
            let from = match want {
                Some(w) if w <= s.end() => w.max(s.start),
                _ => s.start,
            };
            s.drain_to(from);
            s.sent = s.start;
            s.attached = Some(a);
            s.generation += 1;
            s.start
        };
        term.changed();
        if want.is_some() {
            // 接回来的终端可能还连在断掉之前的会话上（它还没发现断了）：从那边拿过来，大小按这边的
            let _ = term.feed.try_send(Feed::Resize(size.sanitized()));
            info!(
                session_id = self.session,
                id, offset, "a remote terminal was resumed"
            );
        } else {
            info!(session_id = self.session, id, "opened a remote terminal");
        }
        self.send(TermEvent::Opened {
            id,
            token: term.token,
            offset,
            resumed: want.is_some(),
        });
        let out = self.out.clone().expect("checked above");
        let task = OwnedTask(tokio::spawn(pump(term.clone(), self.host.clone(), out, a)));
        self.open.insert(id, (term, Some(task)));
    }

    /// 会话要结束了：停下发输出的任务（放开会话的发送端，写任务才能把排着的发完）。终端还留着，等 [`SessionTerms::end`]
    pub fn suspend(&mut self) {
        self.out = None;
        for (_, task) in self.open.values_mut() {
            task.take();
        }
    }

    /// 会话结束了：`normal`（控制端断开、本机用户断开了它）的马上结束，断掉的留着等它接回来
    pub fn end(mut self, normal: bool) {
        self.finish(normal);
    }

    fn finish(&mut self, normal: bool) {
        self.suspend();
        for (id, (term, _)) in self.open.drain() {
            let a = Attach {
                session: self.session,
                id,
            };
            let mut s = term.lock();
            // 已经被新的会话接走了：不关这边的事
            if !s.attached_to(a) {
                continue;
            }
            // 程序退出了、还没告诉控制端的也留着：接回来时补上剩下的输出和退出码
            if normal {
                drop(s);
                term.kill();
                self.host.remove(&term);
            } else {
                s.attached = None;
                s.generation += 1;
                // 发了没确认的下次从确认的地方重发
                s.sent = s.start;
                let generation = s.generation;
                drop(s);
                term.changed();
                info!(
                    session_id = self.session,
                    id, "keeping a remote terminal for the controller to resume"
                );
                self.host.detached(term, generation);
            }
        }
    }
}

impl Drop for SessionTerms {
    /// 会话的任务被中止了（与服务器的连接断了）：算断掉的，终端留着
    fn drop(&mut self) {
        self.finish(false);
    }
}

/// 把终端 `term` 的输出按窗口发给控制端（连在 `a` 上的时候），发完了、程序退出了就告诉控制端
async fn pump(term: Arc<Term>, host: Arc<TermHost>, out: Outbox, a: Attach) {
    loop {
        let woken = term.wake.notified();
        tokio::pin!(woken);
        woken.as_mut().enable();
        enum Step {
            Send(Vec<u8>, u64),
            Exit(Option<i32>),
            Wait,
        }
        let step = {
            let s = term.lock();
            if !s.attached_to(a) {
                return;
            }
            let end = s.end();
            let room = (s.start + WINDOW).saturating_sub(s.sent);
            if s.sent < end && room > 0 {
                let from = (s.sent - s.start) as usize;
                let n = ((end - s.sent).min(room) as usize).min(CHUNK);
                let data: Vec<u8> = s.buf.range(from..from + n).copied().collect();
                Step::Send(data, s.sent)
            } else if s.done && s.sent == end {
                Step::Exit(s.exit.flatten())
            } else {
                Step::Wait
            }
        };
        match step {
            Step::Send(data, at) => {
                let n = data.len() as u64;
                match out.send(&HostMsg::Terminal(Some(TermEvent::Output {
                    id: a.id,
                    data,
                }))) {
                    Ok(()) => {
                        let mut s = term.lock();
                        if s.attached_to(a) && s.sent == at {
                            s.sent += n;
                        }
                        drop(s);
                        // 读线程可能在等发出去
                        term.cond.notify_all();
                    }
                    Err(SendError::Full) => tokio::time::sleep(FULL_RETRY).await,
                    Err(e) => {
                        debug!(id = a.id, "stopped sending a terminal's output: {e}");
                        return;
                    }
                }
            }
            Step::Exit(code) => {
                info!(id = a.id, ?code, "a remote terminal exited");
                let _ = out.send(&HostMsg::Terminal(Some(TermEvent::Exited {
                    id: a.id,
                    code,
                })));
                term.kill();
                host.remove(&term);
                return;
            }
            Step::Wait => woken.await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::queue::{self, LaneReceiver};
    use airhand_proto::framing;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// 假的伪终端：写进去的原样回显（像打开了回显的终端），关掉 / 结束时读到结尾
    struct Echo {
        exited: Mutex<Option<Option<i32>>>,
        cond: Condvar,
        sizes: Mutex<Vec<TermSize>>,
        killed: AtomicBool,
    }

    impl Echo {
        fn exit(&self, code: Option<i32>) {
            *self.exited.lock().unwrap() = Some(code);
            self.cond.notify_all();
        }
    }

    impl PtyControl for Echo {
        fn resize(&self, size: TermSize) -> std::io::Result<()> {
            self.sizes.lock().unwrap().push(size);
            Ok(())
        }
        fn wait(&self) -> Option<i32> {
            let mut e = self.exited.lock().unwrap();
            loop {
                if let Some(c) = *e {
                    return c;
                }
                e = self.cond.wait(e).unwrap();
            }
        }
        fn kill(&self) {
            self.killed.store(true, Ordering::SeqCst);
            self.exit(None);
        }
    }

    /// 管道：写端写进去的，读端读出来；程序退出了读端读到结尾
    struct Pipe {
        data: Mutex<(VecDeque<u8>, bool)>,
        cond: Condvar,
    }

    struct PipeReader(Arc<Pipe>);
    impl Read for PipeReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let mut d = self.0.data.lock().unwrap();
            loop {
                if !d.0.is_empty() {
                    let n = buf.len().min(d.0.len());
                    for (i, b) in d.0.drain(..n).enumerate() {
                        buf[i] = b;
                    }
                    return Ok(n);
                }
                if d.1 {
                    return Ok(0);
                }
                d = self.0.cond.wait(d).unwrap();
            }
        }
    }

    struct PipeWriter(Arc<Pipe>);
    impl Write for PipeWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.data.lock().unwrap().0.extend(buf);
            self.0.cond.notify_all();
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct Fakes {
        spawned: AtomicUsize,
        last: Mutex<Option<(Arc<Echo>, Arc<Pipe>)>>,
    }

    impl Shells for Fakes {
        fn spawn(&self, size: TermSize) -> Result<Pty, SpawnError> {
            self.spawned.fetch_add(1, Ordering::SeqCst);
            let echo = Arc::new(Echo {
                exited: Mutex::default(),
                cond: Condvar::new(),
                sizes: Mutex::new(vec![size]),
                killed: AtomicBool::new(false),
            });
            let pipe = Arc::new(Pipe {
                data: Mutex::default(),
                cond: Condvar::new(),
            });
            *self.last.lock().unwrap() = Some((echo.clone(), pipe.clone()));
            // 程序退出了：读端读到结尾
            let (e, p) = (echo.clone(), pipe.clone());
            std::thread::spawn(move || {
                e.wait();
                p.data.lock().unwrap().1 = true;
                p.cond.notify_all();
            });
            Ok(Pty {
                reader: Box::new(PipeReader(pipe.clone())),
                writer: Box::new(PipeWriter(pipe)),
                control: echo,
            })
        }
    }

    impl Fakes {
        fn last(&self) -> (Arc<Echo>, Arc<Pipe>) {
            self.last.lock().unwrap().clone().unwrap()
        }
    }

    const KEY: PublicKey = [5; 32];

    fn events(rx: &mut LaneReceiver) -> Vec<TermEvent> {
        std::iter::from_fn(|| rx.try_recv())
            .filter_map(
                |b| match framing::decode_known(&b[framing::PREFIX..]).unwrap() {
                    HostMsg::Terminal(Some(e)) => Some(e),
                    _ => None,
                },
            )
            .collect()
    }

    /// 等到收到满足 `f` 的事件，返回之前收到的全部
    async fn until(rx: &mut LaneReceiver, f: impl Fn(&TermEvent) -> bool) -> Vec<TermEvent> {
        let mut all = Vec::new();
        for _ in 0..500 {
            all.extend(events(rx));
            if all.iter().any(&f) {
                return all;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("didn't get the event: {all:?}");
    }

    fn output(events: &[TermEvent]) -> Vec<u8> {
        events
            .iter()
            .flat_map(|e| match e {
                TermEvent::Output { data, .. } => data.clone(),
                _ => Vec::new(),
            })
            .collect()
    }

    fn open(id: u32) -> TermRequest {
        TermRequest::Open {
            id,
            size: TermSize {
                cols: 100,
                rows: 30,
            },
            resume: None,
        }
    }

    #[tokio::test]
    async fn input_echoes_and_exit_is_reported_after_the_output() {
        let fakes = Arc::new(Fakes::default());
        let host = TermHost::new(fakes.clone());
        let (out, mut rx, _bulk) = queue::channel();
        let mut terms = host.session(KEY, 1, out);
        terms.handle(open(1)).await;
        let got = until(&mut rx, |e| matches!(e, TermEvent::Opened { .. })).await;
        assert!(matches!(
            got[..],
            [TermEvent::Opened {
                id: 1,
                offset: 0,
                resumed: false,
                ..
            }]
        ));
        terms
            .handle(TermRequest::Input {
                id: 1,
                data: b"hello".to_vec(),
            })
            .await;
        terms
            .handle(TermRequest::Resize {
                id: 1,
                size: TermSize { cols: 0, rows: 9 },
            })
            .await;
        let got = until(&mut rx, |e| matches!(e, TermEvent::Output { .. })).await;
        assert_eq!(output(&got), b"hello");
        let (echo, _) = fakes.last();
        echo.exit(Some(3));
        let got = until(&mut rx, |e| matches!(e, TermEvent::Exited { .. })).await;
        assert!(matches!(
            got[..],
            [TermEvent::Exited {
                id: 1,
                code: Some(3)
            }]
        ));
        assert_eq!(
            *echo.sizes.lock().unwrap(),
            [
                TermSize {
                    cols: 100,
                    rows: 30
                },
                TermSize { cols: 1, rows: 9 }
            ]
        );
        // 退出了的不再算数：同一个编号可以再开
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(host.count(), 0);
        terms.handle(open(1)).await;
        until(&mut rx, |e| matches!(e, TermEvent::Opened { .. })).await;
        terms.end(true);
        assert!(fakes.last().0.killed.load(Ordering::SeqCst));
        assert_eq!(host.count(), 0);
    }

    /// 发出去、没确认的不超过窗口；确认了接着发
    #[tokio::test]
    async fn output_waits_for_acknowledgements() {
        let fakes = Arc::new(Fakes::default());
        let host = TermHost::new(fakes.clone());
        let (out, mut rx, _bulk) = queue::channel();
        let mut terms = host.session(KEY, 1, out);
        terms.handle(open(1)).await;
        let total = 3 * WINDOW as usize;
        let (_, pipe) = fakes.last();
        pipe.data
            .lock()
            .unwrap()
            .0
            .extend(std::iter::repeat_n(7u8, total));
        pipe.cond.notify_all();
        let mut got = 0usize;
        let mut acked = 0u64;
        let mut idle = 0;
        for _ in 0..5000 {
            let n = output(&events(&mut rx)).len();
            got += n;
            assert!(
                got as u64 - acked <= WINDOW,
                "{got} sent, {acked} acknowledged"
            );
            if got == total {
                break;
            }
            if n > 0 {
                idle = 0;
                continue;
            }
            // 好一会儿什么也不发了：窗口满了，确认一下
            idle += 1;
            if idle >= 3 && got as u64 > acked {
                acked = got as u64;
                terms
                    .handle(TermRequest::Ack {
                        id: 1,
                        offset: acked,
                    })
                    .await;
                idle = 0;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert_eq!(got, total);
        terms.end(true);
    }

    /// 会话断掉了：终端留着，断开期间的输出也留着；同一个控制端带着凭证接回来，从它收到的地方接着发。
    /// 别的控制端接不回去；正常结束的会话马上结束终端
    #[tokio::test]
    async fn a_dropped_session_can_be_resumed_by_the_same_controller() {
        let fakes = Arc::new(Fakes::default());
        let host = TermHost::new(fakes.clone());
        let (out, mut rx, _bulk) = queue::channel();
        let mut terms = host.session(KEY, 1, out);
        terms.handle(open(1)).await;
        let got = until(&mut rx, |e| matches!(e, TermEvent::Opened { .. })).await;
        let TermEvent::Opened { token, .. } = got[0] else {
            unreachable!()
        };
        terms
            .handle(TermRequest::Input {
                id: 1,
                data: b"abc".to_vec(),
            })
            .await;
        let got = until(&mut rx, |e| matches!(e, TermEvent::Output { .. })).await;
        assert_eq!(output(&got), b"abc");
        // 控制端只收到了 "ab"（"c" 在路上丢了），然后断了
        drop(terms);
        assert_eq!(host.count(), 1);
        let (_, pipe) = fakes.last();
        PipeWriter(pipe.clone()).write_all(b"def").unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;

        let resume = |token, offset| TermRequest::Open {
            id: 4,
            size: TermSize { cols: 50, rows: 10 },
            resume: Some(Resume { token, offset }),
        };
        // 别的控制端：接不回去
        let (out2, mut rx2, _bulk2) = queue::channel();
        let mut other = host.session([6; 32], 2, out2);
        other.handle(resume(token, 2)).await;
        let got = until(&mut rx2, |e| matches!(e, TermEvent::Failed { .. })).await;
        assert!(matches!(
            got[..],
            [TermEvent::Failed {
                id: 4,
                error: TermError::Expired,
                ..
            }]
        ));
        // 同一个控制端
        let (out3, mut rx3, _bulk3) = queue::channel();
        let mut again = host.session(KEY, 3, out3);
        again.handle(resume(token, 2)).await;
        let got = until(&mut rx3, |e| matches!(e, TermEvent::Output { .. })).await;
        assert!(matches!(
            got[0],
            TermEvent::Opened {
                id: 4,
                offset: 2,
                resumed: true,
                ..
            }
        ));
        assert_eq!(output(&got), b"cdef");
        assert_eq!(fakes.spawned.load(Ordering::SeqCst), 1);
        // 控制端正常断开：终端结束
        again.end(true);
        assert!(fakes.last().0.killed.load(Ordering::SeqCst));
        assert_eq!(host.count(), 0);
        other.end(true);
    }

    /// 断开期间输出太多：只留最近的 KEEP 字节，接回来时从留着的最早的地方开始（比要的晚：中间丢了）
    #[tokio::test]
    async fn a_long_absence_keeps_only_the_latest_output() {
        let fakes = Arc::new(Fakes::default());
        let host = TermHost::new(fakes.clone());
        let (out, mut rx, _bulk) = queue::channel();
        let mut terms = host.session(KEY, 1, out);
        terms.handle(open(1)).await;
        let got = until(&mut rx, |e| matches!(e, TermEvent::Opened { .. })).await;
        let TermEvent::Opened { token, .. } = got[0] else {
            unreachable!()
        };
        drop(terms);
        let (_, pipe) = fakes.last();
        let total = KEEP + 1000;
        PipeWriter(pipe.clone())
            .write_all(&vec![1u8; total])
            .unwrap();
        for _ in 0..200 {
            if pipe.data.lock().unwrap().0.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        let (out, mut rx, _bulk) = queue::channel();
        let mut again = host.session(KEY, 2, out);
        again
            .handle(TermRequest::Open {
                id: 1,
                size: TermSize::default(),
                resume: Some(Resume { token, offset: 0 }),
            })
            .await;
        let got = until(&mut rx, |e| matches!(e, TermEvent::Opened { .. })).await;
        assert!(matches!(
            got[0],
            TermEvent::Opened {
                offset: 1000,
                resumed: true,
                ..
            }
        ));
        // 踢人：断线后留着的也结束
        drop(again);
        assert_eq!(host.count(), 1);
        host.kill_all();
        assert_eq!(host.count(), 0);
        assert!(fakes.last().0.killed.load(Ordering::SeqCst));
    }

    /// 一个会话最多开 MAX_TERMINALS 个；编号重复的不开
    #[tokio::test]
    async fn limits() {
        let fakes = Arc::new(Fakes::default());
        let host = TermHost::new(fakes.clone());
        let (out, mut rx, _bulk) = queue::channel();
        let mut terms = host.session(KEY, 1, out);
        for id in 0..MAX_TERMINALS as u32 {
            terms.handle(open(id)).await;
        }
        terms.handle(open(0)).await;
        terms.handle(open(99)).await;
        let got = until(&mut rx, |e| {
            matches!(
                e,
                TermEvent::Failed {
                    id: 99,
                    error: TermError::TooMany,
                    ..
                }
            )
        })
        .await;
        assert!(got.iter().any(|e| matches!(
            e,
            TermEvent::Failed {
                id: 0,
                error: TermError::Unavailable,
                ..
            }
        )));
        assert_eq!(fakes.spawned.load(Ordering::SeqCst), MAX_TERMINALS);
        terms.end(false);
        assert_eq!(host.count(), MAX_TERMINALS);
        host.kill_all();
    }
}
