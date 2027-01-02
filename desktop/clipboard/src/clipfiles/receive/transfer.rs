//! After the user accepts, materialize one top-level item at a time. Listings are
//! relative to the offered folder.
//! Only directories we created inside the private stage can become a child's parent.

use std::cell::Cell;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
#[cfg(target_os = "macos")]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use airhand_link::files::RemoteOffer;
use airhand_proto::files::{CHUNK, FileEntry, FileError, FileKind, MAX_TREE, valid_path};
use anyhow::{Context, Result, ensure};

use super::available_name;
use super::resume::{Attempt, Receipt};
use super::staging::{Stage, private_dir};

macro_rules! tr {
    ($zh:expr, $cn:literal, $en:literal $(,)?) => {
        if $zh { format!($cn) } else { format!($en) }
    };
}

pub(super) fn remote_error(e: FileError, is_zh: bool) -> anyhow::Error {
    super::resume::failure(
        e,
        match e {
            FileError::Integrity => tr!(
                is_zh,
                "SHA-256 校验失败，未保存损坏的文件。",
                "SHA-256 verification failed. The damaged file was not saved."
            ),
            FileError::Busy => tr!(
                is_zh,
                "文件传输忙，请稍后重试。",
                "Transfer busy. Try again shortly."
            ),
            FileError::TooLarge => tr!(
                is_zh,
                "超出中转服务器的文件大小上限。",
                "The files exceed the relay's size limit."
            ),
            FileError::Changed | FileError::NotFound => tr!(
                is_zh,
                "源文件已改变或被移除，请重新复制。",
                "The source file changed or was removed. Copy it again."
            ),
            FileError::Closed | FileError::Expired => tr!(
                is_zh,
                "文件清单已失效，请在连接中重新复制。",
                "The offer expired. Copy the files again while connected."
            ),
            FileError::Denied => tr!(
                is_zh,
                "对方没有权限读取源文件。",
                "The other device cannot read the source file."
            ),
            _ => tr!(
                is_zh,
                "读取远程文件失败（{e:?}）。",
                "Could not read the remote files ({e:?})."
            ),
        },
    )
}

fn new_file(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(target_os = "macos")]
    options.mode(0o600).custom_flags(libc::O_NOFOLLOW_ANY);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0);
    }
    options.open(path)
}

// A file-manager upload has no local save dialog. Never create hidden
// settings, NTFS streams, device names or shell metadata through that route.
pub fn upload_component(name: &str) -> bool {
    if name.starts_with('.')
        || name.contains(':')
        || name.chars().any(char::is_control)
        || !airhand_proto::files::valid_name(name)
    {
        return false;
    }
    #[cfg(windows)]
    {
        let stem = name
            .split('.')
            .next()
            .unwrap_or("")
            .trim_end()
            .to_ascii_uppercase();
        if super::super::local_name(name) != name
            || name.eq_ignore_ascii_case("desktop.ini")
            || matches!(
                stem.as_str(),
                "CON" | "AUX" | "NUL" | "PRN" | "CONIN$" | "CONOUT$"
            )
            || ["LPT", "COM"].iter().any(|prefix| {
                stem.strip_prefix(prefix).is_some_and(|n| {
                    matches!(n, "¹" | "²" | "³")
                        || (n.len() == 1 && n.as_bytes()[0].is_ascii_digit())
                })
            })
        {
            return false;
        }
    }
    true
}

