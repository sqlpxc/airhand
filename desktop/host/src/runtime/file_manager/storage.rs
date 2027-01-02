//! Paths on the wire are relative to a virtual root of ordinary user folders.
//! Both browsing and every delayed data request go through these checks.
use std::collections::HashSet;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::UNIX_EPOCH;

use super::account::Account;
use airhand_link::files::Provider;
use airhand_proto::files::{FileEntry, FileError, FileKind, MAX_DEPTH, MAX_OFFER, MAX_TREE};

const ROOTS: &[&str] = &[
    "Desktop",
    "Documents",
    "Downloads",
    "Pictures",
    "Movies",
    "Music",
    "Videos",
];

fn allowed_name(name: &str) -> bool {
    airhand_clipboard::clipfiles::receive::upload_component(name)
        && Path::new(name)
            .components()
            .eq([Component::Normal(name.as_ref())])
}

fn io_error(e: io::Error) -> FileError {
    match e.kind() {
        io::ErrorKind::NotFound => FileError::NotFound,
        io::ErrorKind::PermissionDenied => FileError::Denied,
        io::ErrorKind::AlreadyExists => FileError::Busy,
        _ => FileError::Io,
    }
}

fn hidden(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN;
        meta.file_attributes() & FILE_ATTRIBUTE_HIDDEN.0 != 0
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt;
        meta.st_flags() & libc::UF_HIDDEN != 0
    }
}

fn inspect(path: &Path) -> Result<Metadata, FileError> {
    let meta = path.symlink_metadata().map_err(io_error)?;
    if hidden(&meta) || airhand_paths::is_link(&meta) || !(meta.is_file() || meta.is_dir()) {
        return Err(FileError::Denied);
    }
    Ok(meta)
}

fn entry(name: &str, meta: &Metadata) -> FileEntry {
    FileEntry {
        path: vec![name.into()],
        kind: if meta.is_dir() {
            FileKind::Dir
        } else {
            FileKind::File
        },
        size: if meta.is_dir() { 0 } else { meta.len() },
        mtime: meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .and_then(|d| u64::try_from(d.as_millis()).ok()),
        target: None,
    }
}

/// Keep each Windows directory from being moved or replaced while the
/// selected path is in use. Reparse points, including junctions, are denied.
pub(super) struct Directory {
    path: PathBuf,
    #[cfg(windows)]
    pins: Vec<File>,
}

impl Directory {
    fn pin(&mut self) -> Result<(), FileError> {
        #[cfg(windows)]
        let meta = {
            use std::os::windows::fs::OpenOptionsExt;
            use windows::Win32::Storage::FileSystem::{
                FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
                FILE_SHARE_READ, FILE_SHARE_WRITE,
            };
            let file = OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES.0)
                .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
                .open(&self.path)
                .map_err(io_error)?;
            let meta = file.metadata().map_err(io_error)?;
            self.pins.push(file);
            meta
        };
        #[cfg(target_os = "macos")]
        let meta = inspect(&self.path)?;
        if !meta.is_dir() || hidden(&meta) || airhand_paths::is_link(&meta) {
            return Err(FileError::Denied);
        }
        Ok(())
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    fn child(&self, name: &str) -> Result<PathBuf, FileError> {
        if !allowed_name(name) {
            return Err(FileError::Invalid);
        }
        Ok(self.path.join(name))
    }

    pub(super) fn create(&self, name: &str) -> Result<(), FileError> {
        fs::create_dir(self.child(name)?).map_err(io_error)
    }

    pub(super) fn rename(&self, name: &str, new_name: &str) -> Result<(), FileError> {
        let from = self.child(name)?;
        let to = self.child(new_name)?;
        inspect(&from)?;
        // Exclusive rename is atomic even if a second session writes to the
        // destination after this session listed it.
        airhand_clipboard::clipfiles::receive::rename_exclusive(&from, &to).map_err(io_error)
    }
}

pub(super) struct Storage {
    pub(super) account: Account,
    pub(super) active: Arc<AtomicBool>,
}

impl Storage {
    pub(super) fn check(&self) -> Result<(), FileError> {
        self.active
            .load(Ordering::Acquire)
            .then_some(())
            .ok_or(FileError::Closed)
    }

    /// The virtual root is list-only. Clients may neither rename these
    /// well-known folders nor create arbitrary files at the user's home.
    pub(super) fn directory(&self, dir: &[String]) -> Result<Directory, FileError> {
        self.check()?;
        if dir.len() > MAX_DEPTH || !dir.first().is_some_and(|s| ROOTS.contains(&s.as_str())) {
            return Err(FileError::Denied);
        }
        let mut folder = Directory {
            path: self.account.home.clone(),
            #[cfg(windows)]
            pins: Vec::new(),
        };
        folder.pin()?;
        for part in dir {
            folder.path = folder.child(part)?;
            folder.pin()?;
        }
        Ok(folder)
    }

