//! A file-only session has no screen, audio, input or system clipboard.
//! Serialize file operations off the session loop so slow disks never block
//! policy changes, disconnect or cancellation.
mod account;
mod storage;
#[cfg(test)]
mod tests;

use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use airhand_clipboard::clipfiles::receive;
use airhand_link::files::{FileChannel, Files, ManagerEvent, RemoteOffer};
use airhand_link::host::{Acks, Admitted, Gate, Outbox, Platform, Request, Senders, Start};
use airhand_proto::files::{FileEntry, FileError, ManagerMsg as Msg, PAGE};
use airhand_proto::session::{ByeReason, HostHello, HostMsg};
use anyhow::{Result, ensure};
use tokio::sync::{mpsc, oneshot};

use super::{gate::DesktopGate, power};
use account::Account;
use storage::Storage;

struct NoVideo;
impl Acks for NoVideo {
    fn ack(&self, _: u8, _: u32, _: u64) {}
}

pub(super) struct FileSession {
    id: u64,
    identity: (Arc<DesktopGate>, IpAddr, Admitted),
    out: Outbox,
    files: Option<Files>,
    channel: Option<FileChannel>,
    commands: Option<mpsc::Sender<Work>>,
    cancel: Option<(u32, oneshot::Sender<()>)>,
    active: Arc<AtomicBool>,
    revoked: tokio::sync::watch::Receiver<()>,
    permission: tokio::sync::watch::Receiver<bool>,
    _up: Option<power::StayUp>,
}

impl FileSession {
    pub(super) fn new(
        id: u64,
        senders: Senders,
        identity: (Arc<DesktopGate>, IpAddr, Admitted),
    ) -> Self {
        let channel = senders.files.as_ref().and_then(Files::manager);
        Self {
            id,
            revoked: identity.0.file_revocation(),
            permission: super::file_access::subscribe(),
            identity,
            channel,
            out: senders.out,
            files: senders.files,
            commands: None,
            cancel: None,
            active: Arc::new(AtomicBool::new(false)),
            _up: None,
        }
    }

    fn allowed(&self) -> bool {
        let (gate, _, admitted) = &self.identity;
        gate.file_manager()
            && !self.permission.has_changed().unwrap_or(true)
            && gate.is_known(&admitted.key)
    }
}

impl Drop for FileSession {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
        // Dropping the oneshot also cancels a pending read. A blocking worker
        // must not keep a previously authorized offer alive on teardown.
        self.cancel.take();
        if let Some(files) = &self.files {
            files.close();
        }
    }
}

impl Platform for FileSession {
    type Event = Option<ManagerEvent>;

    fn acks(&self) -> Arc<dyn Acks> {
        Arc::new(NoVideo)
    }

    async fn start(&mut self, _: Start) -> Result<()> {
        ensure!(self.channel.is_some(), "missing file channel");
        let (hostname, os) = crate::sysinfo::host_identity();
        self.out.send(&HostMsg::Hello(HostHello {
            hostname,
            os,
            version: crate::config::VERSION.into(),
            platform: super::session::PLATFORM,
            displays: vec![],
            codecs: vec![],
            actions: vec![],
            shown: vec![],
            streams: 0,
            touch: false,
        }))?;
        Ok(())
    }

    fn confirmed(&mut self) {
        let (commands, mut rx) = mpsc::channel(8);
        self.commands = Some(commands);
        if !self.allowed() {
            return;
        }
        let (gate, ip, admitted) = &self.identity;
        gate.admitted(self.id, *ip, admitted);
        self._up = Some(power::stay_up());
        let files = self.files.clone().expect("file channel checked at start");
        let active = self.active.clone();
        let permission = self.permission.clone();
        active.store(true, Ordering::Release);
        let worker = std::thread::Builder::new()
            .name("airhand-file-manager".into())
            .spawn(move || {
                let storage = Account::current()
                    .map(|account| {
                        Arc::new(Storage {
                            account,
                            active: active.clone(),
                        })
                    })
                    .ok();
                if let Some(storage) = &storage
                    && files.bind_resume_scope(storage.account.scope).is_err()
                {
                    return;
                }
                let mut manager = Manager {
                    files,
                    storage,
                    incoming: None,
                    outgoing: None,
                    upload: None,
                    listing: None,
                };
                while let Some(work) = rx.blocking_recv() {
                    if !active.load(Ordering::Acquire)
                        || permission.has_changed().unwrap_or(true)
                        || DesktopGate::view_only_enabled()
                        || manager.dispatch(work).is_err()
                    {
                        break;
                    }
                }
            });
        if let Err(e) = worker {
            tracing::warn!("starting file worker: {e}");
        }
    }

