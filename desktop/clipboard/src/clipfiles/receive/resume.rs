//! A reconnect gets a fresh offer and stream keys. Keep only the unpublished
//! bytes and a receipt for complete top-level items, never a network handle.
//! The peer cannot specify any local staging filename.
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use airhand_link::files::RemoteOffer;
use airhand_proto::files::{FileEntry, FileError};
use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use tokio::sync::oneshot;

use super::{staging, transfer, with_stage};

#[cfg(test)]
mod tests;

#[derive(Debug)]
struct Failure(FileError, String);

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.1)
    }
}
impl std::error::Error for Failure {}

pub(super) fn failure(error: FileError, message: String) -> anyhow::Error {
    Failure(error, message).into()
}

/// Preserve actionable network failures through filename and staging context.
pub fn file_error(error: &anyhow::Error) -> FileError {
    if let Some(f) = error.downcast_ref::<Failure>() {
        return f.0;
    }
    match error.downcast_ref::<io::Error>().map(io::Error::kind) {
        Some(io::ErrorKind::PermissionDenied) => FileError::Denied,
        Some(io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput) => FileError::Invalid,
        _ => FileError::Io,
    }
}

const TTL: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_RECEIPTS: usize = 512;
type Hash = [u8; 32];

#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    // The caller binds this nonce to the authenticated peer and task.
    id: Hash,
    dest: PathBuf,
    upload: bool,
}

struct Part {
    path: PathBuf,
    identity: Identity,
    digest: Option<Hash>,
    target: Option<PathBuf>,
    verified: bool,
}

#[derive(Default, Clone, Copy)]
pub(super) struct Receipt {
    pub processed: usize,
    pub saved: usize,
    pub skipped: usize,
    pub bytes: u64,
    pub folder_bytes: u64,
}

struct Checkpoint {
    touched: Instant,
    manifest: Hash,
    // Roots publish in order. At most one uncommitted tree has been listed.
    tree: Option<Hash>,
    receipt: Receipt,
    parts: HashMap<Hash, Part>,
    dir: Option<PathBuf>,
    journal: Option<journal::Journal>,
}

// None reserves the key while an old worker is finishing. Never allow two
// sessions to append to the same partial or publish the same item.
static CACHE: LazyLock<Mutex<HashMap<Key, Option<Checkpoint>>>> = LazyLock::new(Default::default);

pub fn recover() {
    if let Err(e) = journal::recover() {
        tracing::warn!("cleaning up file manager transfers: {e:#}");
    }
}

mod journal;

/// Called by the interactive desktop's existing shutdown hook. The service
/// process never calls this as SYSTEM. Worker-owned records are still locked.
pub(in crate::clipfiles) fn shutdown() {
    let idle: Vec<_> = CACHE
        .lock()
        .unwrap()
        .extract_if(|_, v| v.is_some())
        .filter_map(|(_, record)| record)
        .collect();
    for mut entry in idle {
        entry.clean();
    }
}

/// Cancel an interrupted transfer while keeping completed receipts intact.
/// A running job is exclusively owned by its worker and must use its oneshot.
pub fn discard_partial(dest: &Path, resume_id: Hash, upload: bool) {
    let Ok(dest) = dest.canonicalize() else {
        return;
    };
    let key = Key {
        dest,
        id: resume_id,
        upload,
    };
    let mut cache = CACHE.lock().unwrap();
    let Some(Some(_)) = cache.get(&key) else {
        return;
    };
    let state = cache.insert(key.clone(), None).flatten().unwrap();
    drop(cache);
    state.store(key, false);
}

fn fingerprint(path: &[String], entry: &FileEntry) -> Hash {
    let mut hash = Sha256::new();
    for name in path {
        hash.update(name.as_bytes());
        hash.update([0]);
    }
    hash.update(entry.kind.code().to_le_bytes());
    hash.update(entry.size.to_le_bytes());
    hash.update([entry.mtime.is_some() as u8]);
    hash.update(entry.mtime.unwrap_or_default().to_le_bytes());
    hash.finalize().into()
}

fn manifest(items: &[FileEntry]) -> Hash {
    let mut hash = Sha256::new();
    for item in items {
        hash.update(fingerprint(&item.path, item));
        if let Some(target) = &item.target {
            hash.update((target.len() as u64).to_le_bytes());
            hash.update(target.as_bytes());
        } else {
            hash.update(u64::MAX.to_le_bytes());
        }
    }
    hash.finalize().into()
}

