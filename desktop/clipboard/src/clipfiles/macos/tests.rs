//! Exercise staging with temporary directories and simulated transfers only.

use std::fs;
use std::io::Write;
use std::os::unix::fs::symlink;
use std::path::PathBuf;

use airhand_paths::DesktopPaths;
use airhand_proto::files::{FileEntry, FileKind};
use tempfile::{TempDir, tempdir};
use tokio::sync::oneshot;

use super::{Stage, Storage, receive, recover};
use crate::clipfiles::receive::transfer::save;

fn profile() -> (TempDir, Storage) {
    let root = tempdir().unwrap();
    let paths = DesktopPaths::isolated(root.path()).unwrap();
    airhand_paths::ensure_private_dir(&paths.controller).unwrap();
    (root, Storage::new(&paths, None))
}

fn pending(storage: &Storage) -> impl Iterator<Item = PathBuf> {
    storage.controller.read_dir().unwrap().filter_map(|e| {
        let e = e.unwrap();
        e.file_name()
            .to_str()?
            .starts_with("pending-receive-")
            .then(|| e.path())
    })
}

fn entry(path: &[&str], kind: FileKind) -> FileEntry {
    FileEntry {
        path: path.iter().map(|s| (*s).into()).collect(),
        kind,
        size: 0,
        mtime: None,
        target: None,
    }
}

#[tokio::test]
async fn saves_a_tree_without_overwriting_or_following_links() {
    let (_profile, storage) = profile();
    let dest = tempdir().unwrap();
    let out = dest.path();
    fs::create_dir(out.join("photos")).unwrap();
    fs::write(out.join("original"), b"keep").unwrap();
    symlink(out.join("original"), out.join("note.txt")).unwrap();
    let roots = [
        entry(&["photos"], FileKind::Dir),
        entry(&["note.txt"], FileKind::File),
    ];
    let tree = vec![
        entry(&["empty"], FileKind::Dir),
        entry(&["sub"], FileKind::Dir),
        entry(&["sub", "x:y"], FileKind::File),
        entry(&["sub", "x_y"], FileKind::File),
        entry(&["link"], FileKind::Link),
    ];
    let (_tx, rx) = oneshot::channel();
    let got = receive(&storage, out, rx, async |stage| {
        save(
            &roots,
            stage,
            async |path| {
                assert_eq!(path, ["photos"]);
                Ok(tree.clone())
            },
            async |path, _, mut f| {
                f.write_all(path.join("/").as_bytes())?;
                Ok(())
            },
            |_| {},
        )
        .await
    })
    .await
    .unwrap();
    assert_eq!(got, Some((2, 1)));
    assert!(out.join("photos (2)/empty").is_dir());
    assert_eq!(
        fs::read(out.join("photos (2)/sub/x_y")).unwrap(),
        b"photos/sub/x:y"
    );
    assert_eq!(
        fs::read(out.join("photos (2)/sub/x_y (2)")).unwrap(),
        b"photos/sub/x_y"
    );
    assert!(!out.join("photos (2)/link").exists());
    assert_eq!(fs::read(out.join("note (2).txt")).unwrap(), b"note.txt");
    assert_eq!(fs::read(out.join("note.txt")).unwrap(), b"keep");
    assert_eq!(out.read_dir().unwrap().count(), 5);
    assert_eq!(pending(&storage).count(), 0);
}

#[tokio::test]
async fn invalid_listing_discards_current_tree_and_keeps_completed_items() {
    let (_profile, storage) = profile();
    let dest = tempdir().unwrap();
    let roots = [
        entry(&["zero"], FileKind::File),
        entry(&["folder"], FileKind::Dir),
    ];
    let (_tx, rx) = oneshot::channel();
    let r = receive(&storage, dest.path(), rx, async |stage| {
        save(
            &roots,
            stage,
            async |_| Ok(vec![entry(&["..", "outside"], FileKind::File)]),
            async |_, _, _| Ok(()),
            |_| {},
        )
        .await
    })
    .await;
    assert!(r.is_err());
    assert!(dest.path().join("zero").is_file());
    assert_eq!(dest.path().read_dir().unwrap().count(), 1);
    assert_eq!(pending(&storage).count(), 0);
}

