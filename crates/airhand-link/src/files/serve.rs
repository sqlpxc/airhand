//! 给的一方（见 [`super`]）：公告本机剪贴板里的文件，回答列表，按取的一方给的额度把文件写进文件通道。
//!
//! 一次取用一个任务：打开文件（核对大小、修改时间），挑一条路（直连通着就走直连；只能走中转时，第一次要经中转发
//! 这个公告里的东西之前先算整个公告有多大，超过服务器的上限就回答 [`FileError::TooLarge`]），开一条文件通道上的帧流，
//! 一帧一帧加密写进去。取的一方取消了、读不下去了，就 reset 这条流（[`reset::CANCELLED`] / [`reset::SOURCE`]）。

use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use airhand_proto::SessionLane;
use airhand_proto::files::{
    CHUNK, FileEntry, FileError, FileKind, FileMsg, MAX_OFFER, MAX_SERVING, MAX_TREE, PAGE, reset,
    valid_path,
};
use airhand_proto::framing::PREFIX;
use airhand_proto::handshake::SEAL_OVERHEAD;
use bytes::Bytes;
use quinn::{SendStream, VarInt, WriteError};
use tokio::sync::{OnceCell, Semaphore, watch};
use tokio::task::AbortHandle;
use tracing::debug;

use super::send::{SendState, Tracking};
use super::{Inner, Provider, RemoteFile, RemoteOffer, matches_offered_root};
use crate::lanes::open_lane;

mod pacing;

/// 最多留着这么多个本端的公告（最新的和之前的：对方可能还在从之前的那个复制）
const KEEP_OFFERS: usize = 2;
/// 一个公告最多记着这么多棵列过的树（分页用）
const KEEP_TREES: usize = 8;
/// 一页列表最多这么多字节（估计的，远小于大块通道的上限）
const PAGE_BYTES: usize = 1 << 20;
/// 写一帧最多等这么久（额度之内还写不进去，就是连接出问题了）
const WRITE_TIMEOUT: Duration = Duration::from_secs(60);

/// 本端给的东西
#[derive(Default)]
pub(super) struct Local {
    next_clip: u32,
    offers: VecDeque<Arc<Offer>>,
    /// 最近一次取用的编号（必须递增，见 `airhand_proto::files`）
    last_fetch: Option<u32>,
    serving: HashMap<u32, Serving>,
    /// Shared across ranges (and simultaneous reads) on this manager session.
    pacer: Option<Arc<Mutex<pacing::Pacer>>>,
}

/// A normal request keeps its negotiated EOF even if the route changes.
/// An explicitly direct request instead runs to EOF and may never use relay.
pub(super) fn range_end(inner: &Inner, offset: u64, size: u64) -> u64 {
    match inner.segment_limit() {
        Some(n) if n > 0 => offset.saturating_add(n).min(size),
        _ => size,
    }
}

/// Additional application pacing in bytes per second, when active.
pub(super) fn rate_limit(inner: &Inner) -> Option<u64> {
    let pacer = inner.local.lock().unwrap().pacer.clone()?;
    pacer.lock().unwrap().rate_limit()
}

/// A forwarded selection is never interpreted as a path on the controller.
/// Its reads are asynchronous, so even a stalled peer holds no blocking worker.
pub(super) enum Source {
    Local(Arc<dyn Provider>),
    Forward(RemoteOffer),
}

/// 本端的一个公告
pub(super) struct Offer {
    clip: u32,
    pub(super) source: Source,
    tracking: Option<Tracking>,
    items: Vec<FileEntry>,
    /// 整个公告不超过中转的上限（第一次要经中转发时才算，见模块说明）
    relay_ok: OnceCell<bool>,
    /// 列过的树（分页时接着用）
    trees: Mutex<VecDeque<Tree>>,
    listings: Arc<Semaphore>,
    pub(super) revoked: watch::Sender<bool>,
    // Only allocated for forwarding: keep metadata that B actually offered,
    // independently of the last few directory pages in the listing cache.
    forwarded: Option<tokio::sync::Mutex<ForwardIndex>>,
}

#[derive(Default)]
struct ForwardIndex {
    files: HashMap<Vec<String>, (u64, Option<u64>)>,
    bytes: usize,
}

