//! The provider retains ownership of path and signed-in user checks.
use super::{Inner, RemoteOffer, serve};
use airhand_proto::files::{CHUNK, FileError, FileKind, FileMsg};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Read;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use tokio::sync::watch;

type Answer = Result<[u8; 32], FileError>;
const HASH_IDLE: Duration = Duration::from_secs(1800);
const REPORT_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Clone, Copy)]
enum Update {
    Reading(u64),
    Finished(Answer),
}

struct Pending {
    size: u64,
    tx: watch::Sender<Update>,
}

impl Pending {
    fn progress(&self, bytes: u64) {
        self.tx.send_if_modified(|update| {
            if matches!(update, Update::Reading(previous) if *previous < bytes && bytes <= self.size)
            {
                *update = Update::Reading(bytes);
                return true;
            }
            false
        });
    }
}

async fn wait_for_digest(mut rx: watch::Receiver<Update>) -> Answer {
    loop {
        tokio::time::timeout(HASH_IDLE, rx.changed())
            .await
            .map_err(|_| FileError::Closed)?
            .map_err(|_| FileError::Closed)?;
        if let Update::Finished(result) = *rx.borrow_and_update() {
            return result;
        }
    }
}

#[derive(Default)]
pub(super) struct Hashes {
    pending: Mutex<HashMap<u64, Pending>>,
    running: Mutex<HashMap<u64, Arc<AtomicBool>>>,
}