    fn item(&self, dir: &[String], name: &str) -> Result<FileEntry, FileError> {
        let meta = if dir.is_empty() {
            let folder = self.directory(&[name.into()])?;
            inspect(folder.path())?
        } else {
            let folder = self.directory(dir)?;
            inspect(&folder.child(name)?)?
        };
        Ok(entry(name, &meta))
    }

    pub(super) fn list(&self, dir: &[String]) -> Result<Vec<FileEntry>, FileError> {
        self.check()?;
        if dir.is_empty() {
            return Ok(ROOTS
                .iter()
                .filter_map(|name| self.item(dir, name).ok())
                .collect());
        }
        let folder = self.directory(dir)?;
        let mut entries = Vec::new();
        for child in fs::read_dir(folder.path()).map_err(io_error)? {
            self.check()?;
            let child = child.map_err(io_error)?;
            let Ok(name) = child.file_name().into_string() else {
                continue;
            };
            if allowed_name(&name)
                && let Ok(meta) = inspect(&child.path())
            {
                if entries.len() >= MAX_TREE {
                    return Err(FileError::TooMany);
                }
                entries.push(entry(&name, &meta));
            }
        }
        entries.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        Ok(entries)
    }

    pub(super) fn download(
        self: &Arc<Self>,
        dir: Vec<String>,
        names: Vec<String>,
    ) -> Result<Arc<dyn Provider>, FileError> {
        if dir.is_empty() {
            return Err(FileError::Denied);
        }
        if names.is_empty() {
            return Err(FileError::Invalid);
        }
        if names.len() > MAX_OFFER
            || names.iter().map(|s| s.len() + 64).sum::<usize>() > airhand_proto::MAX_BULK_MSG / 2
        {
            return Err(FileError::TooMany);
        }
        let mut seen = HashSet::new();
        let mut items = Vec::with_capacity(names.len());
        for name in names {
            if !seen.insert(name.clone()) {
                return Err(FileError::Invalid);
            }
            items.push(self.item(&dir, &name)?);
        }
        Ok(Arc::new(Download {
            storage: self.clone(),
            dir,
            items,
        }))
    }
}

struct Download {
    storage: Arc<Storage>,
    dir: Vec<String>,
    items: Vec<FileEntry>,
}

// A hard link in an otherwise ordinary shared folder could refer to a file
// in a private folder. Check the opened handle, not a previous path lookup.
fn single_link(file: &File) -> Result<bool, FileError> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
        };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }
            .map_err(|_| FileError::Denied)?;
        Ok(info.nNumberOfLinks == 1)
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(file.metadata().map_err(io_error)?.nlink() == 1)
    }
}

impl Download {
    fn check_path(&self, path: &[String], kind: FileKind) -> Result<(), FileError> {
        let Some(name) = path.first() else {
            return Err(FileError::Invalid);
        };
        let wanted = if path.len() == 1 { kind } else { FileKind::Dir };
        if self
            .items
            .iter()
            .any(|e| e.name() == name && e.kind == wanted)
        {
            Ok(())
        } else {
            Err(FileError::Denied)
        }
    }
}

impl Provider for Download {
    fn items(&self) -> Vec<FileEntry> {
        self.items.clone()
    }

    fn read_dir(&self, path: &[String]) -> Result<Vec<FileEntry>, FileError> {
        self.check_path(path, FileKind::Dir)?;
        self.storage
            .account
            .run(|| self.storage.list(&[self.dir.as_slice(), path].concat()))
    }

    fn open(
        &self,
        path: &[String],
        offset: u64,
    ) -> Result<(Box<dyn Read + Send>, FileEntry), FileError> {
        self.check_path(path, FileKind::File)?;
        let (name, parent) = path.split_last().ok_or(FileError::Invalid)?;
        self.storage.account.run(|| {
            let folder = self
                .storage
                .directory(&[self.dir.as_slice(), parent].concat())?;
            let path = folder.child(name)?;
            if !inspect(&path)?.is_file() {
                return Err(FileError::Denied);
            }
            let mut options = OpenOptions::new();
            options.read(true);
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                use windows::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
                options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0);
            }
            #[cfg(target_os = "macos")]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.custom_flags(libc::O_NOFOLLOW_ANY | libc::O_NONBLOCK);
            }
            let mut file = options.open(&path).map_err(io_error)?;
            let meta = file.metadata().map_err(io_error)?;
            if airhand_paths::is_link(&meta)
                || hidden(&meta)
                || !meta.is_file()
                || !single_link(&file)?
            {
                return Err(FileError::Denied);
            }
            file.seek(SeekFrom::Start(offset)).map_err(io_error)?;
            let reader: Box<dyn Read + Send> = Box::new(Reader {
                storage: self.storage.clone(),
                file,
            });
            Ok((reader, entry(name, &meta)))
        })
    }
}

struct Reader {
    storage: Arc<Storage>,
    file: File,
}

impl Read for Reader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let result = self.storage.account.run(|| {
            self.storage.check()?;
            Ok(self.file.read(out))
        });
        result.unwrap_or_else(|_| Err(io::ErrorKind::PermissionDenied.into()))
    }
}
