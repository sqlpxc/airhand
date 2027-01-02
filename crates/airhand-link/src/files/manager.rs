//! File-only sessions have their own single, ordered consumer. They never
//! publish offers to an OS clipboard. Manager messages on any other session
//! are inert, including on a desktop with clipboard sync enabled.
use std::path::PathBuf;
use std::sync::{
    Mutex, OnceLock,
    atomic::{AtomicU64, Ordering},
};

use airhand_proto::files::{FileError, FileMsg, ManagerMsg, TransferFeatures};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

use super::{FileSend, Files, Inner, LocalFs, RemoteOffer, Selection, digest, serve};

pub fn transfer_token() -> [u8; 16] {
    rand::random()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransferPolicy {
    pub verified: bool,
    pub resume_scope: Option<[u8; 16]>,
    pub direct: bool,
    pub relay_limit: Option<u64>,
    pub segment: Option<u64>,
}

/// Computed symmetrically by the two endpoints. The relay's wire_size()
/// already accounts for the fetch ID, frame lengths and authentication tags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Limits {
    segment: Option<u64>,
    batch: Option<u64>,
}

impl Limits {
    fn agree(local: TransferFeatures, peer: TransferFeatures) -> Option<Self> {
        // None is unbounded, whereas zero forbids file data on the relay.
        let tighter = |a: Option<u64>, b: Option<u64>| match (a, b) {
            (Some(x), Some(y)) => Some(x.min(y)),
            _ => a.or(b),
        };
        if local.version != peer.version {
            return None;
        }
        let (stream, batch) = if local.auto_segment && peer.auto_segment {
            (
                tighter(local.stream, peer.stream),
                tighter(local.batch, peer.batch),
            )
        } else {
            // First-generation verified peers segment only when both see
            // identical limits and a separate, larger batch allowance.
            if local.stream != peer.stream || local.batch != peer.batch {
                return None;
            }
            (local.stream, local.batch.or(local.stream))
        };
        if stream == Some(0) || batch == Some(0) {
            return Some(Self {
                segment: None,
                batch: Some(0),
            });
        }
        Some(Self {
            segment: stream.filter(|&s| batch.is_none_or(|b| b > s)),
            batch,
        })
    }
}

impl LocalFs {
    /// File manager listings and recursive uploads must show the same items.
    /// Filter before announcing names, calculating totals or checking quotas.
    pub fn visible(name: &str, meta: &std::fs::Metadata) -> bool {
        if name.starts_with('.')
            || !airhand_proto::files::valid_name(name)
            || !(meta.is_dir() || meta.is_file())
        {
            return false;
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            // HIDDEN | SYSTEM | REPARSE_POINT
            if meta.file_attributes() & (0x2 | 0x4 | 0x400) != 0 {
                return false;
            }
        }
        #[cfg(target_os = "macos")]
        {
            use std::os::macos::fs::MetadataExt;
            if meta.st_flags() & libc::UF_HIDDEN != 0 {
                return false;
            }
        }
        true
    }
}

#[derive(Debug)]
pub enum ManagerEvent {
    Message(ManagerMsg),
    Offer(RemoteOffer),
}

#[derive(Clone, Copy)]
struct Negotiated {
    limits: Limits,
    peer_scope: Option<[u8; 16]>,
    stream_extensions: bool,
}

pub(super) struct Inbox {
    tx: Mutex<Option<mpsc::Sender<ManagerEvent>>>,
    rx: Mutex<Option<mpsc::Receiver<ManagerEvent>>>,
    peer: [u8; 32],
    features: TransferFeatures,
    local_scope: OnceLock<[u8; 16]>,
    negotiated: OnceLock<Option<Negotiated>>,
    rate: AtomicU64,
    pub(super) hashes: digest::Hashes,
}

impl Inbox {
    fn hello(&self) -> TransferFeatures {
        // The host binds its worker's account before the first reply. Without
        // that binding the scope is deliberately valid for one channel only.
        TransferFeatures {
            resume_scope: Some(*self.local_scope.get_or_init(transfer_token)),
            ..self.features
        }
    }

    pub(super) fn close(&self) {
        self.hashes.close();
        self.tx.lock().unwrap().take();
        self.rx.lock().unwrap().take();
    }
}

pub struct FileChannel {
    files: Files,
    rx: mpsc::Receiver<ManagerEvent>,
}