impl ForwardIndex {
    fn remember(&mut self, root: &[String], entries: &[FileEntry]) -> Result<(), FileError> {
        for entry in entries.iter().filter(|e| e.kind == FileKind::File) {
            let path = [root, &entry.path].concat();
            if self.files.contains_key(&path) {
                continue;
            }
            let cost = path
                .iter()
                .map(|s| s.len() + size_of::<String>())
                .sum::<usize>();
            if self.files.len() >= MAX_TREE || self.bytes + cost > 32 * 1024 * 1024 {
                return Err(FileError::TooMany);
            }
            self.bytes += cost;
            self.files.insert(path, (entry.size, entry.mtime));
        }
        Ok(())
    }
}

/// 列过的一棵树：路径、是不是整棵树、列表
type Tree = (Vec<String>, bool, Arc<Vec<FileEntry>>);

/// 正在给的一次取用
struct Serving {
    clip: u32,
    credit: watch::Sender<u64>,
    cancel: watch::Sender<bool>,
    task: AbortHandle,
}

/// 取的一方要取什么（[`FileMsg::Fetch`]）
pub(super) struct Request {
    pub fetch: u32,
    pub clip: u32,
    pub path: Vec<String>,
    pub offset: u64,
    pub size: u64,
    pub mtime: Option<u64>,
    pub until: u64,
    pub direct: bool,
}

pub(super) fn offer(
    inner: &Arc<Inner>,
    source: Source,
    png: bool,
    tracking: Option<Tracking>,
) -> Option<u32> {
    if inner.is_closed() {
        return None;
    }
    let mut items = match &source {
        Source::Local(provider) => provider.items(),
        Source::Forward(copy) => copy.items().to_vec(),
    };
    if inner.manager.get().is_some()
        && (items.len() > MAX_OFFER || encoded_len(&items) > airhand_proto::MAX_BULK_MSG / 2)
    {
        return None;
    }
    items.truncate(MAX_OFFER);
    // 公告是一条大块通道上的消息：太长的（成千上万个很长的名字）去掉后面的
    let budget = airhand_proto::MAX_BULK_MSG / 2;
    while !items.is_empty() && encoded_len(&items) > budget {
        items.truncate(items.len() * 3 / 4);
    }
    if items.is_empty() {
        return None;
    }
    let clip = {
        let mut l = inner.local.lock().unwrap();
        if inner.is_closed() {
            return None;
        }
        // A new local copy replaces the panel's selection. Don't leave
        // a hidden file grant in the ordinary clipboard's two-offer cache.
        revoke_send(inner, &mut l, None);
        l.next_clip = l.next_clip.wrapping_add(1).max(1);
        let clip = l.next_clip;
        l.offers.push_back(Arc::new(Offer {
            clip,
            forwarded: matches!(source, Source::Forward(_)).then(Default::default),
            source,
            tracking: tracking.clone(),
            items: items.clone(),
            relay_ok: OnceCell::new(),
            trees: Mutex::default(),
            listings: Arc::new(Semaphore::new(MAX_SERVING)),
            revoked: watch::Sender::new(false),
        }));
        while l.offers.len() > KEEP_OFFERS {
            if let Some(old) = l.offers.pop_front() {
                old.revoke();
            }
        }
        inner.pending.send_replace(Some(clip));
        clip
    };
    debug!(clip, items = items.len(), "offering clipboard files");
    let message = FileMsg::Offer { clip, items, png };
    if tracking.is_some() || inner.manager.get().is_some() {
        // A deferred retry could overwrite another copy after cancellation.
        // The picker can report a full queue and let the user explicitly retry.
        if !inner.peer.send(message) {
            revoke_clip(inner, clip);
            return None;
        }
    } else {
        inner.send(message);
    }
    Some(clip)
}

pub(super) fn encoded_len(items: &[FileEntry]) -> usize {
    items
        .iter()
        .map(|i| {
            24 + i.path.iter().map(String::len).sum::<usize>()
                + i.target.as_ref().map_or(0, String::len)
        })
        .sum()
}

