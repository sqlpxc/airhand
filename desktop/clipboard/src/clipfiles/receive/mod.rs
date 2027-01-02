//! Explicit, cancellable downloads in the interactive desktop session. The window owns a
//! Job, and the platform keeps the worker alive until staging cleanup has completed.
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use airhand_link::files::RemoteOffer;
use tokio::sync::oneshot;

#[cfg(target_os = "macos")]
use super::macos::staging;
pub(super) mod resume;
#[cfg(windows)]
#[path = "windows.rs"]
mod staging;
pub(super) mod transfer;
pub use resume::{discard_partial, file_error, recover, save_resumable};
pub use staging::rename_exclusive;
pub use transfer::upload_component;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    Running,
    Complete { saved: usize, skipped: usize },
    Cancelled,
    Failed(String),
}

#[derive(Clone, Debug)]
pub struct Progress {
    pub done: u64,
    /// Unknown until the last top-level directory has been listed.
    pub total: Option<u64>,
    pub state: State,
}

#[derive(Clone)]
struct Control {
    progress: Arc<Mutex<Progress>>,
    cancel: Arc<Mutex<Option<oneshot::Sender<()>>>>,
}

impl Control {
    fn new(cancel: oneshot::Sender<()>) -> Self {
        Self {
            progress: Arc::new(Mutex::new(Progress {
                done: 0,
                total: None,
                state: State::Running,
            })),
            cancel: Arc::new(Mutex::new(Some(cancel))),
        }
    }

    fn cancel(&self) -> bool {
        self.cancel
            .lock()
            .unwrap()
            .take()
            .is_some_and(|tx| tx.send(()).is_ok())
    }
}

pub struct Job(Control);

impl Job {
    pub fn progress(&self) -> Progress {
        self.0.progress.lock().unwrap().clone()
    }