impl Files {
    /// Called by the two session constructors after a Files handshake and
    /// before starting the lane readers. There is no in-session upgrade.
    #[cfg(test)]
    pub(crate) fn enable_manager(&self) {
        self.enable_manager_with_limit(None);
    }

    #[cfg(test)]
    pub(crate) fn enable_manager_with_limit(&self, limit: Option<u64>) {
        self.enable_manager_for([0; 32], limit);
    }

    pub(crate) fn enable_manager_for(&self, peer: [u8; 32], batch: Option<u64>) {
        self.0.manager.get_or_init(|| {
            let (tx, rx) = mpsc::channel(8);
            Inbox {
                peer,
                features: TransferFeatures {
                    version: 1,
                    stream: self.0.limit,
                    batch,
                    auto_segment: true,
                    resume_scope: None,
                    stream_extensions: true,
                },
                local_scope: OnceLock::new(),
                negotiated: OnceLock::new(),
                rate: AtomicU64::new(0),
                hashes: Default::default(),
                tx: Mutex::new(Some(tx)),
                rx: Mutex::new(Some(rx)),
            }
        });
    }

    /// Must precede the first reply. Never change the account of a live channel.
    pub fn bind_resume_scope(&self, scope: [u8; 16]) -> Result<(), FileError> {
        self.0
            .manager
            .get()
            .ok_or(FileError::Invalid)?
            .local_scope
            .set(scope)
            .map_err(|_| FileError::Invalid)
    }

    pub fn accepts_resume(&self, scope: [u8; 16]) -> bool {
        self.0.negotiated().is_some_and(|n| n.peer_scope.is_some())
            && self.0.manager.get().and_then(|i| i.local_scope.get()) == Some(&scope)
    }

    /// Bind the first ordered directory request and reply to one immutable
    /// stream geometry. An unsupported peer keeps the original wire rules.
    pub(super) fn negotiate(&self, features: Option<TransferFeatures>) {
        if let Some(inbox) = self.0.manager.get() {
            inbox.negotiated.get_or_init(|| {
                let peer = features?;
                Some(Negotiated {
                    limits: Limits::agree(inbox.features, peer)?,
                    peer_scope: peer.resume_scope,
                    stream_extensions: inbox.features.stream_extensions && peer.stream_extensions,
                })
            });
        }
    }

    pub fn verified(&self) -> bool {
        self.0.verified()
    }

    /// Never accept a peer-supplied filesystem key. The token identifies a
    /// single submitted action, scoped to the authenticated sending identity.
    pub fn resume_id(&self, token: [u8; 16]) -> Option<[u8; 32]> {
        let inbox = self.0.manager.get()?;
        self.verified().then(|| {
            Sha256::new()
                .chain_update(b"airhand-file-manager-v1")
                .chain_update(inbox.peer)
                .chain_update(token)
                .finalize()
                .into()
        })
    }

    pub fn manager(&self) -> Option<FileChannel> {
        let rx = self.0.manager.get()?.rx.lock().unwrap().take()?;
        Some(FileChannel {
            files: self.clone(),
            rx,
        })
    }

    pub(super) fn deliver(&self, event: ManagerEvent) {
        if let Some(inbox) = self.0.manager.get() {
            let tx = inbox.tx.lock().unwrap().clone();
            if tx.is_none_or(|tx| tx.try_send(event).is_err()) {
                // Losing a request or its matching offer breaks ordering.
                self.close();
            }
        }
    }

    pub fn send_manager(&self, msg: ManagerMsg) -> Result<(), FileError> {
        if self.0.manager.get().is_none() || self.0.is_closed() {
            return Err(FileError::Closed);
        }
        self.0
            .peer
            .send(FileMsg::Manager(
                msg,
                self.0.manager.get().map(Inbox::hello),
            ))
            .then_some(())
            .ok_or(FileError::Busy)
    }

    /// Acknowledging or cancelling a download also revokes later reads.
    pub fn revoke_offer(&self, clip: u32) {
        if self.0.manager.get().is_some() {
            serve::revoke_clip(&self.0, clip);
        }
    }
}

impl Inner {
    fn negotiated(&self) -> Option<Negotiated> {
        *self.manager.get()?.negotiated.get()?
    }

    fn limits(&self) -> Option<Limits> {
        Some(self.negotiated()?.limits)
    }

    pub(super) fn stream_extensions(&self) -> bool {
        self.negotiated().is_some_and(|n| n.stream_extensions)
    }

    pub(super) fn verified(&self) -> bool {
        self.limits().is_some()
    }

