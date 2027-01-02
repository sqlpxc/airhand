//! macOS receives clipboard offers only through an explicit folder picker.
//! The general pasteboard is independent.

macro_rules! tr {
    ($zh:literal, $en:literal) => {
        if $crate::clipfiles::macos::UI
            .get()
            .is_some_and(|ui| (ui.is_zh)())
        {
            format!($zh)
        } else {
            format!($en)
        }
    };
}

pub(super) mod staging;

use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use airhand_link::files::RemoteOffer;
use anyhow::Result;
use objc2::MainThreadMarker;
use objc2_app_kit::{
    NSAlert, NSApplication, NSModalPanelWindowLevel, NSModalResponseOK, NSOpenPanel, NSWindow,
};
use objc2_foundation::NSString;

use super::receive::{self, Worker};

struct Ui {
    storage: staging::Storage,
    is_zh: fn() -> bool,
    refresh: Box<dyn Fn() + Send + Sync>,
}

static UI: OnceLock<Ui> = OnceLock::new();

#[derive(Default)]
struct Inbox {
    offer: Option<Arc<RemoteOffer>>,
    choosing: bool,
    job: Option<Worker>,
    stopped: bool,
}

fn inbox() -> &'static Mutex<Inbox> {
    static INBOX: OnceLock<Mutex<Inbox>> = OnceLock::new();
    INBOX.get_or_init(Default::default)
}

/// Called once after opening the desktop profile, including in controller-only
/// mode. `refresh` may run on a network or receive thread; it only signals the UI.
pub fn init_desktop(
    paths: &airhand_paths::DesktopPaths,
    is_zh: fn() -> bool,
    refresh: impl Fn() + Send + Sync + 'static,
) {
    UI.get_or_init(|| {
        receive::recover();
        let storage = staging::Storage::new(paths, std::env::current_exe().ok());
        if let Err(e) = staging::recover(&storage) {
            tracing::warn!("cleaning up an interrupted file transfer: {e}");
        }
        Ui {
            storage,
            is_zh,
            refresh: Box::new(refresh),
        }
    });
}

// A status-item click need not activate Airhand. On macOS 14+ activation
// can also be declined, so give the picker and alerts the modal panel level.
fn front_panel(mtm: MainThreadMarker, window: &NSWindow) {
    #[allow(deprecated)]
    NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
    window.setLevel(NSModalPanelWindowLevel);
}

fn refresh() {
    if let Some(ui) = UI.get() {
        (ui.refresh)();
    }
}

pub(super) fn apply(offer: &Arc<RemoteOffer>) {
    let mut state = inbox().lock().unwrap();
    let stopped = state.stopped;
    if !stopped && offer.is_current() {
        state.offer = Some(offer.clone());
    }
    drop(state);
    offer.ready();
    // Even an already superseded announcement can invalidate the visible one.
    if !stopped {
        refresh();
    }
}

pub(super) fn withdraw(key: u64) {
    let mut state = inbox().lock().unwrap();
    if state.offer.as_ref().is_some_and(|o| o.key() == key) {
        state.offer = None;
        drop(state);
        refresh();
    }
}

impl Inbox {
    fn available(&self) -> Option<&Arc<RemoteOffer>> {
        if self.stopped || self.choosing || self.job.is_some() {
            return None;
        }
        self.offer
            .as_ref()
            .filter(|o| !o.items().is_empty() && o.is_current())
    }
}

pub(crate) fn available(key: u64) -> bool {
    UI.get().is_some()
        && inbox()
            .lock()
            .unwrap()
            .available()
            .is_some_and(|o| o.key() == key)
}

pub fn menu_item() -> (&'static str, String, bool) {
    let state = inbox().lock().unwrap();
    if state.job.as_ref().is_some_and(Worker::can_cancel) {
        (
            "cancel_receive",
            tr!("取消接收文件", "Cancel file transfer"),
            true,
        )
    } else {
        (
            "receive_files",
            tr!("接收文件到…", "Receive files to…"),
            UI.get().is_some() && state.available().is_some(),
        )
    }
}

pub fn cancel() {
    let cancelled = inbox()
        .lock()
        .unwrap()
        .job
        .as_ref()
        .is_some_and(Worker::cancel);
    if cancelled {
        refresh();
    }
}

/// The desktop transfer panel uses the same exclusive inbox as the menu.
/// Check the exact selection again after the folder picker closes.
pub(super) fn start(offer: RemoteOffer, dest: PathBuf, is_zh: bool) -> io::Result<receive::Job> {
    let ui = UI
        .get()
        .ok_or_else(|| io::Error::other("file inbox unavailable"))?;
    let mut state = inbox().lock().unwrap();
    if !state.available().is_some_and(|current| **current == offer) {
        return Err(receive::unavailable(is_zh));
    }
    let worker = Worker::spawn(offer, dest, is_zh, &ui.storage, false)?;
    let job = worker.job();
    state.job = Some(worker);
    drop(state);
    refresh();
    Ok(job)
}