#[derive(PartialEq)]
struct Identity(u64, u64);

fn identity(file: &File, directory: bool) -> io::Result<Identity> {
    let meta = file.metadata()?;
    #[cfg(windows)]
    let (safe, id) = {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::{
            Foundation::HANDLE,
            Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle},
        };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info)? };
        (
            directory || info.nNumberOfLinks == 1,
            Identity(
                info.dwVolumeSerialNumber.into(),
                (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
            ),
        )
    };
    #[cfg(target_os = "macos")]
    let (safe, id) = {
        use std::os::unix::fs::MetadataExt;
        (
            (directory || meta.nlink() == 1)
                && meta.uid() == unsafe { libc::geteuid() }
                && meta.mode() & 0o077 == 0,
            Identity(meta.dev(), meta.ino()),
        )
    };
    let correct_kind = if directory {
        meta.is_dir()
    } else {
        meta.is_file()
    };
    if !safe || !correct_kind || airhand_paths::is_link(&meta) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(id)
}

impl Part {
    // Never append to, publish or clean up an unrelated replacement file.
    fn reopen(&self) -> io::Result<File> {
        let mut options = OpenOptions::new();
        options.read(true).write(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
            options
                .share_mode(0)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0);
        }
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW_ANY | libc::O_NONBLOCK);
        }
        let file = options.open(&self.path)?;
        if identity(&file, false)? != self.identity {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(file)
    }
}

fn pin(dir: &Path) -> io::Result<File> {
    if dir.canonicalize()?.as_os_str() != dir.as_os_str() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    #[cfg(windows)]
    return staging::pin_dir(dir);
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW_ANY)
            .open(dir)?;
        let meta = file.metadata()?;
        if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(file)
    }
}

impl Checkpoint {
    fn store(mut self, key: Key, keep_parts: bool) {
        if !keep_parts {
            self.clean();
            self.parts.clear();
            // A failed cleanup leaves its record for the interactive app.
            self.journal.take();
        }
        let mut cache = CACHE.lock().unwrap();
        // A retry can arrive after the offer or tree was accepted but before
        // the first file opened. Preserve the snapshot even without a part.
        if self.receipt.processed != 0 || keep_parts {
            cache.insert(key, Some(self));
        } else {
            cache.remove(&key);
        }
    }

    fn clean(&mut self) {
        let Some(dir) = self.dir.take() else { return };
        let Ok(guard) = pin(&dir) else { return };
        if !self
            .journal
            .as_ref()
            .is_some_and(|record| record.matches(&guard))
        {
            return;
        }
        // Never recursively delete a folder which has been outside our
        // control during an interruption. Only remove registered parts.
        for (_, part) in self.parts.drain() {
            if part.reopen().is_ok() {
                let _ = fs::remove_file(part.path);
            }
        }
        drop(guard);
        if fs::remove_dir(dir).is_ok()
            && let Some(journal) = self.journal.take()
        {
            journal.remove();
        }
    }
}

pub(super) struct Attempt<'a> {
    key: Key,
    state: RefCell<Checkpoint>,
    guard: RefCell<Option<File>>,
    pub checking: &'a dyn Fn(bool),
}

