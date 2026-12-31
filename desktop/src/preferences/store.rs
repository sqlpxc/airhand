//! Per-user UI settings. The window size is saved separately on close.
use std::{path::Path, time::Duration};

use airhand_host::{
    i18n::{self, Lang},
    theme::Theme,
};
use airhand_paths::{DesktopPaths, lock_directory, read_regular, write_atomic, write_new};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::sync::{oneshot, watch};

use super::Appearance;
use super::geometry::{Geometries, WindowGeometry};
use crate::input::mapping::Keymaps;
use crate::{remote::Toolbar, ui::SavedSize};

const SETTINGS: &str = "settings.json";
const WINDOW: &str = "window.json";
const KEYMAPS: &str = "keymaps.json";
const WINDOWS: &str = "windows.json";
const KEYMAP_LIMIT: u64 = 1024 * 1024;
const JSON_LIMIT: u64 = 64 * 1024;
const GEOMETRY_LIMIT: u64 = 64 * 1024;

type Job = Box<dyn FnOnce(&DesktopPaths) + Send>;

/// Submit synchronously in UI event order, not when an async task first gets
/// polled. Dropping a reply (e.g. closing a window) never cancels a write.
#[derive(Clone)]
pub(crate) struct Worker {
    jobs: async_channel::Sender<Job>,
    finished: watch::Receiver<bool>,
}

impl Worker {
    pub(crate) fn start(paths: DesktopPaths) -> Self {
        // Only discrete edits and window releases, never resize events. Bound
        // the backlog even if another process holds the directory lock.
        let (jobs, queue) = async_channel::bounded::<Job>(64);
        let (done, finished) = watch::channel(false);
        if let Err(e) = std::thread::Builder::new()
            .name("airhand-preferences".into())
            .spawn(move || {
                while let Ok(job) = queue.recv_blocking() {
                    job(&paths);
                }
                let _ = done.send(true);
            })
        {
            tracing::warn!("could not start preferences worker: {e}");
        }
        Self { jobs, finished }
    }

    pub(super) fn submit<T: Send + 'static>(
        &self,
        work: impl FnOnce(&DesktopPaths) -> T + Send + 'static,
    ) -> oneshot::Receiver<T> {
        let (tx, rx) = oneshot::channel();
        let job: Job = Box::new(move |paths| {
            let _ = tx.send(work(paths));
        });
        if self.jobs.try_send(job).is_err() {
            // Dropping the job also notifies the caller through its reply.
            tracing::warn!("could not queue preferences operation");
        }
        rx
    }

    /// Closing the queue preserves all accepted jobs, including a final size
    /// save. A stuck filesystem must not keep the old binary alive indefinitely.
    pub(crate) async fn shutdown(&self) {
        self.jobs.close();
        let mut finished = self.finished.clone();
        if !matches!(
            tokio::time::timeout(Duration::from_secs(2), finished.wait_for(|done| *done)).await,
            Ok(Ok(_))
        ) {
            tracing::warn!("preferences worker did not finish flushing");
        }
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) struct Settings {
    pub appearance: Appearance,
    pub toolbar: Toolbar,
}

impl Settings {
    pub fn defaults() -> Self {
        Self {
            appearance: Appearance {
                language: i18n::system(),
                theme: Theme::System,
                reduce_motion: false,
            },
            toolbar: Toolbar::default(),
        }
    }

    fn save(&self, dir: &Path) -> Result<()> {
        write_atomic(&dir.join(SETTINGS), &serde_json::to_vec_pretty(self)?)
    }
}

fn json<T: DeserializeOwned>(bytes: Option<Vec<u8>>) -> Result<Option<T>> {
    Ok(bytes
        .map(|data| serde_json::from_slice(&data))
        .transpose()?)
}

fn current(dir: &Path) -> Result<Option<Settings>> {
    json(read_regular(&dir.join(SETTINGS), JSON_LIMIT)?)
}

// Mappings are local input preferences, not credentials or portable device
// imports. A corrupt file must not prevent pairing or reset the appearance.
pub(super) fn keymaps(paths: &DesktopPaths) -> Result<Keymaps> {
    let maps: Keymaps = json(read_regular(
        &paths.preferences.join(KEYMAPS),
        KEYMAP_LIMIT,
    )?)?
    .unwrap_or_default();
    maps.validate().map_err(anyhow::Error::msg)?;
    Ok(maps)
}