pub(super) fn withdraw(inner: &Arc<Inner>) {
    let mut local = inner.local.lock().unwrap();
    revoke_send(inner, &mut local, None);
    inner.pending.send_replace(None);
}

/// The remote clipboard now contains something else. A paste already in
/// progress may keep pulling, but a waiting offer is no longer actionable.
pub(super) fn supersede_pending(inner: &Inner) {
    let mut local = inner.local.lock().unwrap();
    if local
        .offers
        .back()
        .and_then(|o| o.tracking.as_ref())
        .is_some_and(|t| t.lock().unwrap().progress().state == SendState::Waiting)
    {
        revoke_send(inner, &mut local, None);
    }
}

pub(super) fn cancel_send(inner: &Inner, tracking: &Tracking) {
    revoke_send(inner, &mut inner.local.lock().unwrap(), Some(tracking));
}

fn revoke_send(inner: &Inner, local: &mut Local, expected: Option<&Tracking>) {
    let Some(index) = local.offers.iter().position(|o| {
        o.tracking
            .as_ref()
            .is_some_and(|t| expected.is_none_or(|e| Arc::ptr_eq(t, e)))
    }) else {
        return;
    };
    remove_offer(inner, local, index);
}

pub(super) fn revoke_clip(inner: &Inner, clip: u32) {
    let mut local = inner.local.lock().unwrap();
    if let Some(index) = local.offers.iter().position(|o| o.clip == clip) {
        remove_offer(inner, &mut local, index);
    }
}

fn remove_offer(inner: &Inner, local: &mut Local, index: usize) {
    let offer = local.offers.remove(index).unwrap();
    offer.revoke();
    inner.pending.send_if_modified(|pending| {
        if *pending != Some(offer.clip) {
            return false;
        }
        *pending = None;
        true
    });
    local.serving.retain(|&fetch, task| {
        if task.clip != offer.clip {
            return true;
        }
        task.stop(inner, fetch);
        false
    });
}

/// 在仍保留的公告里找允许这次列目录或读文件的顶层项。
pub(super) fn find(
    inner: &Inner,
    clip: u32,
    path: &[String],
    kind: FileKind,
) -> Result<Arc<Offer>, FileError> {
    if !valid_path(path) {
        return Err(FileError::Invalid);
    }
    let l = inner.local.lock().unwrap();
    let offer = l
        .offers
        .iter()
        .find(|o| o.clip == clip)
        .ok_or(FileError::Expired)?;
    if !offer
        .items
        .iter()
        .any(|i| matches_offered_root(i, path, kind))
    {
        return Err(FileError::NotFound);
    }
    Ok(offer.clone())
}

pub(super) fn list(
    inner: &Arc<Inner>,
    req: u32,
    clip: u32,
    path: Vec<String>,
    recursive: bool,
    cursor: u32,
) {
    let offer = match find(inner, clip, &path, FileKind::Dir) {
        Ok(o) => o,
        Err(e) => return inner.send(listing_error(req, e)),
    };
    let Ok(permit) = offer.listings.clone().try_acquire_owned() else {
        return inner.send(listing_error(req, FileError::Busy));
    };
    let inner = inner.clone();
    inner.rt.clone().spawn(async move {
        let _permit = permit;
        let mut revoked = offer.revoked.subscribe();
        let tree = tokio::select! {
            biased;
            _ = revoked.wait_for(|v| *v) => return inner.send(listing_error(req, FileError::Expired)),
            result = offer.tree(&path, recursive) => result,
        };
        if !inner
            .local
            .lock()
            .unwrap()
            .offers
            .iter()
            .any(|o| Arc::ptr_eq(o, &offer))
        {
            return inner.send(listing_error(req, FileError::Expired));
        }
        let msg = match tree {
            Ok(all) => page(req, &all, cursor as usize),
            Err(e) => listing_error(req, e),
        };
        inner.send(msg);
    });
}

fn listing_error(req: u32, error: FileError) -> FileMsg {
    FileMsg::Listing {
        req,
        entries: Vec::new(),
        next: None,
        error: Some(error),
    }
}

