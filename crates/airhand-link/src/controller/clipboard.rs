//! 控制端剪贴板。同步策略与 UI 技术、视频解码和帧确认方式无关。
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use airhand_proto::files::FileError;
use airhand_proto::framing;
use airhand_proto::handshake::SEAL_OVERHEAD;
use airhand_proto::session::{ControllerMsg, MAX_CLIPBOARD_TEXT};
use bytes::Bytes;
use tokio::sync::mpsc;

use super::{ControllerService, Inner, SessionHandle};
use crate::files::{FileSend, Files, LocalFs, RemoteOffer, Selection};

/// 桌面版检查本机剪贴板变化的间隔。
pub const CLIPBOARD_POLL: Duration = Duration::from_millis(300);

/// 本机剪贴板里有了什么（[`ClipboardSync::poll`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Clip {
    Text(String),
    /// 多个会话共用一次后台 PNG 编码。像素哈希只用来抑制本机回声，不发给对方。
    Image {
        png: Bytes,
        pixel_hash: u64,
    },
    /// 用户选中的几个路径，文件内容在粘贴时才传。
    Files(Vec<std::path::PathBuf>),
}

/// 本机剪贴板的双向同步。桌面控制端使用 `airhand-clipboard` 的独占授权实现。
pub trait ClipboardSync: Send + 'static {
    /// 切换观看权限时丢掉上一次同步状态，恢复后只转发新复制的内容。
    fn reset(&mut self);

    /// 同步开启时每隔 [`CLIPBOARD_POLL`] 调用一次。只能取已完成的结果，不能等待系统剪贴板 IO。
    fn poll(&mut self) -> Option<Clip>;
    fn apply(&self, text: String);

    /// 本机有程序粘贴时才去取。放好或无法放置都要调用 [`RemoteOffer::ready`]。
    fn apply_files(&self, offer: RemoteOffer) {
        offer.ready();
    }
}

/// 指定由谁处理剪贴板，不标识平台。两种模式使用同一套会话协议。
pub enum ClipboardMode {
    /// 链路调用本机适配器；可通过 [`super::Command::ClipboardSync`] 切换同步。
    Local {
        clipboard: Box<dyn ClipboardSync>,
        enabled: bool,
    },
    /// 浏览器和移动端自行管理授权、读取和写入。只向它们转发
    /// [`super::SessionEvent::Clipboard`] 和 [`super::SessionEvent::ClipboardFiles`]。
    Events,
}

/// 读取文件元数据可能跨越一次关闭再开启，只有同一授权周期的结果能发布。
pub(super) struct ClipboardGate {
    enabled: bool,
    generation: u64,
}

impl ClipboardGate {
    pub(super) fn enabled(&self) -> bool {
        self.enabled
    }

    pub(super) fn set(&mut self, enabled: bool) {
        self.enabled = enabled;
        self.invalidate();
    }

    fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }

    fn can_publish(&self, generation: u64) -> bool {
        self.enabled && self.generation == generation
    }
}

/// Permission captured before a native file picker opens. Neither a reconnected
/// session with the same id nor a later clipboard lease may use this selection.
pub struct FileSendPermit {
    service: Weak<Inner>,
    sid: u32,
    gate: Weak<Mutex<ClipboardGate>>,
    generation: u64,
}

impl SessionHandle {
    fn file_access(&self) -> Option<MutexGuard<'_, ClipboardGate>> {
        let gate = self.clipboard_gate.as_ref()?.lock().unwrap();
        (gate.enabled && !self.terminal && !self.tx.view_only() && !self.files.paused())
            .then_some(gate)
    }
}

impl ControllerService {
    pub fn begin_file_send(&self, sid: u32) -> Option<FileSendPermit> {
        let sessions = self.inner.sessions.lock().unwrap();
        let session = sessions.get(&sid)?;
        let gate = session.file_access()?;
        Some(FileSendPermit {
            service: Arc::downgrade(&self.inner),
            sid,
            gate: Arc::downgrade(session.clipboard_gate.as_ref()?),
            generation: gate.generation,
        })
    }

