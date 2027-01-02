use std::fs;

use super::*;
use crate::runtime::tests::temp_cache;

fn partial(cache: &Path) -> (Job, File, PathBuf) {
    let (job, mut file) = Job::create(cache).unwrap();
    file.write_all(b"partial").unwrap();
    let dir = job.dir.path.clone();
    (job, file, dir)
}

fn abandoned(cache: &Path) -> PathBuf {
    let (_job, _file, dir) = partial(cache);
    dir
}

fn committed(cache: &Path) -> (Job, PathBuf) {
    let (job, file, dir) = partial(cache);
    job.commit(file).unwrap();
    (job, dir)
}

fn age(path: &Path) {
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(SystemTime::now() - STALE * 2)
        .unwrap();
}

fn later() -> SystemTime {
    SystemTime::now() + STALE * 2
}

#[test]
fn size_and_clear_agree_on_owned_stale_bytes_only() {
    let (_temp, cache) = temp_cache();
    assert_eq!(cache_size(&cache).unwrap(), 0);
    assert_eq!(clear_cache(&cache).unwrap(), 0);
    assert!(!cache.exists());
    let old = abandoned(&cache);
    let recent = abandoned(&cache);
    assert_eq!(clear_cache(&cache).unwrap(), 0);
    age(&old.join(PART));
    assert_eq!(cache_size(&cache).unwrap(), 0);
    age(&old.join(LOCK));
    let bytes = old.join(LOCK).metadata().unwrap().len() + 7;
    assert_eq!(cache_size(&cache).unwrap(), bytes);
    assert_eq!(fs::read(old.join(PART)).unwrap(), b"partial");
    assert_eq!(clear_cache(&cache).unwrap(), bytes);
    assert!(!old.exists());
    assert!(recent.join(PART).is_file());
    assert_eq!(clear_cache(&cache).unwrap(), 0);
}

#[test]
fn live_owner_and_independently_locked_files_are_skipped_even_when_old() {
    let (_temp, cache) = temp_cache();
    let (job, _, dir) = partial(&cache);
    assert_eq!(scan(&cache, true, later()).unwrap(), 0);
    assert!(dir.join(PART).is_file());
    drop(job);
    for name in [LOCK, PART] {
        let held = File::open(dir.join(name)).unwrap();
        held.try_lock().unwrap();
        assert_eq!(scan(&cache, true, later()).unwrap(), 0);
        assert!(dir.join(PART).is_file());
    }
    assert!(scan(&cache, true, later()).unwrap() > 0);
    assert!(!dir.exists());
}

#[test]
fn installer_outliving_the_worker_is_never_a_partial() {
    let (_temp, cache) = temp_cache();
    let (job, dir) = committed(&cache);
    assert!(job.package().is_ok());
    drop(job); // e.g. NSIS stopped the tray before starting the new version.
    assert_eq!(scan(&cache, false, later()).unwrap(), 0);
    assert_eq!(scan(&cache, true, later()).unwrap(), 0);
    assert_eq!(fs::read(dir.join(READY)).unwrap(), b"partial");
    // Even moving the package back cannot restore the invalidated marker.
    fs::rename(dir.join(READY), dir.join(PART)).unwrap();
    assert_eq!(scan(&cache, true, later()).unwrap(), 0);
    assert!(dir.join(PART).is_file());
}

#[cfg(unix)]
#[test]
fn committed_package_can_be_discarded_while_a_child_inherits_the_writer() {
    let (_temp, cache) = temp_cache();
    let (job, writer, dir) = partial(&cache);
    // Model a concurrent spawn before exec closes the child's CLOEXEC fd.
    // A duplicate shares the writer's flock, unlike an independent open.
    let inherited = writer.try_clone().unwrap();
    job.commit(writer).unwrap();
    job.discard().unwrap();
    assert!(!dir.exists());
    drop(inherited);
}

#[test]
fn foreign_jobs_and_unknown_entries_are_untouched() {
    let (_temp, cache) = temp_cache();
    let foreign = abandoned(&cache);
    let missing = abandoned(&cache);
    let extra = abandoned(&cache);
    let replaced = abandoned(&cache);
    fs::write(foreign.join(LOCK), b"foreign").unwrap();
    fs::remove_file(missing.join(LOCK)).unwrap();
    fs::write(extra.join("notes"), b"keep").unwrap();
    // Keep the original inode allocated, but put another private file at PART.
    fs::rename(replaced.join(PART), cache.join("original")).unwrap();
    fs::write(replaced.join(PART), b"unrelated").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(replaced.join(PART), fs::Permissions::from_mode(0o600)).unwrap();
    }
    let outside = cache.parent().unwrap().join("unrelated");
    let sibling = cache.join("updates").join("a".repeat(64));
    let odd_name = extra.parent().unwrap().join("job-unrelated");
    for dir in [&outside, &sibling, &odd_name] {
        fs::create_dir(dir).unwrap();
        fs::write(dir.join(PART), b"not ours").unwrap();
    }
    assert_eq!(scan(&cache, true, later()).unwrap(), 0);
    for dir in [
        foreign, missing, extra, replaced, outside, sibling, odd_name,
    ] {
        assert!(dir.join(PART).is_file());
    }
}