pub(super) async fn download(
    offer: &RemoteOffer,
    stage: &Stage,
    progress: impl Fn(u64, Option<u64>),
    is_zh: bool,
    upload: bool,
    attempt: Option<&Attempt<'_>>,
) -> Result<(usize, usize)> {
    let check = || {
        if offer.is_current() {
            Ok(())
        } else {
            Err(remote_error(FileError::Expired, is_zh))
        }
    };
    check()?;
    if upload {
        ensure!(
            offer
                .items()
                .iter()
                .all(|item| upload_component(item.name())),
            "invalid upload name"
        );
    }
    let mut buf = vec![0; CHUNK];
    let receipt = attempt.map(Attempt::receipt).unwrap_or_default();
    let done = Cell::new(receipt.bytes);
    let total = Cell::new(None);
    let excluded = Cell::new(0usize);
    let (saved, skipped) = save_into(
        offer.items(),
        stage,
        async |path| {
            check()?;
            let mut tree = offer
                .list(path, true)
                .await
                .map_err(|e| remote_error(e, is_zh))?;
            if let Some(attempt) = attempt {
                attempt.check_tree(&tree)?;
            }
            check()?;
            if upload {
                let before = tree.len();
                tree.retain(|entry| entry.path.iter().all(|name| upload_component(name)));
                excluded.set(excluded.get() + before - tree.len());
            }
            Ok(tree)
        },
        async |path, entry, mut file| {
            check()?;
            let mut source = offer.open(path.clone(), entry.size, entry.mtime);
            if let Some(attempt) = attempt {
                (attempt.checking)(true);
                let hash = offer
                    .sha256(&path, entry.size, entry.mtime)
                    .await
                    .map_err(|e| remote_error(e, is_zh))?;
                check()?;
                let offset = attempt.offset(&path, entry, hash, &mut file)?;
                source.seek(offset);
                done.set(done.get() + offset);
                (attempt.checking)(false);
                progress(done.get(), total.get());
            }
            while source.position() < entry.size {
                let n = source
                    .read(&mut buf)
                    .await
                    .map_err(|e| remote_error(e, is_zh))?;
                ensure!(n != 0, "incomplete file");
                file.write_all(&buf[..n])?;
                done.set(done.get() + n as u64);
                progress(done.get(), total.get());
                tokio::task::yield_now().await;
            }
            file.flush()?;
            if let Some(attempt) = attempt {
                (attempt.checking)(true);
                attempt
                    .verify(&path, entry, &mut file, &mut buf, is_zh)
                    .await?;
                (attempt.checking)(false);
            }
            check()
        },
        |size| {
            total.set(Some(size));
            progress(done.get(), total.get());
        },
        attempt,
        || {
            check()?;
            Ok((done.get(), excluded.get()))
        },
    )
    .await?;
    Ok((saved, skipped + excluded.get()))
}

#[cfg(test)]
#[test]
fn upload_does_not_create_hidden_files_or_device_paths() {
    for name in [
        "..",
        ".private",
        "dir/name",
        r"root\file",
        "C:secret",
        "a\0b",
    ] {
        assert!(!upload_component(name));
    }
    #[cfg(windows)]
    for name in ["NUL", "NUL .txt", "COM¹", "desktop.ini", "abc.", "a?"] {
        assert!(!upload_component(name));
    }
    assert!(upload_component("照片 01.jpg"));
}

fn add_sizes(entries: &[FileEntry], total: u64) -> Result<u64> {
    entries
        .iter()
        .filter(|entry| entry.kind == FileKind::File)
        .try_fold(total, |sum, entry| {
            sum.checked_add(entry.size)
                .context("transfer size overflow")
        })
}

#[cfg(test)]
pub(in crate::clipfiles) async fn save(
    items: &[FileEntry],
    stage: &Stage,
    list: impl AsyncFn(&[String]) -> Result<Vec<FileEntry>>,
    fill: impl AsyncFnMut(Vec<String>, &FileEntry, File) -> Result<()>,
    set_total: impl Fn(u64),
) -> Result<(usize, usize)> {
    save_into(items, stage, list, fill, set_total, None, || Ok((0, 0))).await
}