    /// The panel must compare this exact offer again after choosing a folder.
    pub fn incoming_files(&self, sid: u32) -> Option<RemoteOffer> {
        let sessions = self.inner.sessions.lock().unwrap();
        let session = sessions.get(&sid)?;
        let _lease = session.file_access()?;
        session
            .remote
            .lock()
            .unwrap()
            .as_ref()
            .filter(|o| o.is_current() && !o.is_bitmap() && !o.items().is_empty())
            .cloned()
    }
}

impl FileSendPermit {
    /// Blocking: read metadata on a worker, never on the UI or session thread.
    pub fn send(self, paths: &[PathBuf]) -> Result<FileSend, FileError> {
        self.send_while(paths, || true)
    }

    /// The cancellation predicate must be a cheap, nonblocking flag check.
    pub fn send_while(
        self,
        paths: &[PathBuf],
        active: impl Fn() -> bool,
    ) -> Result<FileSend, FileError> {
        let expected = self.gate.upgrade().ok_or(FileError::Expired)?;
        let selection = Selection::prepare(paths, || {
            active() && expected.lock().unwrap().can_publish(self.generation)
        })?;
        let service = self.service.upgrade().ok_or(FileError::Closed)?;
        let sessions = service.sessions.lock().unwrap();
        let session = sessions.get(&self.sid).ok_or(FileError::Closed)?;
        let mut gate = session.file_access().ok_or(FileError::Denied)?;
        if !active()
            || !gate.can_publish(self.generation)
            || !session
                .clipboard_gate
                .as_ref()
                .is_some_and(|g| Arc::ptr_eq(g, &expected))
        {
            return Err(FileError::Expired);
        }
        // Supersede any older in-flight local clipboard metadata lookup.
        gate.invalidate();
        selection.publish(&session.files)
    }
}

/// 双向共用一份同步状态以抑制回声。命令句柄只持有授权门，不延长适配器的寿命。
pub(super) struct LocalClipboard {
    adapter: Mutex<Box<dyn ClipboardSync>>,
    pub(super) gate: Arc<Mutex<ClipboardGate>>,
}

impl LocalClipboard {
    pub(super) fn from_mode(mode: ClipboardMode) -> Option<Self> {
        match mode {
            ClipboardMode::Local { clipboard, enabled } => Some(Self {
                adapter: Mutex::new(clipboard),
                gate: Arc::new(Mutex::new(ClipboardGate {
                    enabled,
                    generation: 0,
                })),
            }),
            ClipboardMode::Events => None,
        }
    }

    pub(super) fn reset(&self) {
        let mut gate = self.gate.lock().unwrap();
        gate.invalidate();
        self.adapter.lock().unwrap().reset();
    }

    fn poll(&self) -> Option<(u64, Clip)> {
        let generation = {
            let gate = self.gate.lock().unwrap();
            if !gate.enabled {
                return None;
            }
            gate.generation
        };
        self.adapter
            .lock()
            .unwrap()
            .poll()
            .map(|clip| (generation, clip))
    }

    pub(super) fn apply(&self, text: String) {
        if self.gate.lock().unwrap().enabled {
            self.adapter.lock().unwrap().apply(text);
        }
    }

    pub(super) fn apply_files(&self, offer: RemoteOffer, remote: &Mutex<Option<RemoteOffer>>) {
        let gate = self.gate.lock().unwrap();
        if gate.enabled {
            *remote.lock().unwrap() = Some(offer.clone());
            self.adapter.lock().unwrap().apply_files(offer);
        } else {
            offer.ready();
        }
    }