    async fn request(&mut self, _: Request) -> Result<()> {
        Ok(())
    }

    async fn next_event(&mut self) -> Self::Event {
        // The controller's first handshake packet can be replayed. Never
        // dequeue its data until the live peer has confirmed the handshake.
        let Some(tx) = &self.commands else {
            return std::future::pending().await;
        };
        let channel = self.channel.as_mut()?;
        tokio::select! {
            biased;
            _ = self.permission.changed() => None,
            _ = self.revoked.changed() => None,
            _ = tx.closed() => None,
            event = channel.recv() => event,
        }
    }

    async fn event(&mut self, event: Self::Event) -> Result<Option<ByeReason>> {
        let Some(event) = event.filter(|_| self.allowed()) else {
            return Ok(Some(ByeReason::Kicked));
        };
        let mut cancel = None;
        match &event {
            ManagerEvent::Message(Msg::Upload { id, .. }) => {
                let (tx, rx) = oneshot::channel();
                self.cancel = Some((*id, tx));
                cancel = Some(rx);
            }
            ManagerEvent::Message(Msg::Cancel { id } | Msg::Suspend { id })
                if self
                    .cancel
                    .as_ref()
                    .is_some_and(|(active, tx)| active == id && !tx.is_closed()) =>
            {
                if let Some((_, tx)) = self.cancel.take()
                    && matches!(event, ManagerEvent::Message(Msg::Cancel { .. }))
                {
                    let _ = tx.send(());
                }
            }
            _ => {}
        }
        let tx = self.commands.as_ref().expect("confirmed file session");
        ensure!(
            tx.try_send(Work { event, cancel }).is_ok(),
            "file manager worker unavailable"
        );
        Ok(None)
    }

    async fn stop(self) {}
}

struct Work {
    event: ManagerEvent,
    cancel: Option<oneshot::Receiver<()>>,
}

struct Manager {
    files: Files,
    storage: Option<Arc<Storage>>,
    incoming: Option<RemoteOffer>,
    outgoing: Option<(u32, u32)>,
    upload: Option<(u32, Vec<String>, [u8; 32])>,
    listing: Option<Listing>,
}

struct Listing {
    dir: Vec<String>,
    entries: Vec<FileEntry>,
}

impl Listing {
    fn page(&self, id: u32, dir: &[String], cursor: u32) -> Result<Msg, FileError> {
        let start = cursor as usize;
        if self.dir != dir || start > self.entries.len() {
            return Err(FileError::Expired);
        }
        let end = (start + PAGE).min(self.entries.len());
        Ok(Msg::Listing {
            id,
            entries: self.entries[start..end].to_vec(),
            next: (end < self.entries.len()).then_some(end as u32),
        })
    }
}

fn done(id: u32, error: Option<FileError>, skipped: usize) -> Msg {
    Msg::Done {
        id,
        error,
        skipped: skipped.try_into().unwrap_or(u32::MAX),
    }
}

impl Manager {
    fn dispatch(&mut self, work: Work) -> Result<(), FileError> {
        let msg = match work.event {
            ManagerEvent::Offer(offer) => {
                offer.ready();
                self.incoming = Some(offer);
                return Ok(());
            }
            ManagerEvent::Message(msg) => msg,
        };
        let id = match &msg {
            Msg::List { id, .. }
            | Msg::Create { id, .. }
            | Msg::Rename { id, .. }
            | Msg::Download { id, .. }
            | Msg::Upload { id, .. } => *id,
            Msg::Discard { dir, token, scope } => {
                if self.files.accepts_resume(*scope)
                    && let Some(key) = self.files.resume_id(*token)
                    && let Some(storage) = &self.storage
                {
                    let _ = storage.account.run(|| {
                        let folder = storage.directory(dir)?;
                        receive::discard_partial(folder.path(), key, true);
                        Ok(())
                    });
                }
                return Ok(());
            }
            Msg::Cancel { id } | Msg::Finish { id } | Msg::Suspend { id } => {
                // A stream error can reach the worker before the explicit
                // cancellation. Clean only its original directory and token.
                if matches!(msg, Msg::Cancel { .. })
                    && let Some((active, dir, key)) = &self.upload
                    && active == id
                    && let Some(storage) = &self.storage
                {
                    let _ = storage.account.run(|| {
                        let folder = storage.directory(dir)?;
                        receive::discard_partial(folder.path(), *key, true);
                        Ok(())
                    });
                }
                if let Some((active, clip)) = self.outgoing
                    && active == *id
                {
                    self.files.revoke_offer(clip);
                    self.outgoing = None;
                    if matches!(msg, Msg::Cancel { .. }) {
                        self.files
                            .send_manager(done(*id, Some(FileError::Expired), 0))?;
                    }
                }
                return Ok(());
            }
            _ => return Ok(()),
        };
        let reply = if let Some(storage) = self.storage.clone() {
            storage
                .account
                .run(|| self.command(&storage, msg, work.cancel))
        } else {
            Err(FileError::Denied)
        };
        self.files
            .send_manager(reply.unwrap_or_else(|error| done(id, Some(error), 0)))
    }