    pub(super) fn direct_files(&self) -> bool {
        self.transport.lock().unwrap().as_ref().is_some_and(|t| {
            t.paths.is_lan() || t.paths.direct().is_some_and(|c| c.close_reason().is_none())
        })
    }

    pub(super) fn segment_limit(&self) -> Option<u64> {
        self.limits()?.segment
    }

    pub(super) fn batch_limit(&self) -> Option<u64> {
        self.limits().map_or(self.limit, |limits| limits.batch)
    }

    pub(super) fn report_rate(&self, rate: Option<u64>) {
        if self.verified() && !self.is_closed() {
            let _ = self.peer.send(FileMsg::Rate(rate));
        }
    }

    pub(super) fn receive_rate(&self, rate: Option<u64>) {
        if self.verified()
            && let Some(inbox) = self.manager.get()
        {
            inbox
                .rate
                .store(rate.unwrap_or_default(), Ordering::Relaxed);
        }
    }
}

impl RemoteOffer {
    pub fn verified(&self) -> bool {
        self.inner.verified()
    }
}

impl FileChannel {
    pub fn policy(&self) -> TransferPolicy {
        let inner = &self.files.0;
        TransferPolicy {
            verified: self.files.verified(),
            resume_scope: inner.negotiated().and_then(|n| n.peer_scope),
            direct: inner.direct_files(),
            relay_limit: inner.batch_limit(),
            segment: inner.segment_limit(),
        }
    }

    pub fn resume_id(&self, token: [u8; 16]) -> Option<[u8; 32]> {
        self.files.resume_id(token)
    }

    pub fn closed(&self) -> bool {
        self.files.0.is_closed()
    }

    pub fn rate(&self, upload: bool) -> Option<u64> {
        let inner = &self.files.0;
        if upload {
            return serve::rate_limit(inner);
        }
        let bps = inner.manager.get()?.rate.load(Ordering::Relaxed);
        (bps > 0).then_some(bps)
    }

    pub fn send(&self, msg: ManagerMsg) -> Result<(), FileError> {
        self.files.send_manager(msg)
    }

    pub async fn recv(&mut self) -> Option<ManagerEvent> {
        let event = self.rx.recv().await?;
        (!self.files.0.is_closed()).then_some(event)
    }

    pub fn runtime(&self) -> &tokio::runtime::Handle {
        &self.files.0.rt
    }

    /// Run on a blocking worker. Dropping the handle aborts the upload.
    pub fn offer(
        &self,
        paths: &[PathBuf],
        active: impl Fn() -> bool,
    ) -> Result<FileSend, FileError> {
        self.offer_checked(paths, &OnceLock::new(), active)
    }

    /// Freeze the full selection before exposing any paths to the other end.
    /// The caller keeps this digest across retries, including a fresh session.
    pub fn offer_checked(
        &self,
        paths: &[PathBuf],
        manifest: &OnceLock<[u8; 32]>,
        active: impl Fn() -> bool,
    ) -> Result<FileSend, FileError> {
        let selection = Selection::snapshot(paths, || active() && !self.files.0.is_closed(), true)?;
        let current = selection.manifest();
        if manifest.get_or_init(|| current) != &current {
            return Err(FileError::Changed);
        }
        if !active() {
            return Err(FileError::Expired);
        }
        selection.publish(&self.files)
    }
}

#[cfg(test)]
mod tests {
    use super::{Limits, TransferFeatures};

    #[test]
    fn auto_limits_are_symmetric_and_never_raise_the_relay_budget() {
        let features = |stream, batch| TransferFeatures {
            version: 1,
            stream,
            batch,
            auto_segment: true,
            resume_scope: Some([1; 16]),
            stream_extensions: true,
        };
        for (a, b, segment, batch) in [
            (features(None, None), features(None, None), None, None),
            (
                features(Some(50), None),
                features(Some(20), None),
                Some(20),
                None,
            ),
            (
                features(Some(50), None),
                features(None, None),
                Some(50),
                None,
            ),
            (
                features(Some(50), Some(90)),
                features(Some(40), Some(70)),
                Some(40),
                Some(70),
            ),
            (
                features(Some(50), None),
                features(Some(40), Some(70)),
                Some(40),
                Some(70),
            ),
            (
                features(Some(0), None),
                features(Some(50), None),
                None,
                Some(0),
            ),
        ] {
            let expected = Some(Limits { segment, batch });
            assert_eq!(Limits::agree(a, b), expected);
            assert_eq!(Limits::agree(b, a), expected);
        }
    }
}
