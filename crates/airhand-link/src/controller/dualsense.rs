//! The console only selects a mode. HID and PCM stay in the native process.
//! A port belongs to one UI/session. Revoking a generation serializes Close
//! with the last input, including when opening the physical device takes time.
use super::{ControllerMsg, Problem, SessionEvent, SessionHandle, SessionUi, queue};
use airhand_proto::{
    framing,
    handshake::SEAL_OVERHEAD,
    session::{DualSenseDown as Down, DualSenseUp as Up},
};
use bytes::Bytes;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, SyncSender},
};
use tokio::sync::mpsc::Sender;

pub type Driver = fn(&Io) -> Result<(), String>;

struct Link {
    generation: u32,
    tx: queue::Sender,
    bulk: Sender<Bytes>,
    live: Mutex<bool>,
    recording: AtomicBool,
}

impl Link {
    fn send(&self, frame: Up) -> bool {
        let mut live = self.live.lock().unwrap();
        if !*live || self.tx.view_only() {
            return false;
        }
        if matches!(frame, Up::Close) {
            *live = false;
        }
        let msg = ControllerMsg::DualSense(self.generation, frame);
        if matches!(msg, ControllerMsg::DualSense(_, Up::Microphone(_))) {
            let bytes = framing::encode_with_spare(&msg, SEAL_OVERHEAD);
            // Audio is disposable. Never block HID on the clipboard lane.
            let _ = self.bulk.try_send(bytes.into());
            true
        } else {
            self.tx.send(msg).is_ok()
        }
    }
}

pub struct Io {
    link: Arc<Link>,
    pub microphone: bool,
    pub output: Receiver<Vec<u8>>,
    pub playback: Receiver<Vec<u8>>,
}

impl Io {
    pub fn active(&self) -> bool {
        *self.link.live.lock().unwrap() && !self.link.tx.view_only()
    }

    pub fn recording(&self) -> bool {
        self.microphone && self.link.recording.load(Ordering::Acquire)
    }

    pub fn send(&self, frame: Up) -> bool {
        if matches!(frame, Up::Microphone(_)) && !self.recording() {
            return false;
        }
        self.link.send(frame)
    }
}

struct Worker {
    link: Arc<Link>,
    output: SyncSender<Vec<u8>>,
    playback: SyncSender<Vec<u8>>,
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.link.send(Up::Close);
        *self.link.live.lock().unwrap() = false;
    }
}

pub struct Port {
    driver: Driver,
    available: AtomicBool,
    worker: Mutex<Option<Worker>>,
}
impl Port {
    pub fn new(driver: Driver) -> Self {
        Self {
            driver,
            available: AtomicBool::new(false),
            worker: Mutex::new(None),
        }
    }

    pub(super) fn stop(&self) {
        self.worker.lock().unwrap().take();
    }

    pub(super) fn start(
        &self,
        s: &SessionHandle,
        generation: u32,
        microphone: bool,
    ) -> Result<(), Problem> {
        if !self.available.load(Ordering::Acquire) {
            return Err(Problem::failed("DualSense unavailable"));
        }
        let mut worker = self.worker.lock().unwrap();
        worker.take();
        let link = Arc::new(Link {
            generation,
            tx: s.tx.clone(),
            bulk: s.bulk.clone(),
            live: Mutex::new(true),
            recording: AtomicBool::new(false),
        });
        let (output, output_rx) = mpsc::sync_channel(64);
        let (playback, playback_rx) = mpsc::sync_channel(64);
        let io = Io {
            link: link.clone(),
            microphone,
            output: output_rx,
            playback: playback_rx,
        };
        let ui = s.ui.clone();
        let run = self.driver;
        std::thread::Builder::new()
            .name("airhand-dualsense".into())
            .spawn(move || {
                let result = run(&io);
                if io.active() {
                    io.link.send(Up::Close);
                    if let Some(ui) = ui.upgrade() {
                        let _ = ui.event(SessionEvent::DualSense {
                            generation,
                            error: Some(result.err().unwrap_or_else(|| "Disconnected".into())),
                        });
                    }
                }
            })
            .map_err(Problem::failed)?;
        *worker = Some(Worker {
            link,
            output,
            playback,
        });
        Ok(())
    }