/// 从第 `cursor` 项开始的一页（[`PAGE`] 项、大约 [`PAGE_BYTES`] 字节以内）
fn page(req: u32, all: &[FileEntry], cursor: usize) -> FileMsg {
    let rest = all.get(cursor..).unwrap_or_default();
    let mut bytes = 0;
    let n = rest
        .iter()
        .take(PAGE)
        .take_while(|e| {
            bytes += 32
                + e.path.iter().map(|p| p.len() + 2).sum::<usize>()
                + e.target.as_ref().map_or(0, String::len);
            bytes <= PAGE_BYTES
        })
        .count()
        .max(rest.len().min(1));
    let end = cursor + n;
    FileMsg::Listing {
        req,
        entries: rest[..n].to_vec(),
        next: (end < all.len()).then_some(end as u32),
        error: None,
    }
}

impl Offer {
    fn revoke(&self) {
        self.revoked.send_replace(true);
        if let Some(tracking) = &self.tracking {
            tracking.lock().unwrap().revoke();
        }
    }

    /// Ask the source for the whole tree in pages, not one RTT per folder.
    async fn tree(
        &self,
        path: &[String],
        recursive: bool,
    ) -> Result<Arc<Vec<FileEntry>>, FileError> {
        if let Source::Forward(copy) = &self.source
            && !copy.is_current()
        {
            return Err(FileError::Expired);
        }
        // One upstream enumeration per miss, including concurrent requests
        // for the same page and a simultaneous whole-offer quota check.
        let mut index = match &self.forwarded {
            Some(index) => Some(index.lock().await),
            None => None,
        };
        let cached = self
            .trees
            .lock()
            .unwrap()
            .iter()
            .find(|(p, r, _)| p == path && *r == recursive)
            .map(|(_, _, t)| t.clone());
        if let Some(t) = cached {
            return Ok(t);
        }
        let all = match &self.source {
            Source::Local(provider) => {
                let provider = provider.clone();
                let root = path.to_vec();
                tokio::task::spawn_blocking(move || {
                    if recursive {
                        walk(&*provider, &root, None).map(|(tree, _)| tree)
                    } else {
                        provider.read_dir(&root)
                    }
                })
                .await
                .map_err(|_| FileError::Io)??
            }
            Source::Forward(copy) => {
                let entries = copy.list(path, recursive).await?;
                if entries.iter().any(|e| {
                    !valid_path(&e.path)
                        || (!recursive && e.path.len() != 1)
                        || path.len() + e.path.len() > airhand_proto::files::MAX_DEPTH
                }) {
                    return Err(FileError::Invalid);
                }
                if let Some(index) = &mut index {
                    index.remember(path, &entries)?;
                }
                entries
            }
        };
        let all = Arc::new(all);
        let mut trees = self.trees.lock().unwrap();
        trees.push_back((path.to_vec(), recursive, all.clone()));
        while trees.len() > KEEP_TREES
            || (trees.len() > 1 && trees.iter().map(|(_, _, t)| t.len()).sum::<usize>() > MAX_TREE)
        {
            trees.pop_front();
        }
        Ok(all)
    }

    /// Each hop enforces its own whole-offer limit. Concurrent file reads
    /// share one size check; directory metadata is reused on the forwarding hop.
    pub(super) async fn within(&self, limit: u64) -> Result<bool, FileError> {
        self.relay_ok
            .get_or_try_init(|| async {
                let mut remaining = limit;
                for item in &self.items {
                    let Some(rest) = remaining.checked_sub(item.size) else {
                        return Ok(false);
                    };
                    remaining = rest;
                    if item.kind == FileKind::Dir {
                        match &self.source {
                            Source::Local(provider) => {
                                let provider = provider.clone();
                                let path = item.path.clone();
                                let size = tokio::task::spawn_blocking(move || {
                                    walk(&*provider, &path, Some(remaining)).map(|(_, size)| size)
                                })
                                .await
                                .map_err(|_| FileError::Io)??;
                                let Some(rest) = remaining.checked_sub(size) else {
                                    return Ok(false);
                                };
                                remaining = rest;
                            }
                            Source::Forward(_) => {
                                for entry in self.tree(&item.path, true).await?.iter() {
                                    let Some(rest) = remaining.checked_sub(entry.size) else {
                                        return Ok(false);
                                    };
                                    remaining = rest;
                                }
                            }
                        }
                    }
                }
                Ok(true)
            })
            .await
            .copied()
    }
}