#[test]
fn hard_links_and_unexpected_installer_destinations_are_not_overwritten() {
    let (_temp, cache) = temp_cache();
    for name in [LOCK, PART] {
        let abandoned = abandoned(&cache);
        fs::hard_link(abandoned.join(name), cache.join(name)).unwrap();
        assert_eq!(scan(&cache, true, later()).unwrap(), 0);
        assert!(abandoned.join(PART).is_file());
    }
    let (job, writer, dir) = partial(&cache);
    fs::write(dir.join(READY), b"unknown").unwrap();
    assert!(job.commit(writer).is_err());
    assert_eq!(fs::read(dir.join(READY)).unwrap(), b"unknown");
}

#[test]
fn explicit_discard_refuses_unknown_entries_and_busy_packages() {
    let (_temp, cache) = temp_cache();
    let (job, dir) = committed(&cache);
    fs::write(dir.join("notes"), b"keep").unwrap();
    assert!(job.discard().is_err());
    assert_eq!(fs::read(dir.join("notes")).unwrap(), b"keep");
    assert!(dir.join(READY).is_file());

    let (job, dir) = committed(&cache);
    let busy = File::open(dir.join(READY)).unwrap();
    busy.try_lock().unwrap();
    assert!(job.discard().is_err());
    assert!(dir.join(READY).is_file());
}

#[test]
fn refuses_relative_or_parent_paths_before_creating_anything() {
    let (_temp, cache) = temp_cache();
    assert!(Job::create(Path::new("relative")).is_err());
    assert!(Job::create(&cache.join("../other")).is_err());
    assert!(!cache.exists());
}

#[cfg(unix)]
#[test]
fn private_permissions_are_enforced_without_repairing_foreign_entries() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let (_temp, cache) = temp_cache();
    let dir = abandoned(&cache);
    assert_eq!(dir.metadata().unwrap().mode() & 0o777, 0o700);
    assert_eq!(dir.join(PART).metadata().unwrap().mode() & 0o777, 0o600);
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(scan(&cache, true, later()).unwrap(), 0);
    assert!(dir.join(PART).exists());
    let updates = cache.join("updates");
    fs::set_permissions(&updates, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(Job::create(&cache).is_err());
    assert!(clear_cache(&cache).is_err());
    assert_eq!(updates.metadata().unwrap().mode() & 0o777, 0o777);
}

#[cfg(unix)]
#[test]
fn no_follow_including_ancestors_jobs_and_individual_files() {
    use std::os::unix::fs::symlink;
    let (_temp, cache) = temp_cache();
    let outside = cache.parent().unwrap().join("outside");
    fs::create_dir(&outside).unwrap();
    let linked = cache.parent().unwrap().join("linked");
    symlink(&outside, &linked).unwrap();
    assert!(Job::create(&linked.join("cache")).is_err());
    assert!(!outside.join("cache").exists());
    let real_job = abandoned(&cache);
    fs::rename(&real_job, outside.join("job")).unwrap();
    symlink(outside.join("job"), &real_job).unwrap();
    for name in [LOCK, PART] {
        let dir = abandoned(&cache);
        let target = outside.join(name);
        fs::rename(dir.join(name), &target).unwrap();
        symlink(&target, dir.join(name)).unwrap();
        assert_eq!(scan(&cache, true, later()).unwrap(), 0);
        assert!(target.is_file());
        assert!(dir.join(name).is_symlink());
    }
    assert!(outside.join("job").join(PART).is_file());
    fs::rename(cache.join("updates"), outside.join("updates")).unwrap();
    symlink(outside.join("updates"), cache.join("updates")).unwrap();
    assert!(clear_cache(&cache).is_err());
    assert!(Job::create(&cache).is_err());
}

#[cfg(windows)]
#[test]
fn rejects_a_reparse_point_before_descending_into_it() {
    let (_temp, cache) = temp_cache();
    let outside = cache.parent().unwrap().join("outside");
    fs::create_dir(&outside).unwrap();
    if let Err(e) = std::os::windows::fs::symlink_dir(&outside, &cache) {
        // Symlink creation can be prohibited by local policy. Never request
        // elevation or change machine settings to run a test.
        assert_eq!(e.raw_os_error(), Some(1314)); // ERROR_PRIVILEGE_NOT_HELD
        return;
    }
    assert!(Job::create(&cache).is_err());
    assert!(clear_cache(&cache).is_err());
    assert!(!outside.join("updates").exists());
}

#[cfg(unix)]
#[test]
fn moved_package_parent_is_not_reopened_for_install_or_discard() {
    let (_temp, cache) = temp_cache();
    let (job, dir) = committed(&cache);
    let replacement = cache.join("moved");
    fs::rename(&dir, &replacement).unwrap();
    std::os::unix::fs::symlink(&replacement, &dir).unwrap();
    assert!(job.package().is_err());
    assert!(job.discard().is_err());
    assert!(replacement.join(READY).is_file());
}