    pub(super) async fn publish(&self, files: &Files, bulk: &mpsc::Sender<Bytes>) {
        let mut tick = tokio::time::interval(CLIPBOARD_POLL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            if files.paused() {
                continue;
            }
            let Some((generation, clip)) = self.poll() else {
                continue;
            };
            // 发布与撤销互斥，但不能拿着授权锁等文件 IO。
            let permission = || {
                let gate = self.gate.lock().unwrap();
                (!files.paused() && gate.can_publish(generation)).then_some(gate)
            };
            // A local copy supersedes the previous remote selection even
            // while slow directory metadata is still being prepared.
            if let Some(_guard) = permission() {
                files.remote_cleared();
            } else {
                continue;
            }
            match clip {
                Clip::Text(text) => {
                    let Some(_guard) = permission() else { continue };
                    files.withdraw();
                    send_text(bulk, text);
                }
                Clip::Image { png, .. } => {
                    let Some(_guard) = permission() else { continue };
                    files.offer_image(png);
                }
                Clip::Files(paths) => {
                    let local = tokio::task::spawn_blocking(move || LocalFs::new(&paths)).await;
                    if let Ok(local) = local
                        && !local.is_empty()
                        && let Some(_guard) = permission()
                    {
                        files.offer(Arc::new(local));
                    }
                }
            }
        }
    }
}

/// 太大的、空的不发；前面还排着好几次没发完时丢掉这一次。
pub(super) fn send_text(bulk: &mpsc::Sender<Bytes>, text: String) {
    if text.is_empty() || text.len() > MAX_CLIPBOARD_TEXT {
        return;
    }
    let msg = framing::encode_with_spare(&ControllerMsg::Clipboard { text }, SEAL_OVERHEAD);
    if let Err(mpsc::error::TrySendError::Full(_)) = bulk.try_send(Bytes::from(msg)) {
        tracing::warn!("the clipboard lane is busy (slow network), dropped this clipboard update");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Recorder(Arc<Mutex<Vec<String>>>);

    impl ClipboardSync for Recorder {
        fn reset(&mut self) {
            self.0.lock().unwrap().clear();
        }

        fn poll(&mut self) -> Option<Clip> {
            self.0.lock().unwrap().push("poll".into());
            None
        }

        fn apply(&self, text: String) {
            self.0.lock().unwrap().push(text);
        }
    }

    #[test]
    fn only_local_mode_attaches_an_adapter_and_access_requires_consent() {
        assert!(LocalClipboard::from_mode(ClipboardMode::Events).is_none());
        let recorder = Recorder::default();
        let writes = recorder.0.clone();
        let local = LocalClipboard::from_mode(ClipboardMode::Local {
            clipboard: Box::new(recorder),
            enabled: false,
        })
        .unwrap();
        assert!(local.poll().is_none());
        local.apply("disabled".into());
        local.gate.lock().unwrap().set(true);
        assert!(local.poll().is_none());
        local.apply("enabled".into());
        local.gate.lock().unwrap().set(false);
        assert!(local.poll().is_none());
        local.apply("disabled again".into());
        assert_eq!(writes.lock().unwrap().as_slice(), ["poll", "enabled"]);
        local.reset();
        assert!(writes.lock().unwrap().is_empty());
    }

    #[test]
    fn old_file_metadata_cannot_cross_clipboard_permission_intervals() {
        let local = LocalClipboard::from_mode(ClipboardMode::Local {
            clipboard: Box::<Recorder>::default(),
            enabled: true,
        })
        .unwrap();
        let mut gate = local.gate.lock().unwrap();
        let lease = gate.generation;
        let picker = FileSendPermit {
            // No live service or valid path is needed: an expired picker
            // must fail before accessing either one.
            service: Weak::new(),
            sid: 1,
            gate: Arc::downgrade(&local.gate),
            generation: lease,
        };
        assert!(gate.can_publish(lease));
        gate.set(false);
        assert!(!gate.can_publish(gate.generation));
        gate.set(true);
        assert!(!gate.can_publish(lease));
        let lease = gate.generation;
        drop(gate);
        assert!(matches!(
            picker.send(&[PathBuf::new()]),
            Err(FileError::Expired)
        ));
        local.reset();
        assert!(!local.gate.lock().unwrap().can_publish(lease));
    }
}
