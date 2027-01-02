//! Only this installation's interrupted downloads are reclaimable. Never
//! recurse or infer that an unlocked installer is idle:
//! on Windows the installer normally stops the process that launched it.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};

use super::install::MAX_SIZE;
use crate::BUNDLE_ID;

#[cfg(unix)]
#[path = "cache/unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "cache/windows.rs"]
mod platform;

const LOCK: &str = "owner.lock";
const PART: &str = "download.part";
const READY: &str = if cfg!(windows) {
    "installer.exe"
} else if cfg!(target_os = "macos") {
    "installer.dmg"
} else {
    "installer.deb"
};
const STALE: Duration = Duration::from_secs(24 * 60 * 60);

fn unsafe_entry() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "unsafe update cache entry")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Ancestor,
    Cache,
    Private,
    Job,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Create {
    Never,
    IfMissing,
    Exclusive,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose {
    New,
    Inspect,
    Remove,
}

type Identity = (u64, u64);

// Keep the path pinned. Unix operations are relative to these descriptors;
// Windows opens each component without sharing delete access.
struct Dir {
    path: PathBuf,
    file: File,
    parent: Option<Arc<Dir>>,
}

impl Dir {
    fn open(
        parent: Option<Arc<Self>>,
        path: PathBuf,
        kind: Kind,
        create: Create,
    ) -> io::Result<Arc<Self>> {
        let file = platform::open_dir(parent.as_deref(), &path, kind, create)?;
        Ok(Arc::new(Self { path, file, parent }))
    }

    fn installation(cache_root: &Path, create: Create) -> io::Result<Arc<Self>> {
        if !cache_root.is_absolute()
            || cache_root.file_name().is_none()
            || cache_root
                .components()
                .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
        {
            return Err(unsafe_entry());
        }
        // Path, not executable contents: installing a new version must not
        // change the cache owner. Never use an asset name as a local path.
        let exe = std::env::current_exe()?;
        let key = format!("{:x}", Sha256::digest(exe.as_os_str().as_encoded_bytes()));
        let mut parent = None;
        for path in cache_root.ancestors().collect::<Vec<_>>().into_iter().rev() {
            let kind = if path == cache_root {
                Kind::Cache
            } else {
                Kind::Ancestor
            };
            parent = Some(Self::open(parent, path.to_owned(), kind, create)?);
        }
        let updates = Self::open(parent, cache_root.join("updates"), Kind::Private, create)?;
        Self::open(
            Some(updates.clone()),
            updates.path.join(key),
            Kind::Private,
            create,
        )
    }

    fn job(self: &Arc<Self>, name: &str, create: Create) -> io::Result<Arc<Self>> {
        Self::open(Some(self.clone()), self.path.join(name), Kind::Job, create)
    }

    fn parent(&self) -> &Self {
        self.parent
            .as_deref()
            .expect("job has an installation directory")
    }

    fn name(&self) -> &OsStr {
        self.path.file_name().expect("cache child has a name")
    }

    fn only_known_files(&self, payload: &str) -> io::Result<()> {
        for name in platform::names(self)? {
            let name = name?;
            if name != LOCK && name != payload {
                return Err(unsafe_entry());
            }
        }
        Ok(())
    }

    fn marker(&self, (volume, file): Identity) -> String {
        format!(
            "{BUNDLE_ID}/updates/v1/{}/{}/{volume:x}:{file:x}\n",
            self.parent().name().to_string_lossy(),
            self.name().to_string_lossy(),
        )
    }
}

/// The exclusive lock lives through verification, installation and declined
/// retries. Dropping the lock alone **never** authorizes package deletion.
pub(super) struct Job {
    dir: Arc<Dir>,
    lock: File,
    payload: Identity,
}

impl Job {
    pub(super) fn create(cache_root: &Path) -> io::Result<(Self, File)> {
        let installation = Dir::installation(cache_root, Create::IfMissing)?;
        let name = format!("job-{:032x}", rand::random::<u128>());
        let dir = installation.job(&name, Create::Exclusive)?;
        let mut lock = platform::open_file(&dir, LOCK, Purpose::New)?;
        lock.try_lock()?;
        let file = platform::open_file(&dir, PART, Purpose::New)?;
        file.try_lock()?;
        let payload = platform::identity(&file)?;
        lock.write_all(dir.marker(payload).as_bytes())?;
        lock.sync_all()?;
        Ok((Self { dir, lock, payload }, file))
    }

    /// Commit before any installer can run. If we are killed after hand-off,
    /// neither the filename nor the owner record qualifies for a sweep.
    pub(super) fn commit(&self, writer: File) -> io::Result<()> {
        writer.sync_all()?;
        // A concurrent spawn can retain a duplicate until exec, even with
        // CLOEXEC. Release the writer's flock so an immediate discard can
        // lock the renamed file. The separate owner.lock stays held.
        #[cfg(unix)]
        writer.unlock()?;
        drop(writer);

        platform::check_path(&self.dir)?;
        self.dir.only_known_files(PART)?;
        drop(self.open(PART, Purpose::Inspect)?);
        platform::publish(&self.dir, PART, READY)?;
        self.lock.set_len(0)?;
        self.lock.sync_all()?;
        Ok(())
    }

    pub(super) fn path(&self) -> PathBuf {
        self.dir.path.join(READY)
    }

    pub(super) fn package(&self) -> io::Result<File> {
        // The platform installer consumes a pathname rather than a descriptor.
        // Refuse a moved directory even if the original fd is still usable.
        platform::check_path(&self.dir)?;
        self.open(READY, Purpose::Inspect)
    }

    fn open(&self, name: &str, purpose: Purpose) -> io::Result<File> {
        let file = platform::open_file(&self.dir, name, purpose)?;
        if platform::identity(&file)? != self.payload {
            return Err(unsafe_entry());
        }
        Ok(file)
    }

    /// Only the live owner can discard its own package, and only when it
    /// knows that no installer is using it. Never attempt recursive removal.
    pub(super) fn discard(self) -> io::Result<()> {
        platform::check_path(&self.dir)?;
        self.dir.only_known_files(READY)?;
        match self.open(READY, Purpose::Remove) {
            Ok(file) => {
                file.try_lock()?;
                platform::unlink(&self.dir, READY, &file)?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        self.remove_lock_and_dir()
    }

    fn remove_lock_and_dir(self) -> io::Result<()> {
        platform::unlink(&self.dir, LOCK, &self.lock)?;
        drop(self.lock);
        platform::rmdir(&self.dir)
    }

    fn interrupted(dir: Arc<Dir>, now: SystemTime) -> io::Result<(Self, File)> {
        let mut lock = platform::open_file(&dir, LOCK, Purpose::Remove)?;
        lock.try_lock()?;
        dir.only_known_files(PART)?;
        let file = platform::open_file(&dir, PART, Purpose::Remove)?;
        file.try_lock()?;
        let payload = platform::identity(&file)?;
        let expected = dir.marker(payload);
        let old = |f: &File| -> io::Result<bool> {
            Ok(now
                .duration_since(f.metadata()?.modified()?)
                .is_ok_and(|age| age >= STALE))
        };
        if !old(&lock)? || !old(&file)? || file.metadata()?.len() > MAX_SIZE {
            return Err(unsafe_entry());
        }
        let mut marker = Vec::new();
        (&mut lock)
            .take(expected.len() as u64 + 1)
            .read_to_end(&mut marker)?;
        if marker != expected.as_bytes() {
            return Err(unsafe_entry());
        }
        Ok((Self { dir, lock, payload }, file))
    }
}

fn scan(cache_root: &Path, remove: bool, now: SystemTime) -> io::Result<u64> {
    let installation = match Dir::installation(cache_root, Create::Never) {
        Ok(dir) => dir,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    let mut bytes = 0u64;
    for name in platform::names(&installation)? {
        let name = name?;
        let Some(id) = name.to_str().and_then(|s| s.strip_prefix("job-")) else {
            continue;
        };
        if id.len() != 32
            || !id
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        {
            continue;
        }
        // An unreadable, malformed or busy job is never ours to clean up.
        let Ok(dir) = installation.job(&format!("job-{id}"), Create::Never) else {
            continue;
        };
        let Ok((job, file)) = Job::interrupted(dir, now) else {
            continue;
        };
        let size = job.lock.metadata()?.len() + file.metadata()?.len();
        if remove {
            platform::check_path(&job.dir)?;
            platform::unlink(&job.dir, PART, &file)?;
            drop(file);
            job.remove_lock_and_dir()?;
        }
        bytes = bytes.saturating_add(size);
    }
    Ok(bytes)
}

/// Reclaimable interrupted download bytes, including ownership records.
/// Both files must be unlocked and at least 24 hours old.
/// `cache_root` is the user cache base, not its `updates` subdirectory.
pub fn cache_size(cache_root: &Path) -> io::Result<u64> {
    scan(cache_root, false, SystemTime::now())
}

/// Remove only the current installation's stale, unlocked partials.
/// Uses the same eligibility and byte accounting as [`cache_size`].
pub fn clear_cache(cache_root: &Path) -> io::Result<u64> {
    scan(cache_root, true, SystemTime::now())
}

#[cfg(test)]
mod tests;