    pub(super) fn receive(&self, generation: u32, frame: Down, ui: &dyn SessionUi) {
        let status = |error| ui.event(SessionEvent::DualSense { generation, error });
        if generation == 0 {
            if frame == Down::Available {
                self.available.store(true, Ordering::Release);
                let _ = status(None);
            }
            return;
        }
        let mut worker = self.worker.lock().unwrap();
        let Some(w) = worker.as_ref().filter(|w| w.link.generation == generation) else {
            return;
        };
        match frame {
            Down::Attached => {
                let _ = status(None);
            }
            Down::Failed => {
                worker.take();
                let _ = status(Some("Windows USB/IP".into()));
            }
            // Never lose a stop request to a full audio queue.
            Down::Recording(on) => w.link.recording.store(on, Ordering::Release),
            Down::Available => {}
            Down::Playback(b) => {
                if !b.is_empty() && b.len() <= 3840 && b.len() % 8 == 0 {
                    let _ = w.playback.try_send(b);
                }
            }
            Down::Output(b) => {
                if (48..=64).contains(&b.len()) && b[0] == 2 {
                    let _ = w.output.try_send(b);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller::{Command, UiClosed};
    use airhand_proto::SessionLane;

    struct Ui;
    impl SessionUi for Ui {
        fn packet(&self, _: Vec<u8>) -> Result<(), UiClosed> {
            unreachable!()
        }
        fn event(&self, _: SessionEvent) -> Result<(), UiClosed> {
            Ok(())
        }
    }

    #[test]
    fn console_wire_names_and_consent() {
        let cmd: Command = serde_json::from_str(
            r#"{"cmd":"dualSense","sid":7,"generation":1,"microphone":false}"#,
        )
        .unwrap();
        assert_eq!(cmd.sid(), 7);
        let event = serde_json::to_value(SessionEvent::DualSense {
            generation: 1,
            error: None,
        })
        .unwrap();
        assert_eq!(event["type"], "dualSense");
        let (tx, _rx) = queue::channel();
        let (bulk, mut audio) = tokio::sync::mpsc::channel(1);
        let link = Arc::new(Link {
            generation: 1,
            tx,
            bulk,
            live: Mutex::new(true),
            recording: AtomicBool::new(false),
        });
        let (output, output_rx) = mpsc::sync_channel(1);
        let (playback, playback_rx) = mpsc::sync_channel(1);
        let port = Port::new(|_| unreachable!());
        *port.worker.lock().unwrap() = Some(Worker {
            link: link.clone(),
            output,
            playback,
        });
        let mut io = Io {
            link,
            microphone: false,
            output: output_rx,
            playback: playback_rx,
        };
        port.receive(1, Down::Recording(true), &Ui);
        assert!(!io.send(Up::Microphone(vec![1; 192])));
        assert!(audio.try_recv().is_err());
        io.microphone = true;
        assert!(io.send(Up::Microphone(vec![1; 192])));
        let b = audio.try_recv().unwrap();
        let msg: ControllerMsg = framing::decode_known(&b[framing::PREFIX..]).unwrap();
        assert_eq!(msg.lane(), SessionLane::Bulk);
        assert!(matches!(
            msg,
            ControllerMsg::DualSense(1, Up::Microphone(_))
        ));
        port.receive(1, Down::Playback(vec![0; 384]), &Ui);
        let mut out_report = vec![0; 48];
        out_report[0] = 2;
        port.receive(1, Down::Output(out_report.clone()), &Ui);
        assert_eq!(io.output.try_recv().unwrap(), out_report);
        assert_eq!(io.playback.try_recv().unwrap(), vec![0; 384]);
        port.receive(1, Down::Recording(false), &Ui);
        assert!(!io.recording());
        port.receive(2, Down::Recording(true), &Ui);
        assert!(!io.recording());
        port.stop();
        assert!(!io.active());
        assert!(!io.send(Up::Input(vec![1; 64])));
    }
}