pub(super) fn save_keymaps(paths: &DesktopPaths, before: &Keymaps, after: &Keymaps) -> Result<()> {
    let _guard = lock_directory(&paths.preferences)?;
    ensure!(
        &keymaps(paths)? == before,
        "keyboard mappings changed elsewhere"
    );
    after.validate().map_err(anyhow::Error::msg)?;
    let bytes = serde_json::to_vec(after)?;
    ensure!(bytes.len() as u64 <= KEYMAP_LIMIT, "too many shortcuts");
    write_atomic(&paths.preferences.join(KEYMAPS), &bytes)
}

// 会话窗口几何按设备记忆；损坏的文件绝不能阻止连接或覆盖外观。
pub(super) fn geometries(paths: &DesktopPaths) -> Result<Geometries> {
    let saved: Geometries = json(read_regular(
        &paths.preferences.join(WINDOWS),
        GEOMETRY_LIMIT,
    )?)?
    .unwrap_or_default();
    saved.validate().map_err(anyhow::Error::msg)?;
    Ok(saved)
}

// 锁内读-改-写：两个会话窗口同时关闭时各自的保存不会互相覆盖。
pub(super) fn save_geometry(
    paths: &DesktopPaths,
    host_key: &str,
    geometry: WindowGeometry,
) -> Result<()> {
    let dir = &paths.preferences;
    let _guard = lock_directory(dir)?;
    let mut saved = geometries(paths)?;
    saved.devices.insert(host_key.to_owned(), geometry);
    saved.validate().map_err(anyhow::Error::msg)?;
    let bytes = serde_json::to_vec(&saved)?;
    ensure!(
        bytes.len() as u64 <= GEOMETRY_LIMIT,
        "too many remembered windows"
    );
    write_atomic(&dir.join(WINDOWS), &bytes)
}

// 删除设备时同步清除其窗口几何记忆。
pub(super) fn forget_geometry(paths: &DesktopPaths, host_key: &str) -> Result<()> {
    let dir = &paths.preferences;
    let _guard = lock_directory(dir)?;
    let mut saved = geometries(paths)?;
    if saved.devices.remove(host_key).is_none() {
        return Ok(());
    }
    write_atomic(&dir.join(WINDOWS), &serde_json::to_vec(&saved)?)
}

pub(super) fn load_or_create(paths: &DesktopPaths) -> Result<Settings> {
    let dir = &paths.preferences;
    let _guard = lock_directory(dir)?;
    if let Some(saved) = current(dir)? {
        return Ok(saved);
    }
    let mut settings = Settings::defaults();
    if std::env::var_os("AIRHAND_TEST_PROFILE").is_some() {
        settings.appearance = Appearance {
            language: Lang::Zh,
            theme: Theme::Light,
            reduce_motion: false,
        };
    }
    write_new(&dir.join(SETTINGS), &serde_json::to_vec_pretty(&settings)?)?;
    Ok(settings)
}

fn required(dir: &Path) -> Result<Settings> {
    current(dir)?.context("missing preferences; reset appearance to start over")
}

pub(super) fn edit(paths: &DesktopPaths, change: impl FnOnce(&mut Settings)) -> Result<()> {
    let dir = &paths.preferences;
    let _guard = lock_directory(dir)?;
    let mut settings = required(dir)?;
    change(&mut settings);
    settings.save(dir)
}

pub(super) fn load_size(paths: &DesktopPaths) -> Option<SavedSize> {
    json(read_regular(&paths.preferences.join(WINDOW), 1024).ok()?).ok()?
}

pub(super) fn save_size(paths: &DesktopPaths, size: SavedSize) -> Result<()> {
    let dir = &paths.preferences;
    let _guard = lock_directory(dir)?;
    write_atomic(&dir.join(WINDOW), &serde_json::to_vec(&size)?)
}

fn remove(path: &Path) -> Result<()> {
    match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
        Ok(meta) => ensure!(
            meta.is_file() && !airhand_paths::is_link(&meta),
            "not a preference file"
        ),
    }
    Ok(std::fs::remove_file(path)?)
}