    fn command(
        &mut self,
        storage: &Arc<Storage>,
        msg: Msg,
        cancel: Option<oneshot::Receiver<()>>,
    ) -> Result<Msg, FileError> {
        storage.check()?;
        match msg {
            Msg::List { id, dir, cursor } => {
                if cursor == 0 {
                    self.listing = None;
                    self.listing = Some(Listing {
                        entries: storage.list(&dir)?,
                        dir: dir.clone(),
                    });
                }
                let page = self
                    .listing
                    .as_ref()
                    .ok_or(FileError::Expired)?
                    .page(id, &dir, cursor)?;
                if matches!(page, Msg::Listing { next: None, .. }) {
                    self.listing = None;
                }
                Ok(page)
            }
            Msg::Create { id, dir, name } => {
                storage.directory(&dir)?.create(&name)?;
                self.listing = None;
                Ok(done(id, None, 0))
            }
            Msg::Rename {
                id,
                dir,
                name,
                new_name,
            } => {
                storage.directory(&dir)?.rename(&name, &new_name)?;
                self.listing = None;
                Ok(done(id, None, 0))
            }
            Msg::Download { id, dir, names } => {
                if let Some((_, clip)) = self.outgoing.take() {
                    self.files.revoke_offer(clip);
                }
                let provider = storage.download(dir, names)?;
                let clip = self.files.offer(provider).ok_or(FileError::TooMany)?;
                self.outgoing = Some((id, clip));
                Ok(Msg::Offered { id, clip })
            }
            Msg::Upload {
                id,
                dir,
                clip,
                token,
                resume,
            } => {
                if resume.is_some_and(|scope| !self.files.accepts_resume(scope)) {
                    return Err(FileError::Expired);
                }
                let offer = self
                    .incoming
                    .take()
                    .filter(|o| o.clip() == clip && o.is_current())
                    .ok_or(FileError::Expired)?;
                let folder = storage.directory(&dir)?;
                let cancel = cancel.ok_or(FileError::Invalid)?;
                let key = token.and_then(|t| self.files.resume_id(t));
                if self.files.verified() && key.is_none() {
                    return Err(FileError::Invalid);
                }
                self.upload = key.map(|key| (id, dir, key));
                let mut last = None::<Instant>;
                let progress = |done, total| {
                    if last.is_none_or(|t| t.elapsed() >= Duration::from_millis(200)) {
                        last = Some(Instant::now());
                        let _ = self.files.send_manager(Msg::Progress { id, done, total });
                    }
                };
                self.listing = None;
                let result = if let Some(key) = key {
                    // Sample the state rather than dropping transitions in
                    // the per-file callback. A large file immediately after
                    // many tiny files can take minutes to hash on a slow disk.
                    let (checking, state) = tokio::sync::watch::channel(false);
                    let files = self.files.clone();
                    let _heartbeat =
                        airhand_link::tasks::OwnedTask(offer.runtime().spawn(async move {
                            let mut last = Instant::now();
                            let mut previous = false;
                            loop {
                                tokio::time::sleep(Duration::from_millis(300)).await;
                                let active = *state.borrow();
                                if (active != previous
                                    || (active && last.elapsed() >= Duration::from_secs(10)))
                                    && files.send_manager(Msg::Checking { id, active }).is_ok()
                                {
                                    last = Instant::now();
                                    previous = active;
                                }
                            }
                        }));
                    receive::save_resumable(
                        offer,
                        folder.path(),
                        cancel,
                        progress,
                        None,
                        (key, resume.is_some()),
                        |active| {
                            checking.send_replace(active);
                        },
                    )
                } else {
                    receive::save_blocking(offer, folder.path(), cancel, progress)
                };
                let (_, skipped) = result
                    .map_err(|e| receive::file_error(&e))?
                    .ok_or(FileError::Expired)?;
                Ok(done(id, None, skipped))
            }
            _ => Err(FileError::Invalid),
        }
    }
}