impl<'a> Attempt<'a> {
    fn begin(
        key: Key,
        items: &[FileEntry],
        require_checkpoint: bool,
        checking: &'a dyn Fn(bool),
    ) -> Result<Self> {
        let manifest = manifest(items);
        let mut cache = CACHE.lock().unwrap();
        if matches!(cache.get(&key), Some(None)) {
            return Err(transfer::remote_error(FileError::Busy, false));
        }
        // The host may be a SYSTEM process. Sweep only the current directory
        // while still on the thread impersonating its signed-in user.
        let stale: Vec<_> = cache
            .extract_if(|k, record| {
                record.as_ref().is_some_and(|r| {
                    r.touched.elapsed() >= TTL && (r.dir.is_none() || k.dest == key.dest)
                })
            })
            .filter_map(|(_, r)| r)
            .collect();
        // An absent receipt is ambiguous after a restart, eviction or expiry.
        // Check under the reservation lock, before admitting any new key.
        if require_checkpoint && !cache.contains_key(&key) {
            drop(cache);
            for mut record in stale {
                record.clean();
            }
            return Err(transfer::remote_error(FileError::Expired, false));
        }
        if cache.len() >= MAX_RECEIPTS && !cache.contains_key(&key) {
            let oldest = cache
                .iter()
                .filter_map(|(k, record)| {
                    record
                        .as_ref()
                        .filter(|r| r.dir.is_none())
                        .map(|r| (k.clone(), r.touched))
                })
                .min_by_key(|(_, at)| *at);
            if let Some((k, _)) = oldest {
                cache.remove(&k);
            } else {
                // Never let a peer pin an unbounded number of journal locks.
                drop(cache);
                for mut record in stale {
                    record.clean();
                }
                return Err(transfer::remote_error(FileError::Busy, false));
            }
        }
        let previous = cache.insert(key.clone(), None).flatten();
        drop(cache);
        for mut record in stale {
            record.clean();
        }
        let mut state = previous.unwrap_or_else(|| Checkpoint {
            manifest,
            tree: None,
            touched: Instant::now(),
            receipt: Receipt::default(),
            parts: HashMap::new(),
            dir: None,
            journal: None,
        });
        if state.manifest != manifest {
            state.store(key, false);
            return Err(transfer::remote_error(FileError::Changed, false));
        }
        for part in state.parts.values_mut() {
            part.target = None;
            part.verified = false;
        }
        Ok(Self {
            key,
            state: RefCell::new(state),
            guard: RefCell::default(),
            checking,
        })
    }

    pub fn receipt(&self) -> Receipt {
        self.state.borrow().receipt
    }

    /// The offer describes only top-level items. Compare the complete recursive
    /// listing before accepting any data, including files added deep in a tree.
    pub fn check_tree(&self, entries: &[FileEntry]) -> Result<()> {
        let current = manifest(entries);
        let mut state = self.state.borrow_mut();
        if *state.tree.get_or_insert(current) != current {
            return Err(transfer::remote_error(FileError::Changed, false));
        }
        Ok(())
    }

    /// Keep parts out of the final tree until every entry in this root
    /// verifies. On reconnect a clean destination tree is always rebuilt.
    pub fn open(&self, remote: &[String], entry: &FileEntry, target: &Path) -> Result<File> {
        let mut state = self.state.borrow_mut();
        if state.dir.is_none() {
            let mut builder = tempfile::Builder::new();
            builder.prefix(".airhand-receive-").rand_bytes(32);
            #[cfg(target_os = "macos")]
            {
                use std::os::unix::fs::PermissionsExt;
                builder.permissions(fs::Permissions::from_mode(0o700));
            }
            let dir = builder.tempdir_in(&self.key.dest)?;
            state.journal = Some(journal::Journal::new(dir.path())?);
            state.dir = Some(dir.keep());
        }
        let dir = state.dir.as_ref().unwrap();
        if self.guard.borrow().is_none() {
            let guard = pin(dir)?;
            ensure!(
                state
                    .journal
                    .as_ref()
                    .is_some_and(|record| record.matches(&guard)),
                "replaced partial directory"
            );
            self.guard.replace(Some(guard));
        }
        let key = fingerprint(remote, entry);
        if !state.parts.contains_key(&key) {
            let temp = tempfile::Builder::new()
                .prefix("part-")
                .rand_bytes(24)
                .tempfile_in(dir)?;
            let identity = identity(temp.as_file(), false)?;
            state
                .journal
                .as_mut()
                .unwrap()
                .add(temp.path(), &identity)?;
            let (file, path) = temp.keep()?;
            drop(file);
            state.parts.insert(
                key,
                Part {
                    path,
                    identity,
                    digest: None,
                    target: None,
                    verified: false,
                },
            );
        }
        let part = state.parts.get_mut(&key).unwrap();
        ensure!(part.target.is_none(), "duplicate file in remote listing");
        part.target = Some(target.to_owned());
        Ok(part.reopen()?)
    }

    pub fn offset(
        &self,
        remote: &[String],
        entry: &FileEntry,
        digest: Hash,
        file: &mut File,
    ) -> Result<u64> {
        let mut state = self.state.borrow_mut();
        let part = state.parts.get_mut(&fingerprint(remote, entry)).unwrap();
        if part.digest.is_some_and(|old| old != digest) {
            return Err(transfer::remote_error(FileError::Changed, false));
        }
        part.digest = Some(digest);
        let offset = file.seek(SeekFrom::End(0))?;
        ensure!(offset <= entry.size, "oversized partial file");
        Ok(offset)
    }

