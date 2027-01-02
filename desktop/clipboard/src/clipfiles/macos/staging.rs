//! A receive uses the selected volume, including external drives. Only a complete top-level
//! item is published. Before creating any partial content, leave a recovery link in the app's
//! private configuration directory. A forced quit therefore needs no scan of user folders.

use super::super::receive::available_name;
use std::ffi::CString;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, ErrorKind};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, symlink};
use std::path::{Path, PathBuf};

const PREFIX: &str = ".airhand-receive-";
const RECORD_PREFIX: &str = "pending-receive-";

pub(in crate::clipfiles) struct Storage {
    pub(super) controller: PathBuf,
    protected: Vec<PathBuf>,
}

impl Storage {
    pub(in crate::clipfiles) fn new(
        paths: &airhand_paths::DesktopPaths,
        exe: Option<PathBuf>,
    ) -> Self {
        // Recovery links must outlive the updater cache, logout and remounts.
        // Don't let a received filename become an application setting or put
        // a completed transfer where the app may subsequently remove it.
        // On macOS controller, preferences and host share one data root.
        let data = paths.controller.parent().unwrap_or(&paths.controller);
        let mut protected = vec![
            data.to_owned(),
            paths.cache.clone(),
            paths.logs.clone(),
            paths.runtime.clone(),
        ];
        if let Some(exe) = exe
            && let Some(app) = bundle_of(&exe.canonicalize().unwrap_or(exe))
        {
            protected.push(app);
        }
        Self {
            controller: paths.controller.clone(),
            protected,
        }
    }

    fn destination(&self, dest: &Path) -> io::Result<PathBuf> {
        let dest = dest.canonicalize()?;
        if self.protected.iter().any(|path| {
            dest.starts_with(path) || path.canonicalize().is_ok_and(|p| dest.starts_with(p))
        }) || dest.ancestors().any(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_prefix(PREFIX))
                .is_some_and(valid_token)
        }) {
            return Err(io::Error::other(tr!(
                "请选择 Airhand 程序、数据和临时目录以外的文件夹。",
                "Choose a folder outside Airhand’s application, data and temporary directories."
            )));
        }
        Ok(dest)
    }
}

fn bundle_of(exe: &Path) -> Option<PathBuf> {
    let dir = exe.parent()?;
    let app = dir.parent()?.parent()?;
    (dir.ends_with("Contents/MacOS")
        && app
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("app")))
    .then(|| app.to_owned())
}

