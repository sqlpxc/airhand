//! Desktop transfers use the normal pull protocol. Only an explicit file picker
//! request snapshots directory metadata and tracks progress. Ordinary clipboard
//! offers are still lazy, including for very large folders.

use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};

use airhand_proto::files::{FileEntry, FileError, FileKind, MAX_DEPTH, MAX_OFFER, MAX_TREE};
use sha2::{Digest, Sha256};

use super::{Files, Inner, LocalFs, Provider, serve};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendState {
    Waiting,
    Sending,
    /// All content bytes were written to the file streams. The protocol
    /// doesn't acknowledge saving to disk, or even fetching a zero-byte file.
    Sent,
    Cancelled,
    Failed(FileError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SendProgress {
    pub bytes: u64,
    pub total: Option<u64>,
    pub state: SendState,
}

/// The window owns the grant. Dropping it revokes only this selection,
/// regardless of later copies, even if the clipboard itself still exists.
pub struct FileSend {
    inner: Weak<Inner>,
    clip: u32,
    skipped: u32,
    tracking: Tracking,
}

impl FileSend {
    pub fn skipped(&self) -> u32 {
        self.skipped
    }

    pub fn clip(&self) -> u32 {
        self.clip
    }

    pub fn progress(&self) -> SendProgress {
        self.tracking.lock().unwrap().progress
    }

    pub fn cancel(&self) {
        if let Some(inner) = self.inner.upgrade() {
            serve::cancel_send(&inner, &self.tracking);
        }
    }
}

impl Drop for FileSend {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub(super) type Tracking = Arc<Mutex<Tracker>>;

pub(super) struct Tracker {
    progress: SendProgress,
    // Count contiguous prefixes once. Ignore speculative reads beyond a
    // gap: a previewer may fetch just the tail before the real paste.
    prefixes: HashMap<Vec<String>, u64>,
    active: usize,
}

impl Tracker {
    pub(super) fn progress(&self) -> SendProgress {
        self.progress
    }

    pub(super) fn start(&mut self) {
        self.active += 1;
        self.progress.state = SendState::Sending;
    }

    pub(super) fn wrote(&mut self, path: &[String], from: u64, to: u64) {
        let prefix = match self.prefixes.get_mut(path) {
            Some(n) => n,
            None => self.prefixes.entry(path.to_vec()).or_default(),
        };
        if from <= *prefix && to > *prefix {
            self.progress.bytes += to - *prefix;
            *prefix = to;
        }
    }

    pub(super) fn finished(&mut self, error: Option<SendState>) {
        self.active -= 1;
        if let Some(error) = error {
            self.progress.state = error;
        } else if self.active == 0
            && self.progress.state == SendState::Sending
            && self.progress.total == Some(self.progress.bytes)
        {
            self.progress.state = SendState::Sent;
        }
    }

    pub(super) fn revoke(&mut self) {
        if matches!(self.progress.state, SendState::Waiting | SendState::Sending) {
            self.progress.state = SendState::Cancelled;
        }
    }
}

/// Keep the list stable across paste, quota checks and retries. A file added
/// after the user made the selection is not part of that selection.
pub(crate) struct Selection {
    source: LocalFs,
    directories: HashMap<Vec<String>, Vec<FileEntry>>,
    total: u64,
    skipped: u32,
}

impl Selection {
    pub(crate) fn prepare(paths: &[PathBuf], active: impl Fn() -> bool) -> Result<Self, FileError> {
        Self::snapshot(paths, active, false)
    }

    pub(super) fn snapshot(
        paths: &[PathBuf],
        active: impl Fn() -> bool,
        manager: bool,
    ) -> Result<Self, FileError> {
        if !active() {
            return Err(FileError::Expired);
        }
        if paths.len() > MAX_OFFER {
            return Err(FileError::TooMany);
        }
        if manager {
            for p in paths {
                let name = p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .ok_or(FileError::Invalid)?;
                let meta = p.symlink_metadata().map_err(|_| FileError::NotFound)?;
                if !LocalFs::visible(name, &meta) {
                    return Err(FileError::Denied);
                }
            }
        }
        let source = LocalFs::new(paths);
        let mut items = source.items();
        if items.is_empty() || items.len() != paths.len() {
            return Err(FileError::Invalid);
        }
        if serve::encoded_len(&items) > airhand_proto::MAX_BULK_MSG / 2 {
            return Err(FileError::TooMany);
        }
        let mut directories = HashMap::new();
        items.sort_by(|a, b| a.path.cmp(&b.path));
        let mut pending = vec![Vec::<String>::new()];
        let mut total = 0u64;
        let mut count = 0;
        let mut skipped = 0u32;
        let mut budget = 32 * 1024 * 1024usize;
        while let Some(path) = pending.pop() {
            if !active() {
                return Err(FileError::Expired);
            }
            let entries = if path.is_empty() {
                std::mem::take(&mut items)
            } else {
                source.children(&path, |name, meta| {
                    let keep = !manager || LocalFs::visible(name, meta);
                    if !keep {
                        skipped = skipped.saturating_add(1);
                    }
                    keep
                })?
            };
            count += entries.len();
            if count > MAX_TREE {
                return Err(FileError::TooMany);
            }
            // Charge for the full paths used in recursive listings, not
            // just the last segment in the directory snapshot.
            let prefix: usize = path.iter().map(|s| s.len() + size_of::<String>()).sum();
            budget = budget
                .checked_sub(serve::encoded_len(&entries))
                .and_then(|left| left.checked_sub(prefix.saturating_mul(entries.len())))
                .ok_or(FileError::TooMany)?;
            for entry in &entries {
                if entry.kind == FileKind::Dir {
                    let mut dir = path.clone();
                    dir.push(entry.name().to_owned());
                    if dir.len() >= MAX_DEPTH {
                        return Err(FileError::TooMany);
                    }
                    pending.push(dir);
                } else if entry.kind == FileKind::File {
                    total = total.checked_add(entry.size).ok_or(FileError::TooLarge)?;
                }
            }
            directories.insert(path, entries);
        }
        Ok(Self {
            source,
            directories,
            total,
            skipped,
        })
    }

    /// Compare the entire approved selection before reoffering it. The empty
    /// directory key holds the roots. Each directory's entries are sorted by
    /// snapshot() or LocalFs::children(), but the map itself has no order.
    pub(super) fn manifest(&self) -> [u8; 32] {
        let mut dirs: Vec<_> = self.directories.iter().collect();
        dirs.sort_unstable_by_key(|(path, _)| *path);
        let mut hash = Sha256::new();
        for (parent, entries) in dirs {
            hash.update((parent.len() as u64).to_le_bytes());
            for part in parent {
                hash.update((part.len() as u64).to_le_bytes());
                hash.update(part.as_bytes());
            }
            hash.update((entries.len() as u64).to_le_bytes());
            for entry in entries {
                let name = entry.name();
                hash.update((name.len() as u64).to_le_bytes());
                hash.update(name.as_bytes());
                hash.update(entry.kind.code().to_le_bytes());
                hash.update(entry.size.to_le_bytes());
                hash.update([entry.mtime.is_some() as u8]);
                hash.update(entry.mtime.unwrap_or_default().to_le_bytes());
            }
        }
        hash.finalize().into()
    }

    pub(crate) fn publish(self, files: &Files) -> Result<FileSend, FileError> {
        let tracking = Arc::new(Mutex::new(Tracker {
            progress: SendProgress {
                bytes: 0,
                total: Some(self.total),
                state: SendState::Waiting,
            },
            prefixes: HashMap::new(),
            active: 0,
        }));
        let skipped = self.skipped;
        let clip = serve::offer(
            &files.0,
            serve::Source::Local(Arc::new(self)),
            false,
            Some(tracking.clone()),
        )
        .ok_or_else(|| {
            if files.0.is_closed() {
                FileError::Closed
            } else {
                FileError::Busy
            }
        })?;
        // Our own selection clears the incoming list, without processing
        // it as a new remote copy which would withdraw this very send.
        super::fetch::cleared(&files.0);
        Ok(FileSend {
            skipped,
            inner: Arc::downgrade(&files.0),
            clip,
            tracking,
        })
    }
}

impl Provider for Selection {
    fn items(&self) -> Vec<FileEntry> {
        self.source.items()
    }

    fn read_dir(&self, path: &[String]) -> Result<Vec<FileEntry>, FileError> {
        self.directories
            .get(path)
            .cloned()
            .ok_or(FileError::NotFound)
    }

    fn open(
        &self,
        path: &[String],
        offset: u64,
    ) -> Result<(Box<dyn Read + Send>, FileEntry), FileError> {
        let (name, dir) = path.split_last().ok_or(FileError::Invalid)?;
        let entries = self.directories.get(dir).ok_or(FileError::NotFound)?;
        // Both the root snapshot and LocalFs directory listings are sorted.
        let index = entries
            .binary_search_by(|e| e.name().cmp(name))
            .map_err(|_| FileError::NotFound)?;
        let expected = &entries[index];
        if expected.kind != FileKind::File {
            return Err(FileError::Invalid);
        }
        let (reader, actual) = self.source.open(path, offset)?;
        if expected.size != actual.size || expected.mtime != actual.mtime {
            return Err(FileError::Changed);
        }
        Ok((reader, actual))
    }
}

#[test]
fn upload_manifest_is_stable_and_covers_nested_changes() {
    use std::fs;
    let root = std::env::temp_dir().join(format!("airhand-selection-{}", rand::random::<u128>()));
    let nested = root.join("sub");
    let file = nested.join("document");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&nested).unwrap();
    fs::write(&file, b"abc").unwrap();
    let snapshot = || {
        Selection::snapshot(std::slice::from_ref(&root), || true, true)
            .unwrap()
            .manifest()
    };
    let original = snapshot();
    let repeated = snapshot();
    fs::write(&file, b"longer").unwrap();
    let modified = snapshot();
    fs::rename(&file, nested.join("renamed")).unwrap();
    let renamed = snapshot();
    fs::remove_file(nested.join("renamed")).unwrap();
    let removed = snapshot();
    fs::remove_dir(nested).unwrap();
    fs::remove_dir(root).unwrap();
    assert_eq!(original, repeated);
    assert_ne!(original, modified);
    assert_ne!(modified, renamed);
    assert_ne!(renamed, removed);
}