#[tokio::test]
async fn cancelling_a_stalled_read_removes_only_the_partial() {
    let (_profile, storage) = profile();
    let dest = tempdir().unwrap();
    let (tx, rx) = oneshot::channel();
    let (started, wait) = oneshot::channel();
    let transfer = receive(&storage, dest.path(), rx, async |stage| {
        fs::write(&stage.item, b"done")?;
        stage.publish("finished")?;
        fs::write(&stage.item, b"partial")?;
        started.send(()).unwrap();
        std::future::pending::<anyhow::Result<()>>().await
    });
    let stop = async {
        wait.await.unwrap();
        assert_eq!(pending(&storage).count(), 1);
        // Another controller opening or closing this profile must not reap a live job.
        recover(&storage).unwrap();
        assert_eq!(pending(&storage).count(), 1);
        assert_eq!(dest.path().read_dir().unwrap().count(), 2);
        drop(tx);
    };
    let (result, ()) = tokio::join!(transfer, stop);
    assert_eq!(result.unwrap(), None);
    assert_eq!(fs::read(dest.path().join("finished")).unwrap(), b"done");
    assert_eq!(dest.path().read_dir().unwrap().count(), 1);
    assert_eq!(pending(&storage).count(), 0);
}

#[test]
fn crash_recovery_uses_only_the_recorded_stage() {
    let (_profile, storage) = profile();
    let dest = tempdir().unwrap();
    let settings = storage.controller.join("profile.dat");
    fs::write(&settings, b"settings").unwrap();
    let other = dest
        .path()
        .join(".airhand-receive-00000000000000000000000000000000");
    fs::create_dir(&other).unwrap();
    fs::write(other.join("keep"), b"keep").unwrap();
    {
        let stage = Stage::create(&storage, dest.path()).unwrap();
        fs::create_dir(&stage.item).unwrap();
        symlink(&other, stage.item.join("outside")).unwrap();
        fs::write(stage.item.join("unfinished"), b"partial").unwrap();
        // Simulate a process killed before it could clean up. Only the recovery link survives.
    }
    recover(&storage).unwrap();
    recover(&storage).unwrap();
    assert_eq!(dest.path().read_dir().unwrap().count(), 1);
    assert_eq!(fs::read(other.join("keep")).unwrap(), b"keep");
    assert_eq!(pending(&storage).count(), 0);
    assert_eq!(fs::read(settings).unwrap(), b"settings");
}

#[test]
fn cleanup_refuses_a_replaced_folder_or_unrelated_record() {
    let (_profile, storage) = profile();
    let dest = tempdir().unwrap();
    let other = tempdir().unwrap();
    let stage = Stage::create(&storage, dest.path()).unwrap();
    let record = pending(&storage).next().unwrap();
    let path = fs::read_link(&record).unwrap();
    fs::remove_dir(&path).unwrap();
    symlink(other.path(), &path).unwrap();
    let keep = other.path().join(stage.item.file_name().unwrap());
    fs::write(&keep, b"keep").unwrap();
    assert!(stage.publish("wrong").is_err());
    assert!(recover(&storage).is_err());
    fs::remove_file(&record).unwrap();
    symlink(path.join("."), &record).unwrap();
    assert!(recover(&storage).is_err());
    assert_eq!(fs::read(&keep).unwrap(), b"keep");
    fs::remove_file(&record).unwrap();
    symlink(other.path(), &record).unwrap();
    assert!(recover(&storage).is_err());
    assert!(keep.exists());
}