fn valid_token(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

// Multiple independent --controller processes can share this profile. Receives
// hold shared locks; only an idle profile may be swept. Keep the lock inode
// stable and on the local profile volume, not a potentially removable drive.
fn recovery_lock(config: &Path) -> io::Result<File> {
    let meta = fs::symlink_metadata(config)?;
    let uid = unsafe { libc::geteuid() };
    if !config.is_absolute()
        || !config
            .parent()
            .is_some_and(|p| p.symlink_metadata().is_ok_and(|m| m.is_dir()))
        || !meta.is_dir()
        || meta.uid() != uid
        || meta.mode() & 0o077 != 0
    {
        return Err(io::Error::other("unsafe file recovery directory"));
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(config.join(".receive.lock"))?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.uid() != uid || meta.mode() & 0o077 != 0 || meta.nlink() != 1 {
        return Err(io::Error::other("unsafe file recovery lock"));
    }
    Ok(file)
}

pub(in crate::clipfiles) struct Stage {
    record: PathBuf,
    dir: PathBuf,
    /// Random name inside the private directory. Only this item can be recursively removed.
    pub(in crate::clipfiles) item: PathBuf,
}

impl Stage {
    fn at(record: &Path, dir: PathBuf, token: &str) -> io::Result<Self> {
        // Compare raw paths: a trailing slash or "/." would make lstat
        // follow a replaced staging-directory symlink.
        if !dir.is_absolute()
            || !dir
                .parent()
                .is_some_and(|p| p.join(format!("{PREFIX}{token}")).as_os_str() == dir.as_os_str())
        {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "invalid receive recovery link",
            ));
        };
        Ok(Self {
            item: dir.join(token),
            dir,
            record: record.to_owned(),
        })
    }

    pub(super) fn create(storage: &Storage, dest: &Path) -> io::Result<Self> {
        let dest = storage.destination(dest)?;
        let token = format!("{:032x}", rand::random::<u128>());
        let record = storage.controller.join(format!("{RECORD_PREFIX}{token}"));
        let stage = Self::at(&record, dest.join(format!("{PREFIX}{token}")), &token)?;
        symlink(&stage.dir, &record)?;
        if let Err(e) = private_dir(&stage.dir) {
            // mkdir did not create anything. In particular an existing directory isn't ours.
            fs::remove_file(record)?;
            return Err(e);
        }
        Ok(stage)
    }

    pub(in crate::clipfiles) fn publish(&self, name: &str) -> io::Result<()> {
        if self.dir.canonicalize()?.as_os_str() != self.dir.as_os_str() {
            return Err(io::Error::other("receive staging directory was replaced"));
        }
        let item = fs::symlink_metadata(&self.item)?;
        if !item.is_dir() && !item.is_file() {
            return Err(io::Error::other("receive staging item was replaced"));
        }
        let dest = self.dir.parent().expect("absolute staging directory");
        available_name(dest, name, |path| rename_exclusive(&self.item, path))
    }

    pub(super) fn clean(self, storage: &Storage) -> io::Result<()> {
        if fs::read_link(&self.record)?.as_os_str() != self.dir.as_os_str() {
            return Err(io::Error::other("receive recovery link was replaced"));
        }
        // A disconnected volume must keep its record. If the original
        // destination has become a symlink, never follow it during cleanup.
        let parent = self.dir.parent().expect("absolute staging directory");
        if storage.destination(parent)?.as_os_str() != parent.as_os_str() {
            return Err(io::Error::other("receive destination was replaced"));
        }
        match fs::symlink_metadata(&self.dir) {
            Ok(meta) if meta.is_dir() => {
                match fs::symlink_metadata(&self.item) {
                    Ok(m) if m.is_dir() => fs::remove_dir_all(&self.item)?,
                    Ok(_) => fs::remove_file(&self.item)?,
                    Err(e) if e.kind() == ErrorKind::NotFound => (),
                    Err(e) => return Err(e),
                }
                // Preserve any unrelated files, even if someone put them in the hidden folder.
                fs::remove_dir(&self.dir)?;
            }
            Ok(_) => return Err(io::Error::other("receive staging directory was replaced")),
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
        fs::remove_file(self.record)
    }
}

pub(super) fn recover(storage: &Storage) -> io::Result<()> {
    let config = &storage.controller;
    let lock = match recovery_lock(config) {
        Ok(lock) => lock,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    match lock.try_lock() {
        Ok(()) => (),
        Err(TryLockError::WouldBlock) => return Ok(()),
        Err(TryLockError::Error(e)) => return Err(e),
    }
    let mut errors = Vec::new();
    for entry in fs::read_dir(config)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(token) = name
            .to_str()
            .and_then(|n| n.strip_prefix(RECORD_PREFIX))
            .filter(|s| valid_token(s))
        else {
            continue;
        };
        let record = entry.path();
        let result = fs::read_link(&record).and_then(|dir| {
            Stage::at(&record, dir.clone(), token)?
                .clean(storage)
                .map_err(|e| io::Error::other(format!("{}: {e}", dir.display())))
        });
        if let Err(e) = result {
            errors.push(format!("{}: {e}", record.display()));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(io::Error::other(errors.join("\n")))
    }
}

/// Runs on the receive worker. Cancelling drops any outstanding network read before cleanup.
pub(in crate::clipfiles) async fn receive<T>(
    storage: &Storage,
    dest: &Path,
    cancel: tokio::sync::oneshot::Receiver<()>,
    download: impl AsyncFnOnce(&Stage) -> anyhow::Result<T>,
) -> anyhow::Result<Option<T>> {
    let lock = recovery_lock(&storage.controller)?;
    lock.try_lock_shared()?;
    let stage = Stage::create(storage, dest)?;
    let result = tokio::select! {
        biased;
        _ = cancel => Ok(None),
        r = download(&stage) => r.map(Some),
    };
    stage.clean(storage)?;
    result
}

pub(in crate::clipfiles) fn private_dir(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new().mode(0o700).create(path)
}

pub fn rename_exclusive(from: &Path, to: &Path) -> io::Result<()> {
    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    if unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