impl Hashes {
    pub(super) fn close(&self) {
        self.pending.lock().unwrap().clear();
        for flag in self.running.lock().unwrap().values() {
            flag.store(true, Ordering::Release);
        }
    }
}
struct Request<'a>(&'a Arc<Inner>, &'a Hashes, u64);
impl Drop for Request<'_> {
    fn drop(&mut self) {
        if self.1.pending.lock().unwrap().remove(&self.2).is_some() {
            self.0.send(FileMsg::StopHash(self.2));
        }
    }
}
impl RemoteOffer {
    pub async fn sha256(&self, path: &[String], size: u64, mtime: Option<u64>) -> Answer {
        if !self.verified() || !self.is_current() || !airhand_proto::files::valid_path(path) {
            return Err(FileError::Expired);
        }
        let inner = &self.inner;
        let hashes = &inner.manager.get().ok_or(FileError::Invalid)?.hashes;
        let (tx, rx) = watch::channel(Update::Reading(0));
        let req = rand::random::<u64>();
        {
            let mut pending = hashes.pending.lock().unwrap();
            if pending.len() >= 2 || pending.contains_key(&req) {
                return Err(FileError::Busy);
            }
            if inner.is_closed() {
                return Err(FileError::Closed);
            }
            pending.insert(req, Pending { size, tx });
        }
        let _guard = Request(inner, hashes, req);
        inner.send(FileMsg::Hash {
            req,
            clip: self.clip(),
            path: path.to_vec(),
            size,
            mtime,
        });
        let result = wait_for_digest(rx).await;
        if !self.is_current() {
            return Err(FileError::Expired);
        }
        result
    }
}
pub(super) fn progress(inner: &Inner, req: u64, bytes: u64) {
    if inner.stream_extensions()
        && let Some(inbox) = inner.manager.get()
        && let Some(pending) = inbox.hashes.pending.lock().unwrap().get(&req)
    {
        pending.progress(bytes);
    }
}
pub(super) fn received(inner: &Inner, req: u64, value: Option<[u8; 32]>, error: Option<FileError>) {
    if let Some(inbox) = inner.manager.get()
        && let Some(pending) = inbox.hashes.pending.lock().unwrap().remove(&req)
    {
        let result = match (value, error) {
            (Some(hash), None) => Ok(hash),
            (None, Some(e)) => Err(e),
            _ => Err(FileError::Invalid),
        };
        pending.tx.send_replace(Update::Finished(result));
    }
}
pub(super) fn stop(inner: &Inner, req: u64) {
    if let Some(inbox) = inner.manager.get()
        && let Some(flag) = inbox.hashes.running.lock().unwrap().get(&req)
    {
        flag.store(true, Ordering::Release);
    }
}
pub(super) fn answer(
    inner: &Arc<Inner>,
    req: u64,
    clip: u32,
    path: Vec<String>,
    size: u64,
    mtime: Option<u64>,
) {
    if !inner.verified() {
        return;
    }
    let Some(inbox) = inner.manager.get() else {
        return;
    };
    let stop = Arc::new(AtomicBool::new(false));
    {
        let mut running = inbox.hashes.running.lock().unwrap();
        if running.len() >= 2 || running.contains_key(&req) {
            inner.send(FileMsg::Digest {
                req,
                value: None,
                error: Some(FileError::Busy),
            });
            return;
        }
        running.insert(req, stop.clone());
    }
    let owner = inner.clone();
    inner.rt.spawn(async move {
        let result = hash(&owner, req, clip, path, size, mtime, stop.clone()).await;
        if let Some(inbox) = owner.manager.get() {
            inbox.hashes.running.lock().unwrap().remove(&req);
        }
        if !stop.load(Ordering::Acquire) && !owner.is_closed() {
            owner.send(FileMsg::Digest {
                req,
                value: result.ok(),
                error: result.err(),
            });
        }
    });
}
async fn hash(
    inner: &Arc<Inner>,
    req: u64,
    clip: u32,
    path: Vec<String>,
    size: u64,
    mtime: Option<u64>,
    stop: Arc<AtomicBool>,
) -> Answer {
    let offer = serve::find(inner, clip, &path, FileKind::File)?;
    if !inner.direct_files()
        && let Some(limit) = inner.batch_limit()
        && (size > limit || !offer.within(limit).await?)
    {
        return Err(FileError::TooLarge);
    }
    let reporter = inner.stream_extensions().then(|| inner.clone());
    tokio::task::spawn_blocking(move || {
        let serve::Source::Local(provider) = &offer.source else {
            return Err(FileError::Denied);
        };
        let open = || {
            if stop.load(Ordering::Acquire) || *offer.revoked.borrow() {
                return Err(FileError::Expired);
            }
            let (reader, meta) = provider.open(&path, 0)?;
            if meta.kind != FileKind::File || meta.size != size || meta.mtime != mtime {
                return Err(FileError::Changed);
            }
            Ok(reader)
        };
        let mut reader = open()?;
        let mut digest = Sha256::new();
        let mut buf = vec![0; CHUNK];
        let mut left = size;
        let mut last_report = Instant::now();
        while left > 0 {
            if stop.load(Ordering::Acquire) || *offer.revoked.borrow() {
                return Err(FileError::Expired);
            }
            let len = left.min(CHUNK as u64) as usize;
            let n = reader.read(&mut buf[..len]).map_err(|_| FileError::Io)?;
            if n == 0 {
                return Err(FileError::Changed);
            }
            digest.update(&buf[..n]);
            left -= n as u64;
            if let Some(inner) = &reporter
                && left > 0
                && last_report.elapsed() >= REPORT_INTERVAL
            {
                // A congested control queue can skip a sample. Only actual
                // reads, never an independent timer, extend the peer's wait.
                let _ = inner.peer.send(FileMsg::HashProgress {
                    req,
                    bytes: size - left,
                });
                last_report = Instant::now();
            }
        }
        drop(reader);
        // Refuse a file that changed during hashing.
        drop(open()?);
        Ok(digest.finalize().into())
    })
    .await
    .map_err(|_| FileError::Io)?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn hashing_can_outlive_the_timeout_while_reading() {
        let (tx, rx) = watch::channel(Update::Reading(0));
        let pending = Pending { size: 3, tx };
        let task = tokio::spawn(wait_for_digest(rx));
        tokio::task::yield_now().await;
        for bytes in 1..=2 {
            tokio::time::advance(HASH_IDLE - Duration::from_secs(10)).await;
            pending.progress(bytes);
            tokio::task::yield_now().await;
        }
        pending.tx.send_replace(Update::Finished(Ok([7; 32])));
        drop(pending);
        assert_eq!(task.await.unwrap(), Ok([7; 32]));
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_or_invalid_hash_progress_does_not_extend_the_wait() {
        let (tx, rx) = watch::channel(Update::Reading(0));
        let pending = Pending { size: 3, tx };
        let task = tokio::spawn(wait_for_digest(rx));
        pending.progress(2);
        tokio::task::yield_now().await;
        let start = tokio::time::Instant::now();
        tokio::time::advance(HASH_IDLE / 2).await;
        for bytes in [2, 1, 4] {
            pending.progress(bytes);
        }
        assert_eq!(task.await.unwrap(), Err(FileError::Closed));
        assert!(start.elapsed() < HASH_IDLE + Duration::from_secs(1));
    }
}