#[test]
fn destinations_exclude_the_running_bundle_private_data_and_partial_trees() {
    let root = tempdir().unwrap();
    let paths = DesktopPaths::isolated(&root.path().join("Airhand")).unwrap();
    let app = root.path().join("Renamed.APP");
    let exe = app.join("Contents/MacOS/airhand");
    fs::create_dir_all(exe.parent().unwrap()).unwrap();
    fs::write(&exe, b"executable").unwrap();
    let launch = root.path().join("launch");
    symlink(&exe, &launch).unwrap();
    let storage = Storage::new(&paths, Some(launch));
    airhand_paths::ensure_private_dir(&storage.controller).unwrap();
    let alias = root.path().join("alias");
    symlink(&app, &alias).unwrap();
    for directory in [
        alias.join("Contents"),
        paths.controller,
        paths.preferences,
        paths.host,
        paths.cache,
        paths.runtime,
        paths.logs,
    ] {
        fs::create_dir_all(&directory).unwrap();
        assert!(
            Stage::create(&storage, &directory).is_err(),
            "{directory:?}"
        );
    }
    let stage = Stage::create(&storage, root.path()).unwrap();
    fs::create_dir(&stage.item).unwrap();
    assert!(Stage::create(&storage, &stage.item).is_err());
    stage.clean(&storage).unwrap();
    assert_eq!(pending(&storage).count(), 0);
    assert_eq!(fs::read(exe).unwrap(), b"executable");

    // A forged record cannot authorize recursive cleanup inside the app.
    let token = "1".repeat(32);
    let dir = app.join(format!(".airhand-receive-{token}"));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join(&token), b"keep").unwrap();
    symlink(
        dir.canonicalize().unwrap(),
        storage.controller.join(format!("pending-receive-{token}")),
    )
    .unwrap();
    assert!(recover(&storage).is_err());
    assert_eq!(fs::read(dir.join(token)).unwrap(), b"keep");
}

#[test]
fn recovery_refuses_redirected_profiles_locks_and_destinations() {
    let (_profile, storage) = profile();
    let root = tempdir().unwrap();
    let redirected = DesktopPaths::isolated(root.path()).unwrap();
    symlink(&storage.controller, &redirected.controller).unwrap();
    assert!(recover(&Storage::new(&redirected, None)).is_err());
    let lock = storage.controller.join(".receive.lock");
    let keep = root.path().join("keep");
    fs::write(&keep, b"keep").unwrap();
    symlink(&keep, &lock).unwrap();
    assert!(recover(&storage).is_err());
    fs::remove_file(lock).unwrap();
    assert_eq!(fs::read(keep).unwrap(), b"keep");

    let dest = root.path().join("destination");
    let moved = root.path().join("moved");
    fs::create_dir(&dest).unwrap();
    let stage = Stage::create(&storage, &dest).unwrap();
    fs::write(&stage.item, b"partial").unwrap();
    fs::rename(&dest, &moved).unwrap();
    symlink(&moved, &dest).unwrap();
    assert!(recover(&storage).is_err());
    assert_eq!(fs::read(&stage.item).unwrap(), b"partial");
    fs::remove_file(&dest).unwrap();
    fs::rename(moved, dest).unwrap();
    recover(&storage).unwrap();
    assert!(!stage.item.exists());
}

#[test]
fn a_missing_volume_does_not_block_another_receive() {
    let (_profile, storage) = profile();
    let disks = tempdir().unwrap();
    let first = disks.path().join("first");
    let second = disks.path().join("second");
    let offline = disks.path().join("offline");
    fs::create_dir(&first).unwrap();
    fs::create_dir(&second).unwrap();
    let stage = Stage::create(&storage, &first).unwrap();
    fs::write(stage.item, b"partial").unwrap();
    fs::rename(&first, &offline).unwrap();
    assert!(recover(&storage).is_err());
    let next = Stage::create(&storage, &second).unwrap();
    fs::write(&next.item, b"done").unwrap();
    next.publish("finished").unwrap();
    next.clean(&storage).unwrap();
    fs::rename(offline, &first).unwrap();
    recover(&storage).unwrap();
    assert_eq!(fs::read(second.join("finished")).unwrap(), b"done");
    assert_eq!(first.read_dir().unwrap().count(), 0);
    assert_eq!(pending(&storage).count(), 0);
}
