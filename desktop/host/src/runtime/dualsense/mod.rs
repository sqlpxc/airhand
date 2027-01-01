//! One wired DualSense per desktop session. The USB/IP clock runs locally;
//! no control or isochronous transfer waits for a network round trip.
#[cfg(windows)]
mod audio_guard;
#[cfg(windows)]
use audio_guard::AudioDefaultGuard;

#[cfg(not(windows))]
type AudioDefaultGuard = std::convert::Infallible;
mod descriptors;
use airhand_dock::usb::{
    ControlOutcome as Reply, DeviceInfo, LinkEvent, SetupPacket, UsbDevice, VirtualDevice,
};
use airhand_link::host::Outbox;
use airhand_proto::session::{DualSenseDown as Down, DualSenseUp as Up, HostMsg};
use std::{
    collections::VecDeque,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

pub(super) struct Pad {
    device: VirtualDevice<Device>,
    worker: mpsc::SyncSender<Job>,
}

impl Drop for Pad {
    fn drop(&mut self) {
        self.device.device().closed.store(true, Ordering::Release);
        // A full queue already guarantees a wake-up. Every job reaps closed pads.
        let _ = self.worker.try_send(Job::Wake);
    }
}

enum Job {
    Plug(VirtualDevice<Device>),
    Wake,
}

#[cfg(not(windows))]
fn usb_worker() -> std::io::Result<mpsc::SyncSender<Job>> {
    unreachable!("offline USB tests must not plug a real device")
}

#[cfg(windows)]
fn usb_worker() -> std::io::Result<mpsc::SyncSender<Job>> {
    static WORKER: Mutex<Option<mpsc::SyncSender<Job>>> = Mutex::new(None);
    let mut worker = WORKER.lock().unwrap();
    if let Some(tx) = worker.as_ref() {
        return Ok(tx.clone());
    }
    let (tx, rx) = mpsc::sync_channel(32);
    std::thread::Builder::new()
        .name("airhand-dualsense-usb".into())
        .spawn(move || {
            // Release the COM apartment when the last USB lease goes away.
            while let Ok(job) = rx.recv() {
                if matches!(job, Job::Wake) {
                    continue;
                }
                let com = audio_guard::Com::init();
                run_worker(&rx, job, |device| {
                    let audio = com.as_ref().map(audio_guard::AudioDefaultGuard::capture);
                    match super::dock::get().and_then(|dock| dock.plug(device)) {
                        Ok(plugged) => Some((plugged, audio)),
                        Err(error) => {
                            tracing::warn!(%error, "DualSense USB/IP attach failed");
                            None
                        }
                    }
                });
            }
        })?;
    *worker = Some(tx.clone());
    Ok(tx)
}

struct Attached<L> {
    device: VirtualDevice<Device>,
    _lease: L,
    audio: Option<AudioDefaultGuard>,
    protect_until: Instant,
    next_check: Instant,
}

// One owner for blocking USB operations across sessions. A close can race
// with plug() itself, so recheck the device before acknowledging it.
fn run_worker<L>(
    rx: &mpsc::Receiver<Job>,
    mut job: Job,
    mut plug: impl FnMut(&VirtualDevice<Device>) -> Option<(L, Option<AudioDefaultGuard>)>,
) {
    let mut active: Vec<Attached<L>> = Vec::new();
    loop {
        // Drop every retired lease *before* capturing defaults for the next plug.
        active.retain_mut(|pad| {
            let d = pad.device.device();
            if d.closed.load(Ordering::Acquire) {
                return false;
            }
            let now = Instant::now();
            if now < pad.next_check {
                return true;
            }
            if !pad.device.is_connected() {
                d.send(Down::Failed);
                return false;
            }
            if now < pad.protect_until && pad.audio.is_some() {
                #[cfg(windows)]
                if let Some(audio) = &pad.audio {
                    audio.restore_if_hijacked();
                }
                pad.next_check = now + Duration::from_millis(200);
            } else {
                pad.next_check = now + Duration::from_secs(1);
            }
            true
        });
        if let Job::Plug(device) = job
            && !device.device().closed.load(Ordering::Acquire)
        {
            let attached = plug(&device);
            let d = device.device();
            if !d.closed.load(Ordering::Acquire) {
                if let Some((lease, audio)) = attached {
                    d.send(Down::Attached);
                    let now = Instant::now();
                    active.push(Attached {
                        device,
                        _lease: lease,
                        audio,
                        protect_until: now + Duration::from_secs(10),
                        next_check: now + Duration::from_millis(200),
                    });
                } else {
                    d.send(Down::Failed);
                }
            }
        }
        job = match active.iter().map(|p| p.next_check).min() {
            None => match rx.try_recv() {
                Ok(job) => job,
                Err(_) => return,
            },
            Some(next) => match rx.recv_timeout(next.saturating_duration_since(Instant::now())) {
                Ok(job) => job,
                Err(mpsc::RecvTimeoutError::Timeout) => Job::Wake,
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            },
        };
    }
}

pub(super) fn handle(slot: &mut Option<Pad>, generation: u32, frame: Up, out: &Outbox) {
    if generation == 0 {
        return;
    }
    if let Up::Open {
        calibration,
        pairing,
        firmware,
    } = frame
    {
        let features = [calibration, pairing, firmware];
        if slot.is_some() || !valid_features(&features) {
            let _ = out.send(&HostMsg::DualSense(generation, Down::Failed));
            return;
        }
        let device = VirtualDevice::new(Device::new(generation, out.clone(), features));
        if let Ok(worker) = usb_worker()
            && worker.try_send(Job::Plug(device.clone())).is_ok()
        {
            *slot = Some(Pad { device, worker });
        } else {
            device.device().send(Down::Failed);
        }
        return;
    }
    let Some(pad) = slot
        .as_ref()
        .filter(|p| p.device.device().generation == generation)
    else {
        return;
    };
    let device = pad.device.device();
    match frame {
        Up::Close => *slot = None,
        Up::Input(data) if data.len() == 64 && data[0] == 1 => {
            let mut state = device.state.lock().unwrap();
            state.input.copy_from_slice(&data);
            state.fresh = true;
            drop(state);
            pad.device.notify_in(0x84);
        }
        Up::Microphone(pcm) if pcm.len() <= 1920 && pcm.len() % 4 == 0 => {
            let mut state = device.state.lock().unwrap();
            if state.recording {
                state.mic.extend(pcm);
                let excess = state.mic.len().saturating_sub(192 * 48);
                state.mic.drain(..excess);
            }
        }
        _ => {}
    }
}

fn valid_features(features: &[Vec<u8>; 3]) -> bool {
    features
        .iter()
        .zip([(5, 41), (9, 20), (32, 64)])
        .all(|(b, (id, n))| b.len() == n && b[0] == id)
}

struct Device {
    info: DeviceInfo,
    closed: AtomicBool,
    features: [Vec<u8>; 3],
    generation: u32,
    out: Outbox,
    state: Mutex<State>,
}

fn safe_feature_len(id: u8) -> Option<usize> {
    match id {
        0x08 => Some(48),
        0x0a => Some(27),
        0x21 => Some(5),
        0x22 => Some(64),
        0x81 => Some(64),
        0x82 => Some(10),
        0x83 => Some(64),
        0x84 => Some(64),
        0x85 => Some(3),
        0xa0 => Some(2),
        _ => None,
    }
}

struct State {
    input: [u8; 64],
    fresh: bool,
    playback: Vec<u8>,
    mic: VecDeque<u8>,
    recording: bool,
    silent_blocks: u8,
    speaker: Volume,
    microphone: Volume,
    audio_ctrl: [u8; 5],
    diag_cmd: [u8; 2],
}

#[derive(Default)]
struct Volume {
    mute: bool,
    db: i16,
}

fn data(reply: &mut [u8], bytes: &[u8]) -> Reply {
    let n = bytes.len().min(reply.len());
    reply[..n].copy_from_slice(&bytes[..n]);
    Reply::Data(n)
}

impl Volume {
    // UAC1 master mute / volume, in 1/256 dB units.
    fn control(&mut self, s: &SetupPacket, payload: &[u8], reply: &mut [u8]) -> Reply {
        const MIN: i16 = -64 * 256;
        match (s.request_type, s.request, s.value) {
            (0xa1, 0x81, 0x100) => data(reply, &[self.mute as u8]),
            (0xa1, 0x81, 0x200) => data(reply, &self.db.to_le_bytes()),
            (0xa1, 0x82, 0x200) => data(reply, &MIN.to_le_bytes()),
            (0xa1, 0x83, 0x200) => data(reply, &[0, 0]),
            (0xa1, 0x84, 0x200) => data(reply, &[0, 1]),
            (0x21, 1, 0x100) if payload.len() == 1 => {
                self.mute = payload[0] != 0;
                Reply::Ack
            }
            (0x21, 1, 0x200) if payload.len() == 2 => {
                self.db = i16::from_le_bytes([payload[0], payload[1]]).clamp(MIN, 0);
                Reply::Ack
            }
            _ => Reply::NotHandled,
        }
    }

    fn apply(&self, pcm: &mut [u8]) {
        if self.mute {
            pcm.fill(0);
        } else if self.db != 0 {
            let gain = 10f32.powf(self.db as f32 / 5120.0);
            for sample in pcm.chunks_exact_mut(2) {
                let v = i16::from_le_bytes([sample[0], sample[1]]);
                sample.copy_from_slice(&((v as f32 * gain) as i16).to_le_bytes());
            }
        }
    }
}

impl Device {
    fn new(generation: u32, out: Outbox, features: [Vec<u8>; 3]) -> Self {
        let mut input = [0; 64];
        input[0] = 1;
        input[1..5].fill(128);
        input[8] = 8;
        input[33] = 128;
        input[37] = 128;
        Self {
            info: descriptors::info(),
            closed: AtomicBool::new(false),
            features,
            generation,
            out,
            state: Mutex::new(State {
                input,
                fresh: false,
                playback: Vec::with_capacity(1920),
                mic: VecDeque::with_capacity(192 * 58),
                recording: false,
                silent_blocks: 0,
                speaker: Volume::default(),
                microphone: Volume::default(),
                audio_ctrl: [0x21, 0, 0, 0, 0],
                diag_cmd: [0, 0],
            }),
        }
    }

    fn send(&self, frame: Down) -> bool {
        self.out
            .send(&HostMsg::DualSense(self.generation, frame))
            .is_ok()
    }
}

impl UsbDevice for Device {
    fn info(&self) -> &DeviceInfo {
        &self.info
    }

    fn control(&self, s: &SetupPacket, payload: &[u8], reply: &mut [u8]) -> Reply {
        if s.index == 0x200 || s.index == 0x500 {
            let mut st = self.state.lock().unwrap();
            let volume = if s.index == 0x200 {
                &mut st.speaker
            } else {
                &mut st.microphone
            };
            return volume.control(s, payload, reply);
        }
        if s.index != 3 {
            return Reply::NotHandled;
        }
        match (s.request_type, s.request, s.value) {
            (0x81, 6, 0x2100) => data(reply, &descriptors::HID),
            (0x81, 6, 0x2200) => data(reply, &descriptors::report()),
            (0xa1, 1, 0x101) => data(reply, &self.state.lock().unwrap().input),
            (0xa1, 1, 0x300..=0x3ff) => {
                let id = s.value_low();
                if let Some(f) = self.features.iter().find(|f| f[0] == id) {
                    data(reply, f)
                } else if id == 0x21 {
                    data(reply, &self.state.lock().unwrap().audio_ctrl)
                } else if id == 0x81 {
                    let st = self.state.lock().unwrap();
                    let mut buf = [0u8; 64];
                    buf[0] = 0x81;
                    buf[1] = st.diag_cmd[0];
                    buf[2] = st.diag_cmd[1];
                    buf[3] = 0x02;
                    data(reply, &buf)
                } else if let Some(len) = safe_feature_len(id) {
                    let mut buf = vec![0u8; len];
                    buf[0] = id;
                    data(reply, &buf)
                } else {
                    Reply::Stall
                }
            }
            (0x21, 9, 0x202) if self.on_out(3, payload) => Reply::Ack,
            (0x21, 9, 0x300..=0x3ff) => {
                let id = s.value_low();
                match id {
                    0x80 => {
                        let mut st = self.state.lock().unwrap();
                        if payload.len() >= 3 {
                            st.diag_cmd = [payload[1], payload[2]];
                        }
                        Reply::Ack
                    }
                    0x21 if payload.len() >= 5 => {
                        let mut st = self.state.lock().unwrap();
                        st.audio_ctrl.copy_from_slice(&payload[..5]);
                        st.audio_ctrl[0] = 0x21;
                        Reply::Ack
                    }
                    _ if safe_feature_len(id).is_some() => Reply::Ack,
                    _ => Reply::NotHandled,
                }
            }
            (0x21, 10, _) => Reply::Ack,
            (0x21, 11, _) => Reply::Ack,
            (0xa1, 2, _) => data(reply, &[0]),
            (0xa1, 3, _) => data(reply, &[1]),
            _ => {
                tracing::debug!(
                    request_type = s.request_type,
                    request = s.request,
                    value = s.value,
                    index = s.index,
                    len = payload.len(),
                    "unhandled DualSense HID control request"
                );
                Reply::NotHandled
            }
        }
    }

    fn poll_in(&self, endpoint: u8, buf: &mut [u8]) -> Option<usize> {
        let mut st = self.state.lock().unwrap();
        if endpoint != 0x84 || !st.fresh || buf.len() < 64 {
            return None;
        }
        buf[..64].copy_from_slice(&st.input);
        st.fresh = false;
        Some(64)
    }

    fn on_out(&self, endpoint: u8, bytes: &[u8]) -> bool {
        endpoint == 3
            && (48..=64).contains(&bytes.len())
            && bytes[0] == 2
            && self.send(Down::Output(bytes.to_vec()))
    }

    fn iso_out(&self, endpoint: u8, _: u64, bytes: &[u8]) {
        if endpoint != 1 || bytes.len() > 392 || bytes.len() % 8 != 0 {
            return;
        }
        let mut st = self.state.lock().unwrap();
        st.playback.extend_from_slice(bytes);
        if st.playback.len() >= 384 * 4 {
            let mut block = std::mem::replace(&mut st.playback, Vec::with_capacity(1920));
            st.speaker.apply(&mut block);
            let silent = block.iter().all(|&b| b == 0);
            if !silent {
                st.silent_blocks = 0;
                drop(st);
                self.send(Down::Playback(block));
            } else if st.silent_blocks < 8 {
                st.silent_blocks += 1;
                drop(st);
                self.send(Down::Playback(block));
            }
        }
    }

    fn iso_in(&self, endpoint: u8, _: u64, buf: &mut [u8]) -> usize {
        if endpoint != 0x82 {
            return 0;
        }
        let mut st = self.state.lock().unwrap();
        let n = buf.len().min(192) & !3;
        for b in &mut buf[..n] {
            *b = st.mic.pop_front().unwrap_or(0);
        }
        st.microphone.apply(&mut buf[..n]);
        n
    }

    fn on_link(&self, event: LinkEvent) {
        let mut st = self.state.lock().unwrap();
        match event {
            LinkEvent::AlternateSetting { interface: 1, .. } => {
                st.playback.clear();
                st.silent_blocks = 0;
                return;
            }
            LinkEvent::AlternateSetting {
                interface: 2,
                alternate,
            } => st.recording = alternate == 1,
            LinkEvent::Reset | LinkEvent::Configured(0) | LinkEvent::Disconnected => {
                st.recording = false;
                st.playback.clear();
                st.silent_blocks = 0;
            }
            _ => return,
        }
        st.mic.clear();
        let recording = st.recording;
        drop(st);
        self.send(Down::Recording(recording));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use airhand_link::host::queue;
    use airhand_proto::{SessionLane, framing};

    fn pad() -> (
        Option<Pad>,
        Outbox,
        queue::LaneReceiver,
        queue::LaneReceiver,
    ) {
        let (out, control, bulk) = queue::channel();
        let features = [vec![5; 41], vec![9; 20], vec![32; 64]];
        assert!(valid_features(&features));
        let device = VirtualDevice::new(Device::new(7, out.clone(), features));
        (
            Some(Pad {
                device,
                worker: mpsc::sync_channel(1).0,
            }),
            out,
            control,
            bulk,
        )
    }

    fn receive(rx: &mut queue::LaneReceiver, lane: SessionLane) -> Down {
        let b = rx.try_recv().expect("missing USB output");
        let msg: HostMsg = framing::decode_known(&b[framing::PREFIX..]).unwrap();
        assert_eq!(msg.lane(), lane);
        let HostMsg::DualSense(7, frame) = msg else {
            panic!()
        };
        frame
    }

    #[test]
    fn composite_enumeration_and_features() {
        let (p, ..) = pad();
        let d = p.as_ref().unwrap().device.device();
        assert_eq!((d.info.vendor_id(), d.info.product_id()), (0x54c, 0xce6));
        assert_eq!(d.info.num_interfaces(), 4);
        assert_eq!(d.info.endpoint(1).unwrap().max_packet_size, 392);
        assert_eq!(d.info.endpoint(0x82).unwrap().iso_period(), 8);
        assert_eq!(d.info.endpoint(0x84).unwrap().interface, 3);
        assert_eq!(d.info.endpoint(3).unwrap().interface, 3);
        let mut buf = [0; 273];
        let request = SetupPacket::from_bytes([0x81, 6, 0, 0x22, 3, 0, 17, 1]);
        assert_eq!(d.control(&request, &[], &mut buf), Reply::Data(273));
        assert_eq!(buf[272], 192);
        for (id, n) in [(5, 41), (9, 20), (32, 64)] {
            let get = SetupPacket::from_bytes([0xa1, 1, id, 3, 3, 0, 64, 0]);
            assert_eq!(d.control(&get, &[], &mut buf[..64]), Reply::Data(n));
            assert_eq!(buf[0], id);
        }
        let write = SetupPacket::from_bytes([0x21, 9, 0xf0, 3, 3, 0, 64, 0]);
        assert_eq!(d.control(&write, &[0xf0; 64], &mut []), Reply::NotHandled);
        let get_f0 = SetupPacket::from_bytes([0xa1, 1, 0xf0, 3, 3, 0, 64, 0]);
        assert_eq!(d.control(&get_f0, &[], &mut buf[..64]), Reply::Stall);
    }

    #[test]
    fn safe_feature_reports_and_diagnostics() {
        let (p, ..) = pad();
        let d = p.as_ref().unwrap().device.device();
        let mut buf = [0u8; 64];

        let get_21 = SetupPacket::from_bytes([0xa1, 1, 0x21, 3, 3, 0, 5, 0]);
        assert_eq!(d.control(&get_21, &[], &mut buf[..5]), Reply::Data(5));
        assert_eq!(&buf[..5], &[0x21, 0, 0, 0, 0]);

        let set_21 = SetupPacket::from_bytes([0x21, 9, 0x21, 3, 3, 0, 5, 0]);
        assert_eq!(d.control(&set_21, &[0x21, 1, 2, 3, 4], &mut []), Reply::Ack);
        assert_eq!(d.control(&get_21, &[], &mut buf[..5]), Reply::Data(5));
        assert_eq!(&buf[..5], &[0x21, 1, 2, 3, 4]);

        let set_80 = SetupPacket::from_bytes([0x21, 9, 0x80, 3, 3, 0, 64, 0]);
        let mut cmd = [0u8; 64];
        cmd[0] = 0x80;
        cmd[1] = 0x09;
        cmd[2] = 0x02;
        assert_eq!(d.control(&set_80, &cmd, &mut []), Reply::Ack);

        let get_81 = SetupPacket::from_bytes([0xa1, 1, 0x81, 3, 3, 0, 64, 0]);
        assert_eq!(d.control(&get_81, &[], &mut buf), Reply::Data(64));
        assert_eq!(&buf[..4], &[0x81, 0x09, 0x02, 0x02]);

        let get_22 = SetupPacket::from_bytes([0xa1, 1, 0x22, 3, 3, 0, 64, 0]);
        assert_eq!(d.control(&get_22, &[], &mut buf), Reply::Data(64));
        assert_eq!(buf[0], 0x22);
    }

    #[test]
    fn conflicting_open_fails_without_replacing_the_active_pad() {
        let (mut slot, out, mut control, _bulk) = pad();
        let open = Up::Open {
            calibration: vec![5; 41],
            pairing: vec![9; 20],
            firmware: vec![32; 64],
        };
        handle(&mut slot, 8, open, &out);
        let bytes = control.try_recv().unwrap();
        let msg: HostMsg = framing::decode_known(&bytes[framing::PREFIX..]).unwrap();
        assert!(matches!(msg, HostMsg::DualSense(8, Down::Failed)));
        handle(&mut slot, 8, Up::Close, &out);
        assert_eq!(slot.unwrap().device.device().generation, 7);
    }

    #[test]
    fn reconnect_releases_active_and_cancelled_leases_before_replacement() {
        use std::cell::Cell;
        struct Lease<'a>(&'a Cell<bool>);
        impl Drop for Lease<'_> {
            fn drop(&mut self) {
                self.0.set(false);
            }
        }

        let (mut first, _, mut first_control, _) = pad();
        let (mut opening, _, mut old_control, _) = pad();
        let (mut skipped, _, mut skipped_control, _) = pad();
        let (last, _, mut control, _) = pad();
        let (tx, rx) = mpsc::sync_channel(4);
        for slot in [&first, &opening, &skipped, &last] {
            tx.send(Job::Plug(slot.as_ref().unwrap().device.clone()))
                .unwrap();
        }
        drop(tx);
        let busy = Cell::new(false);
        let other = Cell::new(false);
        let mut plugs = 0;
        run_worker(&rx, rx.recv().unwrap(), |_| {
            plugs += 1;
            if plugs == 2 {
                // A different session is attaching. Close both the active
                // and in-flight pad and cancel one more queued open.
                assert!(busy.get());
                first.take();
                opening.take();
                skipped.take();
                other.set(true);
                return Some((Lease(&other), None));
            }
            assert!(!other.get(), "cancelled USB lease still held");
            assert!(!busy.replace(true), "old USB lease still held");
            Some((Lease(&busy), None))
        });
        assert_eq!(plugs, 3);
        assert!(!busy.get());
        assert_eq!(
            receive(&mut first_control, SessionLane::Control),
            Down::Attached
        );
        assert!(old_control.try_recv().is_none());
        assert!(skipped_control.try_recv().is_none());
        assert_eq!(receive(&mut control, SessionLane::Control), Down::Attached);
    }

    #[test]
    fn raw_hid_and_generation_isolation() {
        let (mut p, out, mut control, _) = pad();
        let device = p.as_ref().unwrap().device.clone();
        let d = device.device();
        let mut report: Vec<u8> = (1..=64).collect();
        let mut buf = [0; 64];
        handle(&mut p, 6, Up::Input(report.clone()), &out);
        handle(&mut p, 7, Up::Input(vec![1; 65]), &out);
        assert_eq!(d.poll_in(0x84, &mut buf), None);
        handle(&mut p, 7, Up::Input(report.clone()), &out);
        assert_eq!(d.poll_in(0x84, &mut buf), Some(64));
        assert_eq!(&buf[..], report);
        assert_eq!(d.poll_in(0x84, &mut buf), None);
        assert!(!d.on_out(3, &report));
        report[0] = 2;
        assert!(d.on_out(3, &report));
        assert_eq!(
            receive(&mut control, SessionLane::Control),
            Down::Output(report)
        );
        handle(&mut p, 6, Up::Close, &out);
        assert!(p.is_some());
        handle(&mut p, 7, Up::Close, &out);
        assert!(p.is_none());
    }

    #[test]
    fn four_channel_output_and_demand_gated_stereo_input() {
        let (mut p, out, mut control, mut bulk) = pad();
        let device = p.as_ref().unwrap().device.clone();
        let d = device.device();
        let pcm: Vec<u8> = (0..=255u8).cycle().take(384 * 4).collect();
        for block in pcm.chunks(384) {
            d.iso_out(1, 0, block);
        }
        assert_eq!(receive(&mut bulk, SessionLane::Bulk), Down::Playback(pcm));
        let zeros = vec![0u8; 384 * 4];
        for _ in 0..12 {
            for block in zeros.chunks(384) {
                d.iso_out(1, 0, block);
            }
        }
        for _ in 0..8 {
            assert_eq!(
                receive(&mut bulk, SessionLane::Bulk),
                Down::Playback(zeros.clone())
            );
        }
        assert!(bulk.try_recv().is_none());
        let active = vec![1u8; 384 * 4];
        for block in active.chunks(384) {
            d.iso_out(1, 0, block);
        }
        assert_eq!(
            receive(&mut bulk, SessionLane::Bulk),
            Down::Playback(active)
        );
        let mut buf = [0; 196];
        handle(&mut p, 7, Up::Microphone(vec![9; 192]), &out);
        d.on_link(LinkEvent::AlternateSetting {
            interface: 2,
            alternate: 1,
        });
        assert_eq!(
            receive(&mut control, SessionLane::Control),
            Down::Recording(true)
        );
        assert_eq!(d.iso_in(0x82, 0, &mut buf), 192);
        assert_eq!(buf, [0; 196]);
        handle(&mut p, 7, Up::Microphone(vec![9; 192]), &out);
        assert_eq!(d.iso_in(0x82, 0, &mut buf), 192);
        assert_eq!(&buf[..192], &[9; 192]);
        d.on_link(LinkEvent::Reset);
        assert_eq!(
            receive(&mut control, SessionLane::Control),
            Down::Recording(false)
        );
    }
}