/// Snapshot before showing the panel. A copy in another session while the panel is open
/// cannot switch which files the user is accepting.
pub fn choose(expected: Option<u64>) -> bool {
    let (Some(mtm), Some(ui)) = (MainThreadMarker::new(), UI.get()) else {
        return false;
    };
    let offer = {
        let mut state = inbox().lock().unwrap();
        let Some(offer) = state.available().cloned() else {
            return false;
        };
        if expected.is_some_and(|key| key != offer.key()) {
            return false;
        }
        state.choosing = true;
        offer
    };
    refresh();
    let panel = NSOpenPanel::openPanel(mtm);
    panel.setCanChooseFiles(false);
    panel.setCanChooseDirectories(true);
    panel.setCanCreateDirectories(true);
    panel.setAllowsMultipleSelection(false);
    let count = offer.items().len();
    let first = offer.items()[0].name();
    panel.setMessage(Some(&NSString::from_str(&tr!(
        "选择接收“{first}”等 {count} 项的文件夹。",
        "Choose a folder for {count} item(s), starting with “{first}”."
    ))));
    panel.setPrompt(Some(&NSString::from_str(&tr!("接收", "Receive"))));
    front_panel(mtm, &panel);
    let dest = (panel.runModal() == NSModalResponseOK)
        .then(|| panel.URL().and_then(|u| u.to_file_path()))
        .flatten();
    let mut state = inbox().lock().unwrap();
    state.choosing = false;
    let result = match dest {
        // A peer can reuse a clip number. Only accept the exact snapshot
        // described by the picker, not a replacement with the same key.
        Some(dest) if state.available().is_some_and(|o| Arc::ptr_eq(o, &offer)) => Worker::spawn(
            offer.as_ref().clone(),
            dest,
            (ui.is_zh)(),
            &ui.storage,
            true,
        )
        .map(|job| state.job = Some(job))
        .map_err(|e| e.to_string()),
        Some(_) if !state.stopped => Err(tr!(
            "文件清单已改变，请重新选择“接收文件到…”。",
            "The file offer changed. Choose Receive files to… again."
        )),
        _ => Ok(()),
    };
    drop(state);
    refresh();
    if let Err(e) = result {
        message_box(&e);
    }
    true
}

fn message_box(message: &str) {
    if inbox().lock().unwrap().stopped {
        return;
    }
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(message));
    alert.addButtonWithTitle(&NSString::from_str(&tr!("好", "OK")));
    front_panel(mtm, &alert.window());
    alert.runModal();
}

pub(super) fn finished(result: Result<Option<(usize, usize)>>, notify: bool) {
    let mut state = inbox().lock().unwrap();
    state.job = None;
    let stopped = state.stopped;
    drop(state);
    if stopped {
        return;
    }
    refresh();
    if !notify {
        return;
    }
    let message = match result {
        Ok(Some((n, 0))) => tr!("已接收 {n} 项。", "Received {n} item(s)."),
        Ok(Some((n, skipped))) => tr!(
            "已接收 {n} 项，跳过了 {skipped} 个链接或不支持的项目。",
            "Received {n} item(s). Skipped {skipped} links or unsupported entries."
        ),
        Ok(None) => return,
        Err(e) => tr!(
            "接收文件失败。\n{e:#}",
            "Could not receive the files.\n{e:#}"
        ),
    };
    dispatch2::DispatchQueue::main().exec_async(move || message_box(&message));
}

/// The worker must finish before uninstall removes its recovery record or resets permissions.
pub fn shutdown() -> io::Result<()> {
    receive::resume::shutdown();
    let Some(ui) = UI.get() else {
        // No profile was opened: don't resolve or touch a recovery directory.
        return Ok(());
    };
    let job = {
        let mut state = inbox().lock().unwrap();
        state.stopped = true;
        state.offer = None;
        state.job.take()
    };
    if let Some(job) = job {
        job.stop_and_join();
    }
    staging::recover(&ui.storage)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::oneshot;

    #[test]
    fn menu_reads_the_current_language_and_refreshes_after_unlocking() {
        static ZH: AtomicBool = AtomicBool::new(false);
        let profile = tempfile::tempdir().unwrap();
        let paths = airhand_paths::DesktopPaths::isolated(profile.path()).unwrap();
        airhand_paths::ensure_private_dir(&paths.controller).unwrap();
        let (changed, changes) = std::sync::mpsc::channel();
        init_desktop(
            &paths,
            || ZH.load(Ordering::Relaxed),
            move || {
                // A desktop callback must be free to query the new menu immediately.
                assert!(inbox().try_lock().is_ok());
                changed.send(menu_item()).unwrap();
            },
        );
        assert_eq!(
            menu_item(),
            ("receive_files", "Receive files to…".into(), false)
        );
        ZH.store(true, Ordering::Relaxed);
        assert_eq!(menu_item(), ("receive_files", "接收文件到…".into(), false));

        // No AppKit or clipboard calls: simulate an outstanding transfer and
        // its normal cancellation/completion path, with no remote session.
        let (tx, mut rx) = oneshot::channel();
        inbox().lock().unwrap().job = Some(Worker::mock(tx));
        assert_eq!(menu_item(), ("cancel_receive", "取消接收文件".into(), true));
        ZH.store(false, Ordering::Relaxed);
        assert_eq!(
            menu_item(),
            ("cancel_receive", "Cancel file transfer".into(), true)
        );
        cancel();
        rx.try_recv().unwrap();
        assert_eq!(
            changes.try_recv().unwrap(),
            ("receive_files", "Receive files to…".into(), false)
        );
        cancel();
        assert!(changes.try_recv().is_err());
        finished(Ok(None), true);
        assert_eq!(changes.try_recv().unwrap(), menu_item());
        shutdown().unwrap();
        assert!(!menu_item().2);
    }
}