pub(super) fn reset(paths: &DesktopPaths) -> Result<Settings> {
    let dir = &paths.preferences;
    let _guard = lock_directory(dir)?;
    let defaults = Settings::defaults();
    defaults.save(dir)?;
    remove(&dir.join(WINDOW))?;
    remove(&dir.join(WINDOWS))?;
    Ok(defaults)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn keymaps_round_trip_without_overwriting_stale_or_damaged_data() {
        let root = tempfile::tempdir().unwrap();
        let p = DesktopPaths::isolated(root.path()).unwrap();
        load_or_create(&p).unwrap();
        let blank = keymaps(&p).unwrap();
        let customized:Keymaps=serde_json::from_str(r#"{"global":[{"name":"Switch","source":"F9","target":"Alt+Tab","enabled":true,"pinned":true}],"devices":{}}"#).unwrap();
        save_keymaps(&p, &blank, &customized).unwrap();
        assert!(save_keymaps(&p, &blank, &blank).is_err());
        reset(&p).unwrap();
        assert_eq!(keymaps(&p).unwrap(), customized);
        let file = p.preferences.join(KEYMAPS);
        write_atomic(&file, b"{").unwrap();
        assert!(keymaps(&p).is_err());
        assert!(save_keymaps(&p, &blank, &customized).is_err());
        assert_eq!(fs::read(file).unwrap(), b"{");
    }

    #[tokio::test]
    async fn worker_submits_off_thread_in_order_and_flushes_unobserved_writes() {
        let root = tempfile::tempdir().unwrap();
        let p = DesktopPaths::isolated(root.path()).unwrap();
        let worker = Worker::start(p.clone());
        let ui = std::thread::current().id();
        let (resume, paused) = std::sync::mpsc::channel();
        let (started, running) = oneshot::channel();
        let first = worker.submit(move |_| {
            started.send(std::thread::current().id()).unwrap();
            paused.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        assert_ne!(running.await.unwrap(), ui);

        let toolbar: Toolbar = serde_json::from_str(r#"{"edge":"left","pinned":false}"#).unwrap();
        let size: SavedSize = serde_json::from_str(r#"{"width":1234,"height":900}"#).unwrap();
        let loaded = worker.submit(load_or_create);
        drop(worker.submit(|p| edit(p, |s| s.appearance.theme = Theme::Light)));
        drop(worker.submit(move |p| edit(p, |s| s.toolbar = toolbar)));
        drop(worker.submit(|p| edit(p, |s| s.appearance.theme = Theme::Dark)));
        // GPUI creates the quit future, releases the window, then polls it.
        let quit = worker.shutdown();
        drop(worker.submit(move |p| save_size(p, size)));
        assert!(!p.preferences.exists());
        resume.send(()).unwrap();
        quit.await;
        first.await.unwrap();
        loaded.await.unwrap().unwrap();
        let saved = load_or_create(&p).unwrap();
        assert_eq!(saved.toolbar, toolbar);
        assert_eq!(saved.appearance.theme, Theme::Dark);
        assert!(load_size(&p).unwrap().valid());
        // The post-run fallback may observe an already completed GPUI drain.
        worker.shutdown().await;
        assert!(worker.submit(reset).await.is_err());
    }

    #[tokio::test]
    async fn reset_follows_pending_preference_and_window_writes() {
        let root = tempfile::tempdir().unwrap();
        let p = DesktopPaths::isolated(root.path()).unwrap();
        let worker = Worker::start(p.clone());
        let load = worker.submit(load_or_create);
        let motion = worker.submit(|p| edit(p, |s| s.appearance.reduce_motion = true));
        let size: SavedSize = serde_json::from_str(r#"{"width":1234,"height":900}"#).unwrap();
        let window = worker.submit(move |p| save_size(p, size));
        let reset = worker.submit(reset);
        let edit = worker.submit(|p| edit(p, |s| s.appearance.theme = Theme::Dark));
        worker.shutdown().await;
        load.await.unwrap().unwrap();
        motion.await.unwrap().unwrap();
        window.await.unwrap().unwrap();
        reset.await.unwrap().unwrap();
        edit.await.unwrap().unwrap();
        let saved = load_or_create(&p).unwrap();
        assert!(!saved.appearance.reduce_motion);
        assert_eq!(saved.appearance.theme, Theme::Dark);
        assert!(!p.preferences.join(WINDOW).exists());
    }

    #[test]
    fn fresh_settings_are_complete_and_reset_only_affects_appearance_files() {
        let root = tempfile::tempdir().unwrap();
        let p = DesktopPaths::isolated(root.path()).unwrap();
        let settings = load_or_create(&p).unwrap();
        let expected = if std::env::var_os("AIRHAND_TEST_PROFILE").is_some() {
            (Lang::Zh, Theme::Light)
        } else {
            (i18n::system(), Theme::System)
        };
        assert_eq!(
            (settings.appearance.language, settings.appearance.theme),
            expected
        );
        assert!(!settings.appearance.reduce_motion);
        assert_eq!(settings.toolbar, Toolbar::default());
        assert!(!p.preferences.join(WINDOW).exists());
        let saved = br#"{
            "appearance": {"language":"zh","theme":"light"},
            "toolbar": {"edge":"bottom","pinned":false}
        }"#;
        let file = p.preferences.join(SETTINGS);
        fs::write(&file, saved).unwrap();
        let settings = load_or_create(&p).unwrap();
        assert!(!settings.appearance.reduce_motion);
        assert_ne!(settings.toolbar, Toolbar::default());
        assert_eq!(fs::read(file).unwrap(), saved);
        write_new(
            &p.preferences.join(WINDOW),
            br#"{"width":1234,"height":900}"#,
        )
        .unwrap();
        let untouched = [
            p.controller.join("profile.dat"),
            p.host.join("untouched"),
            p.preferences.join("untouched"),
        ];
        for file in &untouched {
            write_new(file, b"keep").unwrap();
        }
        reset(&p).unwrap();
        let settings = load_or_create(&p).unwrap();
        assert_eq!(settings.appearance.language, i18n::system());
        assert_eq!(settings.appearance.theme, Theme::System);
        assert_eq!(settings.toolbar, Toolbar::default());
        assert!(!p.preferences.join(WINDOW).exists());
        for file in untouched {
            assert_eq!(fs::read(file).unwrap(), b"keep");
        }
    }

    #[test]
    fn motion_and_toolbar_survive_theme_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = DesktopPaths::isolated(tmp.path()).unwrap();
        let file = paths.preferences.join(SETTINGS);
        write_new(
            &file,
            br#"{
            "appearance":{"language":"zh","theme":"dark","reduce_motion":true},
            "toolbar":{"edge":"left","pinned":false}
        }"#,
        )
        .unwrap();
        let before = load_or_create(&paths).unwrap();
        assert_eq!(before.appearance.theme, Theme::Dark);
        assert!(before.appearance.reduce_motion);
        edit(&paths, |s| s.appearance.theme = Theme::Light).unwrap();
        let after = load_or_create(&paths).unwrap();
        assert_eq!(after.appearance.language, Lang::Zh);
        assert!(after.appearance.reduce_motion);
        assert_eq!(after.toolbar, before.toolbar);
    }

    #[tokio::test]
    async fn damaged_preferences_are_not_overwritten_by_defaults_or_queued_edits() {
        let root = tempfile::tempdir().unwrap();
        let p = DesktopPaths::isolated(root.path()).unwrap();
        let file = p.preferences.join(SETTINGS);
        write_new(&file, b"{").unwrap();
        let worker = Worker::start(p.clone());
        let load = worker.submit(load_or_create);
        let save = worker.submit(|p| edit(p, |s| s.appearance.theme = Theme::Dark));
        assert!(load.await.unwrap().is_err());
        assert!(save.await.unwrap().is_err());
        assert_eq!(fs::read(&file).unwrap(), b"{");
        let reset = worker.submit(reset);
        worker.shutdown().await;
        reset.await.unwrap().unwrap();
        assert_eq!(load_or_create(&p).unwrap().appearance.theme, Theme::System);
    }

    #[test]
    fn geometries_round_trip_and_reset_clears_them() {
        let root = tempfile::tempdir().unwrap();
        let p = DesktopPaths::isolated(root.path()).unwrap();
        load_or_create(&p).unwrap();
        let key = "a".repeat(64);
        let geometry: WindowGeometry = serde_json::from_str(
            r#"{"x":120.0,"y":60.0,"width":1280.0,"height":800.0,"maximized":true}"#,
        )
        .unwrap();
        save_geometry(&p, &key, geometry).unwrap();
        assert_eq!(geometries(&p).unwrap().devices[&key], geometry);
        let other = "b".repeat(64);
        save_geometry(
            &p,
            &other,
            WindowGeometry {
                x: 0.,
                y: 0.,
                width: 1024.,
                height: 768.,
                maximized: false,
            },
        )
        .unwrap();
        assert_eq!(geometries(&p).unwrap().devices.len(), 2);
        forget_geometry(&p, &key).unwrap();
        assert!(!geometries(&p).unwrap().devices.contains_key(&key));
        // 损坏的几何文件不被新保存覆盖，与 keymaps 同一约定。
        let file = p.preferences.join(WINDOWS);
        write_atomic(&file, b"{").unwrap();
        assert!(geometries(&p).is_err());
        assert!(save_geometry(&p, &key, geometry).is_err());
        assert_eq!(fs::read(&file).unwrap(), b"{");
        reset(&p).unwrap();
        assert!(!file.exists());
    }
}