/// 整棵树（路径相对 `root`，先浅后深，每个目录里按 [`Provider::read_dir`] 的先后）和其中文件的总大小。
/// 链接不跟随。超过 [`MAX_TREE`] 项是 [`FileError::TooMany`]；给了 `budget` 时总大小超过它就停下（返回到那时为止的）
fn walk(
    provider: &dyn Provider,
    root: &[String],
    budget: Option<u64>,
) -> Result<(Vec<FileEntry>, u64), FileError> {
    let mut out = Vec::new();
    let mut total = 0u64;
    let mut dirs: VecDeque<Vec<String>> = VecDeque::from([Vec::new()]);
    while let Some(rel) = dirs.pop_front() {
        let mut full = root.to_vec();
        full.extend(rel.iter().cloned());
        for e in provider.read_dir(&full)? {
            let mut path = rel.clone();
            path.extend(e.path);
            if e.kind == FileKind::Dir {
                if path.len() + root.len() < airhand_proto::files::MAX_DEPTH {
                    dirs.push_back(path.clone());
                } else {
                    continue;
                }
            }
            total = total.checked_add(e.size).ok_or(FileError::TooLarge)?;
            out.push(FileEntry { path, ..e });
            if out.len() > MAX_TREE {
                return Err(FileError::TooMany);
            }
            if budget.is_some_and(|b| total > b) {
                return Ok((out, total));
            }
        }
    }
    Ok((out, total))
}

pub(super) fn fetch(inner: &Arc<Inner>, req: Request) {
    let fetch = req.fetch;
    let started = (|| {
        {
            let mut l = inner.local.lock().unwrap();
            // 同一把密钥不能加密两份内容：编号必须递增
            if l.last_fetch.is_some_and(|last| fetch <= last) {
                return Err(FileError::Invalid);
            }
            l.last_fetch = Some(fetch);
            if l.serving.len() >= MAX_SERVING {
                return Err(FileError::Busy);
            }
        }
        let offer = find(inner, req.clip, &req.path, FileKind::File)?;
        if req.offset > req.size || (req.direct && !inner.stream_extensions()) {
            return Err(FileError::Invalid);
        }
        let (credit, credit_rx) = watch::channel(req.until);
        let (cancel, cancel_rx) = watch::channel(false);
        // 拿着锁开任务、登记：任务结束时才删得掉自己（很快就结束的任务不会留下一个删不掉的登记）
        let mut l = inner.local.lock().unwrap();
        if !l.offers.iter().any(|o| Arc::ptr_eq(o, &offer)) {
            return Err(FileError::Expired);
        }
        let clip = req.clip;
        if let Some(t) = &offer.tracking {
            t.lock().unwrap().start();
        }
        let task = inner
            .rt
            .spawn(serve_one(inner.clone(), offer, req, credit_rx, cancel_rx));
        l.serving.insert(
            fetch,
            Serving {
                clip,
                credit,
                cancel,
                task: task.abort_handle(),
            },
        );
        Ok(())
    })();
    if let Err(error) = started {
        debug!(fetch, ?error, "refusing a file fetch");
        inner.send(FileMsg::Failed { fetch, error });
    }
}

/// 正在给的有几个（测试用）
#[cfg(test)]
pub(super) fn serving(inner: &Inner) -> usize {
    inner.local.lock().unwrap().serving.len()
}

pub(super) fn credit(inner: &Inner, fetch: u32, until: u64) {
    if let Some(s) = inner.local.lock().unwrap().serving.get(&fetch) {
        s.credit.send_if_modified(|u| {
            let more = until > *u;
            if more {
                *u = until;
            }
            more
        });
    }
}

pub(super) fn cancel(inner: &Inner, fetch: u32) {
    if let Some(s) = inner.local.lock().unwrap().serving.get(&fetch) {
        s.cancel.send_replace(true);
    }
}