    /// Signal the worker even if it is blocked waiting for a list or the next file chunk.
    pub fn cancel(&mut self) {
        self.0.cancel();
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub(super) struct Worker {
    control: Control,
    thread: JoinHandle<()>,
}

impl Worker {
    pub(super) fn spawn(
        offer: RemoteOffer,
        dest: PathBuf,
        is_zh: bool,
        #[cfg(target_os = "macos")] storage: &'static staging::Storage,
        #[cfg(target_os = "macos")] notify: bool,
    ) -> io::Result<Self> {
        let (tx, rx) = oneshot::channel();
        let control = Control::new(tx);
        let progress = control.progress.clone();
        let thread = std::thread::Builder::new()
            .name("airhand-receive".into())
            .spawn(move || {
                let result = offer.runtime().block_on(async {
                    staging::receive(
                        #[cfg(target_os = "macos")]
                        storage,
                        &dest,
                        rx,
                        async |stage| {
                            transfer::download(
                                &offer,
                                stage,
                                |done, total| {
                                    let mut p = progress.lock().unwrap();
                                    p.done = done;
                                    p.total = total;
                                },
                                is_zh,
                                false,
                                None,
                            )
                            .await
                        },
                    )
                    .await
                });
                progress.lock().unwrap().state = match &result {
                    Ok(Some((saved, skipped))) => State::Complete {
                        saved: *saved,
                        skipped: *skipped,
                    },
                    Ok(None) => State::Cancelled,
                    Err(error) => State::Failed(format!("{error:#}")),
                };
                #[cfg(target_os = "macos")]
                super::macos::finished(result, notify);
            })?;
        Ok(Self { control, thread })
    }

    pub(super) fn job(&self) -> Job {
        Job(self.control.clone())
    }

    #[cfg(target_os = "macos")]
    pub(super) fn can_cancel(&self) -> bool {
        self.control.cancel.lock().unwrap().is_some()
    }

    #[cfg(target_os = "macos")]
    pub(super) fn cancel(&self) -> bool {
        self.control.cancel()
    }

    pub(super) fn stop_and_join(self) {
        self.control.cancel();
        let _ = self.thread.join();
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(super) fn mock(tx: oneshot::Sender<()>) -> Self {
        Self {
            control: Control::new(tx),
            thread: std::thread::spawn(|| ()),
        }
    }
}

#[cfg(windows)]
static WORKER: Mutex<Option<Worker>> = Mutex::new(None);

pub(super) fn unavailable(is_zh: bool) -> io::Error {
    io::Error::other(if is_zh {
        "正在接收其他文件或文件清单已失效，请稍后重新复制。"
    } else {
        "A transfer is in progress or this offer expired. Copy the files again."
    })
}

pub fn start(offer: RemoteOffer, dest: PathBuf, is_zh: bool) -> io::Result<Job> {
    if !offer.is_current() || offer.items().is_empty() || offer.image().is_some() {
        return Err(unavailable(is_zh));
    }
    #[cfg(target_os = "macos")]
    return super::macos::start(offer, dest, is_zh);
    #[cfg(windows)]
    {
        let mut slot = WORKER.lock().unwrap();
        if slot.as_ref().is_some_and(|w| !w.thread.is_finished()) {
            return Err(unavailable(is_zh));
        }
        let worker = Worker::spawn(offer, dest, is_zh)?;
        let job = worker.job();
        *slot = Some(worker);
        Ok(job)
    }
}

/// An authenticated file session supplies a validated destination. In a
/// Windows service the caller impersonates the signed-in user on this thread.
/// Never move disk operations to a pool or consult the service's profile.
pub fn save_blocking(
    offer: RemoteOffer,
    dest: &Path,
    cancel: oneshot::Receiver<()>,
    progress: impl FnMut(u64, Option<u64>),
) -> anyhow::Result<Option<(usize, usize)>> {
    save_session(offer, dest, cancel, progress, None)
}

/// Controller-side download, including the same profile protection used by
/// the clipboard picker. Runs off the foreground and transport executors.
pub fn download_blocking(
    offer: RemoteOffer,
    dest: &Path,
    cancel: oneshot::Receiver<()>,
    progress: impl FnMut(u64, Option<u64>),
    is_zh: bool,
) -> anyhow::Result<Option<(usize, usize)>> {
    save_session(offer, dest, cancel, progress, Some(is_zh))
}

fn save_session(
    offer: RemoteOffer,
    dest: &Path,
    cancel: oneshot::Receiver<()>,
    progress: impl FnMut(u64, Option<u64>),
    controller: Option<bool>,
) -> anyhow::Result<Option<(usize, usize)>> {
    anyhow::ensure!(
        offer.is_current() && !offer.items().is_empty() && offer.image().is_none(),
        "invalid file offer"
    );
    let progress = std::cell::RefCell::new(progress);
    let save = async |stage: &staging::Stage| {
        transfer::download(
            &offer,
            stage,
            |done, total| progress.borrow_mut()(done, total),
            controller.unwrap_or(false),
            controller.is_none(),
            None,
        )
        .await
    };
    offer
        .runtime()
        .block_on(with_stage(dest, cancel, controller.is_some(), save))
}

async fn with_stage<T>(
    dest: &Path,
    cancel: oneshot::Receiver<()>,
    _controller: bool,
    save: impl AsyncFnOnce(&staging::Stage) -> anyhow::Result<T>,
) -> anyhow::Result<Option<T>> {
    #[cfg(windows)]
    if _controller {
        staging::receive(dest, cancel, save).await
    } else {
        staging::receive_at(None, dest, cancel, save).await
    }
    #[cfg(target_os = "macos")]
    {
        let paths = airhand_paths::DesktopPaths::for_user()?;
        let storage = staging::Storage::new(&paths, std::env::current_exe().ok());
        staging::receive(&storage, dest, cancel, save).await
    }
}

/// macOS joins its worker through the existing inbox shutdown path.
#[cfg(windows)]
pub fn shutdown() {
    if let Some(worker) = WORKER.lock().unwrap().take() {
        worker.stop_and_join();
    }
    resume::shutdown();
}

/// Let the destination filesystem arbitrate case, Unicode normalization, and concurrent copies.
/// Every operation passed here creates a new entry exclusively (including the final rename).
pub(super) fn available_name<T>(
    parent: &Path,
    name: &str,
    mut create: impl FnMut(&Path) -> io::Result<T>,
) -> io::Result<T> {
    if !airhand_proto::files::valid_name(name) {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "invalid remote filename",
        ));
    }
    #[cfg(windows)]
    let name = super::local_name(name);
    #[cfg(target_os = "macos")]
    let name = name.replace(':', "_");
    let (stem, ext) = name
        .rfind('.')
        .filter(|&i| i > 0)
        .map_or((name.as_str(), ""), |i| name.split_at(i));
    for n in 1u32.. {
        let path = if n == 1 {
            parent.join(&name)
        } else {
            parent.join(format!("{stem} ({n}){ext}"))
        };
        match create(&path) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            result => return result,
        }
    }
    Err(io::Error::other("too many filename collisions"))
}