    pub async fn verify(
        &self,
        path: &[String],
        entry: &FileEntry,
        file: &mut File,
        buf: &mut [u8],
        zh: bool,
    ) -> Result<()> {
        let key = fingerprint(path, entry);
        let expected = self.state.borrow().parts[&key].digest.unwrap();
        file.sync_data()?;
        file.rewind()?;
        let mut hash = Sha256::new();
        loop {
            let n = file.read(buf)?;
            if n == 0 {
                break;
            }
            hash.update(&buf[..n]);
            tokio::task::yield_now().await;
        }
        if file.metadata()?.len() != entry.size || Hash::from(hash.finalize()) != expected {
            return Err(transfer::remote_error(FileError::Integrity, zh));
        }
        self.state
            .borrow_mut()
            .parts
            .get_mut(&key)
            .unwrap()
            .verified = true;
        Ok(())
    }

    pub fn assemble(&self) -> Result<()> {
        let mut state = self.state.borrow_mut();
        for part in state.parts.values_mut() {
            let Some(target) = part.target.as_ref() else {
                continue;
            };
            ensure!(part.verified, "unverified file");
            drop(part.reopen()?);
            // The empty placeholder was reserved exclusively by the ordinary
            // collision resolver in the fresh, private staging directory.
            fs::remove_file(target)?;
            staging::rename_exclusive(&part.path, target)?;
        }
        state.parts.retain(|_, p| p.target.is_none());
        Ok(())
    }

    pub fn published(&self, receipt: Receipt) {
        self.guard.replace(None);
        let mut state = self.state.borrow_mut();
        state.receipt = receipt;
        state.tree = None;
        state.clean();
    }

    fn finish(self, keep: bool) {
        drop(self.guard.into_inner());
        let mut state = self.state.into_inner();
        state.touched = Instant::now();
        // Retrying a failed later root must not duplicate previously published
        // items. Keep the receipt even when a bad partial must be destroyed.
        state.store(self.key, keep);
    }
}

/// The same scoped task ID may be reoffered after reconnect. Explicit cancel
/// sends a value; dropping the sender means the connection disappeared.
/// Set the second element of `resume` when a previous attempt could have
/// published any item. Such a retry must never start from an empty receipt.
pub fn save_resumable(
    offer: RemoteOffer,
    dest: &Path,
    cancel: oneshot::Receiver<()>,
    progress: impl FnMut(u64, Option<u64>),
    controller: Option<bool>,
    resume: (Hash, bool),
    checking: impl FnMut(bool),
) -> Result<Option<(usize, usize)>> {
    let (resume_id, require_checkpoint) = resume;
    let zh = controller.unwrap_or(false);
    if !offer.verified() {
        if require_checkpoint {
            return Err(transfer::remote_error(FileError::Expired, zh));
        }
        return super::save_session(offer, dest, cancel, progress, controller);
    }
    ensure!(
        !offer.items().is_empty() && offer.image().is_none(),
        "invalid file offer"
    );
    let progress = RefCell::new(progress);
    let checking = RefCell::new(checking);
    let check = |on| checking.borrow_mut()(on);
    // Only the inner select observes cancellation. It must first release any
    // open files, decide whether to retain the cache and let Stage clean up.
    let (_keep, never) = oneshot::channel();
    let save = async |stage: &staging::Stage| {
        let key = Key {
            id: resume_id,
            dest: dest.canonicalize()?,
            upload: controller.is_none(),
        };
        let attempt = Attempt::begin(key, offer.items(), require_checkpoint, &check)?;
        if !offer.is_current() {
            attempt.finish(true);
            return Err(transfer::remote_error(FileError::Closed, zh));
        }
        let result = tokio::select! {
            biased;
            signal = cancel => match signal {
                Ok(()) => Ok(None),
                Err(_) => Err(transfer::remote_error(FileError::Closed, zh)),
            },
            received = transfer::download(&offer, stage, |n,t| progress.borrow_mut()(n,t), zh, controller.is_none(), Some(&attempt)) => received.map(Some),
        };
        check(false);
        let keep = match &result {
            Ok(Some(_)) => true, // an acknowledgement can itself be lost
            Ok(None) => false,
            Err(e) => matches!(
                file_error(e),
                FileError::Closed | FileError::Busy | FileError::Expired
            ),
        };
        attempt.finish(keep);
        result
    };
    Ok(offer
        .runtime()
        .block_on(with_stage(dest, never, controller.is_some(), save))?
        .flatten())
}