impl Serving {
    fn stop(&self, inner: &Inner, fetch: u32) {
        self.cancel.send_replace(true);
        self.task.abort();
        if !*inner.closed.borrow() {
            // A reader can be waiting for the first byte, before any QUIC
            // stream exists to reset. Only send the id and terminal status.
            inner.peer.send(FileMsg::Failed {
                fetch,
                error: FileError::Expired,
            });
        }
    }
}

pub(super) fn close(inner: &Inner) {
    let mut l = inner.local.lock().unwrap();
    for (fetch, s) in l.serving.drain() {
        s.stop(inner, fetch);
    }
    for offer in l.offers.drain(..) {
        offer.revoke();
    }
}

/// 一次取用为什么停下
#[derive(Debug)]
enum Stop {
    /// 取的一方取消了
    Cancelled,
    /// 给不了（原因告诉取的一方）
    Failed(FileError),
    /// 对方（或者中转）叫停了这条流
    Stopped(VarInt),
    /// 连接出了问题
    Broken,
}

impl From<FileError> for Stop {
    fn from(e: FileError) -> Self {
        Stop::Failed(e)
    }
}

/// 一次取用（见模块说明）
async fn serve_one(
    inner: Arc<Inner>,
    offer: Arc<Offer>,
    req: Request,
    mut credit: watch::Receiver<u64>,
    mut cancel: watch::Receiver<bool>,
) {
    let fetch = req.fetch;
    let name = req.path.last().cloned().unwrap_or_default();
    let mut stream: Option<SendStream> = None;
    let r = tokio::select! {
        r = send_file(&inner, &offer, &req, &mut credit, &mut stream) => r,
        _ = cancel.wait_for(|c| *c) => Err(Stop::Cancelled),
    };
    let code = |c: u32| VarInt::from_u32(c);
    let error = match &r {
        Ok(()) => None,
        // The manager's reader retries transient errors from its last
        // position. Do not retire its upload grant ahead of that retry.
        Err(Stop::Broken | Stop::Failed(FileError::Closed | FileError::Busy))
            if inner.manager.get().is_some() =>
        {
            None
        }
        Err(Stop::Cancelled) => Some(SendState::Cancelled),
        Err(Stop::Failed(e)) => Some(SendState::Failed(*e)),
        Err(Stop::Stopped(c)) if *c == code(reset::RELAY_LIMIT) => {
            Some(SendState::Failed(FileError::TooLarge))
        }
        Err(Stop::Stopped(_)) if inner.manager.get().is_some() => None,
        Err(_) => Some(SendState::Failed(FileError::Closed)),
    };
    match r {
        Ok(()) => debug!(fetch, "a clipboard file was sent"),
        Err(Stop::Cancelled) => {
            if let Some(s) = &mut stream {
                let _ = s.reset(code(reset::CANCELLED));
            }
        }
        Err(Stop::Failed(error)) => {
            debug!(fetch, ?error, "can't send a clipboard file");
            // 原因先发（控制通道优先级高，多半比 reset 先到），取的一方就知道为什么
            inner.send(FileMsg::Failed { fetch, error });
            if let Some(s) = &mut stream {
                let _ = s.reset(code(reset::SOURCE));
            }
            inner.notice(&name, error);
        }
        // 中转说太大了（给的一方算过整个公告，一般到不了这里）
        Err(Stop::Stopped(c)) if c == code(reset::RELAY_LIMIT) => {
            inner.send(FileMsg::Failed {
                fetch,
                error: FileError::TooLarge,
            });
            inner.notice(&name, FileError::TooLarge);
        }
        Err(Stop::Stopped(_) | Stop::Broken) => {
            if let Some(s) = &mut stream {
                let _ = s.reset(code(0));
            } else {
                // There is no stream id at the peer to observe a reset yet.
                inner.send(FileMsg::Failed {
                    fetch,
                    error: FileError::Closed,
                });
            }
        }
    }
    let mut local = inner.local.lock().unwrap();
    if local.serving.remove(&fetch).is_some()
        && let Some(t) = &offer.tracking
    {
        t.lock().unwrap().finished(error);
    }
}

enum Reader {
    Local(Box<dyn Read + Send>),
    Forward(RemoteFile),
}