async fn save_into(
    items: &[FileEntry],
    stage: &Stage,
    list: impl AsyncFn(&[String]) -> Result<Vec<FileEntry>>,
    mut fill: impl AsyncFnMut(Vec<String>, &FileEntry, File) -> Result<()>,
    set_total: impl Fn(u64),
    attempt: Option<&Attempt<'_>>,
    check: impl Fn() -> Result<(u64, usize)>,
) -> Result<(usize, usize)> {
    let receipt = attempt.map(Attempt::receipt).unwrap_or_default();
    let mut saved = receipt.saved;
    let mut skipped = receipt.skipped;
    // Keep at most one listing in memory; a batch can contain thousands of large trees.
    let file_bytes = add_sizes(items, 0)?;
    let mut total = add_sizes(items, receipt.folder_bytes)?;
    let items = &items[receipt.processed..];
    let mut unlisted = items.iter().filter(|i| i.kind == FileKind::Dir).count();
    if unlisted == 0 {
        set_total(total);
    }
    for (i, root) in items.iter().enumerate() {
        tokio::task::yield_now().await;
        ensure!(
            root.path.len() == 1 && valid_path(&root.path),
            "invalid offered filename"
        );
        #[cfg(windows)]
        let mut pins = Vec::new();
        let open =
            |remote: &[String], entry: &FileEntry, local: &Path, file: File| -> Result<File> {
                if let Some(attempt) = attempt {
                    drop(file);
                    return attempt.open(remote, entry, local);
                }
                Ok(file)
            };
        match root.kind {
            FileKind::File => fill(
                root.path.clone(),
                root,
                open(&root.path, root, &stage.item, new_file(&stage.item)?)?,
            )
            .await
            .with_context(|| root.name().to_owned())?,
            FileKind::Dir => {
                private_dir(&stage.item)?;
                #[cfg(windows)]
                pins.push(super::staging::pin_dir(&stage.item)?);
                let entries = list(&root.path).await?;
                ensure!(entries.len() <= MAX_TREE, "directory listing too large");
                total = add_sizes(&entries, total)?;
                unlisted -= 1;
                if unlisted == 0 {
                    set_total(total);
                }
                let mut dirs = HashMap::from([(Vec::new(), stage.item.clone())]);
                for entry in entries {
                    tokio::task::yield_now().await;
                    ensure!(valid_path(&entry.path), "invalid path in directory listing");
                    let (name, parents) = entry.path.split_last().expect("validated path");
                    let parent = dirs
                        .get(parents)
                        .context("missing directory in file listing")?;
                    match entry.kind {
                        FileKind::Dir => {
                            let path = available_name(parent, name, |p| {
                                private_dir(p).map(|_| PathBuf::from(p))
                            })?;
                            #[cfg(windows)]
                            pins.push(super::staging::pin_dir(&path)?);
                            ensure!(
                                dirs.insert(entry.path, path).is_none(),
                                "duplicate directory in file listing"
                            );
                        }
                        FileKind::File => {
                            let (path, file) = available_name(parent, name, |p| {
                                new_file(p).map(|f| (p.to_owned(), f))
                            })?;
                            let mut remote = root.path.clone();
                            remote.extend_from_slice(&entry.path);
                            let file = open(&remote, &entry, &path, file)?;
                            fill(remote, &entry, file)
                                .await
                                .with_context(|| entry.name().to_owned())?;
                        }
                        _ => skipped += 1,
                    }
                }
            }
            _ => {
                skipped += 1;
                continue;
            }
        }
        let (bytes, excluded) = check()?;
        if let Some(attempt) = attempt {
            attempt.assemble()?;
            check()?;
        }
        #[cfg(windows)]
        drop(pins);
        stage
            .publish(root.name())
            .with_context(|| root.name().to_owned())?;
        saved += 1;
        if let Some(attempt) = attempt {
            attempt.published(Receipt {
                processed: receipt.processed + i + 1,
                saved,
                skipped: skipped + excluded,
                bytes,
                folder_bytes: total - file_bytes,
            });
        }
    }
    Ok((saved, skipped))
}
