//! Create a random staging directory on the destination volume. Pin each directory
//! while using it, then atomically move a complete item without replacing anything.
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Result, ensure};
use tokio::sync::oneshot;
use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    FILE_SHARE_READ, FILE_SHARE_WRITE, MoveFileW,
};
use windows::core::HSTRING;

use super::available_name;

const PREFIX: &str = ".airhand-receive-";

pub(in crate::clipfiles) struct Stage {
    pub(super) item: PathBuf,
    dest: PathBuf,
}

pub(super) fn private_dir(path: &Path) -> io::Result<()> {
    fs::create_dir(path)
}

// Do not share deletion or follow junctions. In particular, a created directory
// cannot be renamed out from under later children while it is in the path map.
pub(super) fn pin_dir(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_dir() || airhand_paths::is_link(&meta) {
        return Err(io::Error::other("invalid receive directory"));
    }
    Ok(file)
}

impl Stage {
    pub(super) fn publish(&self, name: &str) -> io::Result<()> {
        let meta = self.item.symlink_metadata()?;
        if airhand_paths::is_link(&meta) || !(meta.is_file() || meta.is_dir()) {
            return Err(io::Error::other("receive staging item was replaced"));
        }
        available_name(&self.dest, name, |path| rename_exclusive(&self.item, path))
    }
}

pub fn rename_exclusive(from: &Path, to: &Path) -> io::Result<()> {
    let src = HSTRING::from(from.as_os_str());
    let dst = HSTRING::from(to.as_os_str());
    // SAFETY: both strings are live. MoveFileW never replaces existing files.
    match unsafe { MoveFileW(&src, &dst) } {
        Ok(()) => Ok(()),
        Err(_) if to.symlink_metadata().is_ok() => Err(io::ErrorKind::AlreadyExists.into()),
        Err(e) => Err(e.into()),
    }
}

pub(super) async fn receive<T>(
    dest: &Path,
    cancel: oneshot::Receiver<()>,
    download: impl AsyncFnOnce(&Stage) -> Result<T>,
) -> Result<Option<T>> {
    let paths = airhand_paths::DesktopPaths::for_user()?;
    let data = paths.controller.parent().unwrap_or(&paths.controller);
    receive_at(Some(data), dest, cancel, download).await
}

pub(super) async fn receive_at<T>(
    data: Option<&Path>,
    dest: &Path,
    cancel: oneshot::Receiver<()>,
    download: impl AsyncFnOnce(&Stage) -> Result<T>,
) -> Result<Option<T>> {
    let _pin = pin_dir(dest)?;
    let dest = dest.canonicalize()?;
    ensure!(
        !data.is_some_and(|data| data.canonicalize().is_ok_and(|root| dest.starts_with(root)))
            && !dest.ancestors().any(|p| p
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with(PREFIX))),
        "choose a folder outside Airhand's application data and temporary directories"
    );
    let dir = tempfile::Builder::new()
        .prefix(PREFIX)
        .rand_bytes(20)
        .tempdir_in(&dest)?;
    let guard = pin_dir(dir.path())?;
    let stage = Stage {
        item: dir.path().join("item"),
        dest,
    };
    let result = tokio::select! {
        biased;
        _ = cancel => Ok(None),
        result = download(&stage) => result.map(Some),
    };
    // Drop any partial files before closing the directory handle and cleaning up.
    drop(guard);
    dir.close()?;
    result
}

#[cfg(test)]
mod tests {
    use airhand_proto::files::{FileEntry, FileKind};
    use std::cell::Cell;
    use std::io::Write;
    use tempfile::tempdir;

    use super::*;
    use crate::clipfiles::receive::{Control, Job, transfer::save};

    fn entry(path: &[&str], kind: FileKind, size: u64) -> FileEntry {
        FileEntry {
            path: path.iter().map(|s| (*s).to_owned()).collect(),
            kind,
            size,
            mtime: None,
            target: None,
        }
    }