impl Reader {
    async fn open(offer: &Offer, req: &Request) -> Result<Self, FileError> {
        let path = req.path.clone();
        let offset = req.offset;
        match &offer.source {
            Source::Local(provider) => {
                let provider = provider.clone();
                let (reader, now) =
                    tokio::task::spawn_blocking(move || provider.open(&path, offset))
                        .await
                        .map_err(|_| FileError::Io)??;
                if now.kind != FileKind::File {
                    return Err(FileError::Invalid);
                }
                if now.size != req.size
                    || matches!((now.mtime, req.mtime), (Some(a), Some(b)) if a != b)
                {
                    return Err(FileError::Changed);
                }
                Ok(Self::Local(reader))
            }
            Source::Forward(copy) => {
                if !copy.is_current() {
                    return Err(FileError::Expired);
                }
                let (size, mtime) = if path.len() == 1 {
                    offer
                        .items
                        .iter()
                        .find(|item| item.path == path)
                        .map(|item| (item.size, item.mtime))
                } else {
                    offer
                        .forwarded
                        .as_ref()
                        .ok_or(FileError::Invalid)?
                        .lock()
                        .await
                        .files
                        .get(&path)
                        .copied()
                }
                .ok_or(FileError::NotFound)?;
                if size != req.size || matches!((mtime, req.mtime), (Some(a), Some(b)) if a != b) {
                    return Err(FileError::Changed);
                }
                // Never accept a destination's attempt to drop the source's
                // original modification-time check.
                let mut file = copy.open(path, size, mtime);
                file.seek(offset);
                Ok(Self::Forward(file))
            }
        }
    }

    async fn frame(self, n: usize) -> Result<(Self, Vec<u8>), FileError> {
        let allocate = move || {
            let mut frame = Vec::with_capacity(PREFIX + n + SEAL_OVERHEAD);
            frame.resize(PREFIX + n, 0);
            frame
        };
        match self {
            Self::Local(mut reader) => tokio::task::spawn_blocking(move || {
                let mut frame = allocate();
                reader
                    .read_exact(&mut frame[PREFIX..])
                    .map_err(|e| match e.kind() {
                        std::io::ErrorKind::UnexpectedEof => FileError::Changed,
                        std::io::ErrorKind::PermissionDenied => FileError::Denied,
                        _ => FileError::Io,
                    })?;
                Ok((Self::Local(reader), frame))
            })
            .await
            .map_err(|_| FileError::Io)?,
            Self::Forward(mut file) => {
                let mut frame = allocate();
                let mut filled = PREFIX;
                while filled < frame.len() {
                    let got = file.read(&mut frame[filled..]).await?;
                    if got == 0 {
                        return Err(FileError::Changed);
                    }
                    filled += got;
                }
                Ok((Self::Forward(file), frame))
            }
        }
    }
}

