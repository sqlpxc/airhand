//! One private record per unfinished top-level item. A restart can discard
//! orphaned bytes even after a hard kill, without searching user folders.
use super::*;
use std::io::{BufRead, BufReader, Write};

const PREFIX: &str = ".airhand-receive-";
const PART: &str = "part-";

fn valid(name: &str, prefix: &str, len: usize) -> bool {
    name.strip_prefix(prefix)
        .is_some_and(|s| s.len() == len && s.bytes().all(|c| c.is_ascii_alphanumeric()))
}

#[cfg(test)]
fn root() -> Result<PathBuf> {
    static ROOT: LazyLock<tempfile::TempDir> = LazyLock::new(|| {
        let mut builder = tempfile::Builder::new();
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        builder.prefix("airhand-test-journal-").tempdir().unwrap()
    });
    Ok(ROOT.path().to_owned())
}

#[cfg(all(not(test), target_os = "macos"))]
fn root() -> Result<PathBuf> {
    Ok(airhand_paths::DesktopPaths::for_user()?
        .controller
        .join("partial-files"))
}

#[cfg(all(not(test), windows))]
fn root() -> Result<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::{
        Foundation::{CloseHandle, ERROR_NO_TOKEN, HANDLE},
        Security::{TOKEN_IMPERSONATE, TOKEN_QUERY},
        System::Threading::{GetCurrentThread, OpenThreadToken},
        UI::Shell::{CSIDL_LOCAL_APPDATA, SHGetFolderPathW},
    };
    // SHGetFolderPathW with a null token would resolve the service profile.
    // Never use it after failure to access an impersonating thread's token.
    let mut token = HANDLE::default();
    let mut path = [0u16; 260];
    unsafe {
        match OpenThreadToken(
            GetCurrentThread(),
            TOKEN_QUERY | TOKEN_IMPERSONATE,
            true,
            &mut token,
        ) {
            Ok(()) => {
                let result =
                    SHGetFolderPathW(None, CSIDL_LOCAL_APPDATA as i32, Some(token), 0, &mut path);
                let _ = CloseHandle(token);
                result?;
            }
            Err(e) if e.code() == ERROR_NO_TOKEN.to_hresult() => {
                return Ok(airhand_paths::DesktopPaths::for_user()?
                    .controller
                    .join("partial-files"));
            }
            Err(e) => return Err(e.into()),
        }
    }
    let base = PathBuf::from(OsString::from_wide(path.split(|&c| c == 0).next().unwrap()));
    ensure!(base.is_absolute(), "invalid user data path");
    Ok(base.join("Airhand/controller/partial-files"))
}

pub(super) struct Journal {
    file: File,
    path: PathBuf,
    directory: Identity,
}

impl Journal {
    pub fn new(dir: &Path) -> Result<Self> {
        let root = root()?;
        airhand_paths::ensure_private_dir(&root)?;
        let name = dir.file_name().unwrap();
        let directory = identity(&pin(dir)?, true)?;
        let path = root.join(name);
        let body = dir
            .to_str()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?;
        let mut tmp = tempfile::NamedTempFile::new_in(root)?;
        tmp.as_file().try_lock()?;
        tmp.write_all(&(body.len() as u32).to_le_bytes())?;
        tmp.write_all(body.as_bytes())?;
        tmp.write_all(&directory.0.to_le_bytes())?;
        tmp.write_all(&directory.1.to_le_bytes())?;
        let file = tmp.persist_noclobber(&path)?;
        Ok(Self {
            file,
            path,
            directory,
        })
    }

    pub fn matches(&self, guard: &File) -> bool {
        identity(guard, true).is_ok_and(|id| id == self.directory)
    }

    pub fn add(&mut self, path: &Path, id: &Identity) -> Result<()> {
        let name = path.file_name().unwrap().to_str().unwrap();
        writeln!(self.file, "{name} {} {}", id.0, id.1)?;
        Ok(())
    }

    pub fn remove(self) {
        drop(self.file);
        let _ = fs::remove_file(self.path);
    }
}

pub(super) fn recover() -> Result<()> {
    let root = root()?;
    if !root.try_exists()? {
        return Ok(());
    }
    airhand_paths::ensure_private_dir(&root)?;
    for item in fs::read_dir(root)? {
        let path = item?.path();
        if let Some(name) = path.file_name().and_then(|n| n.to_str())
            && valid(name, PREFIX, 32)
            && let Err(e) = recover_one(&path, name)
        {
            tracing::warn!("file manager cleanup: {e:#}");
        }
    }
    Ok(())
}

fn recover_one(path: &Path, name: &str) -> Result<()> {
    let meta = path.symlink_metadata()?;
    ensure!(
        meta.is_file() && !airhand_paths::is_link(&meta) && meta.len() <= 16 * 1024 * 1024,
        "invalid partial record"
    );
    let file = File::open(path)?;
    if file.try_lock().is_err() {
        return Ok(());
    }
    identity(&file, false)?;
    let mut data = BufReader::new(file);
    let mut len = [0; 4];
    data.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    ensure!(len <= 131072, "invalid partial directory");
    let mut bytes = vec![0; len];
    data.read_exact(&mut bytes)?;
    let dir = PathBuf::from(String::from_utf8(bytes)?);
    ensure!(
        dir.is_absolute() && dir.file_name().is_some_and(|n| n == name),
        "invalid partial destination"
    );
    let guard = pin(&dir)?;
    let (mut volume, mut index) = ([0; 8], [0; 8]);
    data.read_exact(&mut volume)?;
    data.read_exact(&mut index)?;
    ensure!(
        identity(&guard, true)? == Identity(u64::from_le_bytes(volume), u64::from_le_bytes(index)),
        "replaced partial directory"
    );
    for record in data.by_ref().lines() {
        let record = record?;
        let mut fields = record.split(' ');
        let part_name = fields.next().unwrap_or_default();
        ensure!(valid(part_name, PART, 24), "invalid partial filename");
        let id = Identity(
            fields.next().unwrap_or("").parse()?,
            fields.next().unwrap_or("").parse()?,
        );
        let part = Part {
            path: dir.join(part_name),
            identity: id,
            digest: None,
            target: None,
            verified: false,
        };
        if part.reopen().is_ok() {
            fs::remove_file(part.path)?;
        }
    }
    drop(guard);
    fs::remove_dir(dir)?;
    drop(data);
    fs::remove_file(path)?;
    Ok(())
}
