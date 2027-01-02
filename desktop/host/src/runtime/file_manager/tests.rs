use std::fs;
use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use airhand_proto::files::{FileEntry, FileError, FileKind, ManagerMsg as Msg, PAGE};
use tempfile::TempDir;

use super::{Account, Listing, Storage};

fn names(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|s| (*s).into()).collect()
}

fn fixture() -> (TempDir, Arc<Storage>) {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    fs::create_dir(home.join("Downloads")).unwrap();
    fs::create_dir(home.join("Library")).unwrap();
    fs::write(home.join("Downloads/.secret"), b"private").unwrap();
    fs::write(home.join("Downloads/公开.txt"), b"hello").unwrap();
    fs::write(home.join("Library/private"), b"private").unwrap();
    let storage = Arc::new(Storage {
        account: Account::testing(home),
        active: Arc::new(AtomicBool::new(true)),
    });
    (temp, storage)
}

#[test]
fn virtual_root_is_list_only_and_never_resolves_private_paths() {
    let (_temp, storage) = fixture();
    let top = storage.list(&[]).unwrap();
    assert_eq!(top.len(), 1);
    assert_eq!(top[0].name(), "Downloads");
    assert_eq!(top[0].kind, FileKind::Dir);
    assert!(storage.directory(&[]).is_err());
    assert!(storage.download(vec![], names(&["Downloads"])).is_err());
    for dir in [
        ["Library"].as_slice(),
        &["AppData"],
        &[".ssh"],
        &["Downloads", "..", "Library"],
        &["Downloads", "C:"],
        &["Downloads", "/tmp"],
    ] {
        assert!(storage.list(&names(dir)).is_err(), "{dir:?}");
    }
    let downloads = names(&["Downloads"]);
    let files = storage.list(&downloads).unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].name(), "公开.txt");
    for bad in [
        ".secret",
        "..",
        r"..\private",
        "item:stream",
        "a/b",
        "/tmp",
        "",
    ] {
        assert!(
            storage.download(downloads.clone(), names(&[bad])).is_err(),
            "{bad:?}"
        );
        assert!(storage.directory(&downloads).unwrap().create(bad).is_err());
    }
    #[cfg(windows)]
    for bad in [
        "NUL.txt",
        "LPT1",
        "AUX .txt",
        "COM²",
        "desktop.ini",
        "alias.",
        "alias ",
    ] {
        assert!(
            storage.directory(&downloads).unwrap().create(bad).is_err(),
            "{bad:?}"
        );
    }
}

#[test]
fn create_and_rename_never_replace_and_download_requires_the_exact_selection() {
    let (temp, storage) = fixture();
    let dir = names(&["Downloads"]);
    let folder = storage.directory(&dir).unwrap();
    folder.create("子目录").unwrap();
    assert_eq!(folder.create("子目录"), Err(FileError::Busy));
    assert!(folder.rename("公开.txt", "子目录").is_err());
    assert!(folder.rename("公开.txt", "../other").is_err());
    assert!(folder.rename("公开.txt", ".secret").is_err());
    folder.rename("公开.txt", "new").unwrap();
    fs::write(temp.path().join("Downloads/other"), b"unchanged").unwrap();
    assert!(folder.rename("new", "other").is_err());
    assert_eq!(
        fs::read(temp.path().join("Downloads/other")).unwrap(),
        b"unchanged"
    );
    let provider = storage.download(dir, names(&["new", "子目录"])).unwrap();
    assert_eq!(provider.items().len(), 2);
    assert!(provider.open(&names(&["other"]), 0).is_err());
    assert!(
        provider
            .open(&names(&["子目录", "..", "other"]), 0)
            .is_err()
    );
    assert!(provider.read_dir(&names(&["new"])).is_err());
    assert!(provider.read_dir(&names(&["子目录"])).unwrap().is_empty());
    let (mut reader, item) = provider.open(&names(&["new"]), 1).unwrap();
    assert_eq!(item.size, 5);
    let mut data = Vec::new();
    reader.read_to_end(&mut data).unwrap();
    assert_eq!(data, b"ello");
    storage.active.store(false, Ordering::Release);
    assert!(provider.open(&names(&["new"]), 0).is_err());
    assert!(reader.read(&mut [0]).is_err());
    assert!(storage.list(&[]).is_err());
}

#[test]
fn hardlinks_including_replacements_at_read_time_do_not_expose_private_files() {
    let (temp, storage) = fixture();
    let provider = storage
        .download(names(&["Downloads"]), names(&["公开.txt"]))
        .unwrap();
    let file = temp.path().join("Downloads/公开.txt");
    fs::remove_file(&file).unwrap();
    fs::hard_link(temp.path().join("Library/private"), file).unwrap();
    assert!(matches!(
        provider.open(&names(&["公开.txt"]), 0),
        Err(FileError::Denied)
    ));
}

#[cfg(target_os = "macos")]
#[test]
fn symlinks_are_excluded_from_lists_and_delayed_downloads() {
    use std::os::unix::fs::symlink;
    let (temp, storage) = fixture();
    let path = temp.path().join("Downloads/alias");
    fs::create_dir(&path).unwrap();
    let provider = storage
        .download(names(&["Downloads"]), names(&["alias"]))
        .unwrap();
    fs::remove_dir(&path).unwrap();
    symlink(temp.path().join("Library"), &path).unwrap();
    assert!(provider.read_dir(&names(&["alias"])).is_err());
    assert!(provider.open(&names(&["alias", "private"]), 0).is_err());
    assert_eq!(storage.list(&names(&["Downloads"])).unwrap().len(), 1);
}

#[test]
fn listing_pages_stay_bound_to_the_requested_directory() {
    let entries = (0..=PAGE)
        .map(|i| FileEntry {
            path: vec![i.to_string()],
            size: 0,
            mtime: None,
            kind: FileKind::File,
            target: None,
        })
        .collect();
    let listing = Listing {
        dir: names(&["Downloads"]),
        entries,
    };
    let Msg::Listing {
        id,
        entries,
        next: Some(next),
    } = listing.page(7, &listing.dir, 0).unwrap()
    else {
        panic!()
    };
    assert_eq!(id, 7);
    assert_eq!(entries.len(), PAGE);
    assert_eq!(next as usize, PAGE);
    assert!(listing.page(8, &[], next).is_err());
    assert!(listing.page(8, &listing.dir, u32::MAX).is_err());
    let Msg::Listing {
        entries,
        next: None,
        ..
    } = listing.page(8, &listing.dir, next).unwrap()
    else {
        panic!()
    };
    assert_eq!(entries[0].name(), PAGE.to_string());
}