async fn send_file(
    inner: &Arc<Inner>,
    offer: &Arc<Offer>,
    req: &Request,
    credit: &mut watch::Receiver<u64>,
    stream: &mut Option<SendStream>,
) -> Result<(), Stop> {
    let mut reader = Reader::open(offer, req).await?;
    let (paths, mut sealer) = {
        let transport = inner.transport.lock().unwrap();
        let active = transport.as_ref().ok_or(Stop::Cancelled)?;
        (active.paths.clone(), active.keys.sealer(req.fetch))
    };
    let end = if req.direct {
        req.size
    } else {
        range_end(inner, req.offset, req.size)
    };
    let segmented = inner.segment_limit().is_some();
    // The broker's byte budget on each stream and the host's whole-offer
    // budget are independent. Neither a seek nor a retry resets the latter.
    let conn = match paths.direct().filter(|conn| conn.close_reason().is_none()) {
        Some(direct) => direct,
        // A direct request may exceed the stream cap. The reader will
        // request a fresh bounded range at its last consumed offset.
        None if req.direct => return Err(Stop::Broken),
        None => {
            if !paths.is_lan() {
                if inner
                    .limit
                    .is_some_and(|cap| cap == 0 || end - req.offset > cap)
                {
                    return Err(FileError::TooLarge.into());
                }
                if let Some(limit) = inner.batch_limit()
                    && (req.size > limit || !offer.within(limit).await?)
                {
                    return Err(FileError::TooLarge.into());
                }
            }
            paths.primary().clone()
        }
    };
    let pacer = inner.manager.get().map(|_| {
        inner
            .local
            .lock()
            .unwrap()
            .pacer
            .get_or_insert_with(Default::default)
            .clone()
    });
    let s = stream.insert(
        open_lane(&conn, inner.session_id, SessionLane::File)
            .await
            .map_err(|_| {
                paths.report_broken(&conn);
                Stop::Broken
            })?,
    );
    write(s, Bytes::copy_from_slice(&req.fetch.to_le_bytes())).await?;
    let mut pos = req.offset;
    if pos != 0
        && pacer.is_some()
        && let Some(t) = &offer.tracking
    {
        // Unlike clipboard previews the file manager seeks only to resume.
        // The prefix tracker also handles retries starting before this point.
        t.lock().unwrap().wrote(&req.path, 0, pos);
    }
    while pos < end {
        // 取的一方给了额度才发（见 airhand_proto::files 的"额度"）
        // A segmented relay counts the framing overhead of ceil(len/CHUNK)
        // packets. Don't emit a short non-final frame if a read grants just
        // part of the next chunk. WINDOW is larger than two chunks.
        let frame_size = (end - pos).min(CHUNK as u64);
        let needed = if segmented { frame_size } else { 1 };
        let until = *credit
            .wait_for(|u| *u >= pos + needed)
            .await
            .map_err(|_| Stop::Broken)?;
        let n = (until - pos).min(frame_size) as usize;
        let (next, mut frame) = reader.frame(n).await?;
        reader = next;
        sealer
            .seal_frame(&mut frame)
            .map_err(|_| Stop::Failed(FileError::Io))?;
        let mut bytes = Bytes::from(frame);
        if let Some(pacer) = &pacer {
            // Slice the sealed frame, not the plaintext. This keeps both the
            // authenticated framing and relay wire-size accounting unchanged.
            while !bytes.is_empty() {
                let (part, delay, report) = pacer.lock().unwrap().reserve(&conn, bytes.len());
                if let Some(rate) = report {
                    inner.report_rate(rate);
                }
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                write(s, bytes.split_to(part)).await?;
            }
        } else {
            write(s, bytes).await?;
        }
        if let Some(t) = &offer.tracking {
            t.lock().unwrap().wrote(&req.path, pos, pos + n as u64);
        }
        pos += n as u64;
    }
    s.finish().map_err(|_| Stop::Broken)?;
    Ok(())
}

async fn write(s: &mut SendStream, b: Bytes) -> Result<(), Stop> {
    match tokio::time::timeout(WRITE_TIMEOUT, s.write_chunk(b)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(WriteError::Stopped(c))) => Err(Stop::Stopped(c)),
        _ => Err(Stop::Broken),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &[&str], kind: FileKind, size: u64) -> FileEntry {
        FileEntry {
            path: path.iter().map(|s| s.to_string()).collect(),
            kind,
            size,
            mtime: None,
            target: None,
        }
    }

    #[test]
    fn pages_fit_and_continue() {
        let all: Vec<_> = (0..2500)
            .map(|i| entry(&["d", &format!("f{i}")], FileKind::File, 1))
            .collect();
        let FileMsg::Listing { entries, next, .. } = page(1, &all, 0) else {
            panic!()
        };
        assert_eq!((entries.len(), next), (PAGE, Some(PAGE as u32)));
        let FileMsg::Listing { entries, next, .. } = page(1, &all, 2000) else {
            panic!()
        };
        assert_eq!((entries.len(), next), (500, None));
        // 名字很长的：按字节分页，至少一项
        let long: Vec<_> = (0..10)
            .map(|i| entry(&[&"x".repeat(600_000), &i.to_string()], FileKind::File, 1))
            .collect();
        let FileMsg::Listing { entries, next, .. } = page(1, &long, 0) else {
            panic!()
        };
        assert_eq!((entries.len(), next), (1, Some(1)));
        let FileMsg::Listing { entries, next, .. } = page(1, &[], 0) else {
            panic!()
        };
        assert!(entries.is_empty() && next.is_none());
    }
}