    #[tokio::test]
    async fn folders_and_files_are_numbered_and_only_file_bytes_count() {
        let profile = tempdir().unwrap();
        let dest = tempdir().unwrap();
        let out = dest.path();
        fs::create_dir(out.join("photos")).unwrap();
        fs::write(out.join("note.txt"), b"keep").unwrap();
        let items = [
            entry(&["Photos"], FileKind::Dir, 0),
            entry(&["empty"], FileKind::Dir, 0),
            entry(&["note.txt"], FileKind::File, 3),
        ];
        let total = Cell::new(None);
        let (_tx, rx) = oneshot::channel();
        let result = receive_at(Some(profile.path()), out, rx, async |stage| {
            save(
                &items,
                stage,
                async |path| {
                    Ok(if path == ["Photos"] {
                        vec![
                            entry(&["子目录"], FileKind::Dir, 0),
                            entry(&["子目录", "n:ads"], FileKind::File, 3),
                            entry(&["子目录", "n_ads"], FileKind::File, 3),
                            entry(&["NUL.txt"], FileKind::File, 3),
                            entry(&["a.txt"], FileKind::File, 3),
                            entry(&["b.txt"], FileKind::File, 3),
                            entry(&["c.txt"], FileKind::File, 3),
                            entry(&["link"], FileKind::Link, 1024),
                        ]
                    } else {
                        vec![]
                    })
                },
                async |_, _, mut file| {
                    file.write_all(b"new")?;
                    Ok(())
                },
                |n| total.set(Some(n)),
            )
            .await
        })
        .await
        .unwrap();
        assert_eq!(total.get(), Some(21));
        assert_eq!(result, Some((3, 1)));
        for name in ["a.txt", "b.txt", "c.txt"] {
            assert_eq!(fs::read(out.join("Photos (2)").join(name)).unwrap(), b"new");
        }
        assert_eq!(
            fs::read(out.join("Photos (2)/子目录/n_ads")).unwrap(),
            b"new"
        );
        assert_eq!(
            fs::read(out.join("Photos (2)/子目录/n_ads (2)")).unwrap(),
            b"new"
        );
        assert!(out.join("Photos (2)/_NUL.txt").is_file());
        assert!(!out.join("Photos (2)/link").exists());
        assert!(out.join("empty").is_dir());
        assert_eq!(fs::read(out.join("note (2).txt")).unwrap(), b"new");
        assert_eq!(fs::read(out.join("note.txt")).unwrap(), b"keep");
        assert_eq!(out.read_dir().unwrap().count(), 5);
    }

    #[tokio::test]
    async fn untrusted_paths_and_failed_reads_never_publish_partial_items() {
        let profile = tempdir().unwrap();
        let dest = tempdir().unwrap();
        let out = dest.path();
        for path in [
            vec!["..", "x"],
            vec!["."],
            vec!["/tmp"],
            vec![r"C:\temp"],
            vec!["a/b"],
            vec!["missing", "x"],
            vec!["interrupted"],
        ] {
            let (_tx, rx) = oneshot::channel();
            let result = receive_at(Some(profile.path()), out, rx, async |stage| {
                save(
                    &[entry(&["folder"], FileKind::Dir, 0)],
                    stage,
                    async |_| Ok(vec![entry(&path, FileKind::File, 1)]),
                    async |_, _, mut f| {
                        assert_eq!(path, ["interrupted"]);
                        f.write_all(b"x")?;
                        anyhow::bail!("disconnected")
                    },
                    |_| {},
                )
                .await
            })
            .await;
            assert!(result.is_err(), "{path:?}");
            assert_eq!(out.read_dir().unwrap().count(), 0);
        }
    }

    #[tokio::test]
    async fn cancelling_or_dropping_a_job_keeps_only_published_items() {
        let profile = tempdir().unwrap();
        for explicit in [true, false] {
            let dest = tempdir().unwrap();
            let (tx, rx) = oneshot::channel();
            let mut job = Job(Control::new(tx));
            let (started, wait) = oneshot::channel();
            let download = receive_at(Some(profile.path()), dest.path(), rx, async |stage| {
                fs::write(&stage.item, b"done")?;
                stage.publish("finished")?;
                fs::write(&stage.item, b"partial")?;
                started.send(()).unwrap();
                std::future::pending::<Result<()>>().await
            });
            let cancel = async {
                wait.await.unwrap();
                if explicit {
                    job.cancel();
                    job.cancel();
                }
                drop(job);
            };
            let (result, ()) = tokio::join!(download, cancel);
            assert_eq!(result.unwrap(), None);
            assert_eq!(fs::read(dest.path().join("finished")).unwrap(), b"done");
            assert_eq!(dest.path().read_dir().unwrap().count(), 1);
        }
    }

    #[tokio::test]
    async fn application_data_and_staging_folders_cannot_be_destinations() {
        let profile = tempdir().unwrap();
        let dest = tempdir().unwrap();
        for path in [
            profile.path().join("controller"),
            dest.path().join(format!("{PREFIX}test")),
        ] {
            fs::create_dir(&path).unwrap();
            let (_tx, rx) = oneshot::channel();
            assert!(
                receive_at(Some(profile.path()), &path, rx, async |_| Ok(()))
                    .await
                    .is_err()
            );
            assert_eq!(path.read_dir().unwrap().count(), 0);
        }
    }
}
