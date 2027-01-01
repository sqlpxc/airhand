//! Wired Xbox One gamepad for USB/IP. MS-GIPUSB §§2.2, 3.1.5 (PC, no audio).
//! https://learn.microsoft.com/openspecs/windows_protocols/ms-gipusb/e7c90904-5e21-426e-b9ad-d82adeee0dbc
//! All descriptors and GIP traffic are local. Only XInput state and rumble cross the session.
use airhand_dock::{
    Dock, GamepadState, Plugged, VirtualDevice,
    usb::{ControlOutcome, DeviceInfo, LinkEvent, SetupPacket, Speed, UsbDevice},
};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, OnceLock, mpsc},
    time::{Duration, Instant},
};

const IN: u8 = 0x81;
const SYSTEM: u8 = 0x20;
const HELLO_INTERVAL: Duration = Duration::from_millis(500);
const GUIDE: u16 = airhand_proto::session::gamepad_buttons::GUIDE;

fn info(id: u64) -> DeviceInfo {
    let device = [
        18, 1, 0, 2, 0xff, 0x47, 0xd0, 64, 0x5e, 4, 0xd1, 2, 0, 1, 1, 2, 3, 1,
    ];
    #[rustfmt::skip]
    let config = [
        9, 2, 32, 0, 1, 1, 0, 0xa0, 250,
        9, 4, 0, 0, 2, 0xff, 0x47, 0xd0, 0,
        7, 5, 1, 3, 64, 0, 4,
        7, 5, IN, 3, 64, 0, 4,
    ];
    DeviceInfo::new(Speed::Full, device, config)
        .expect("fixed Xbox One USB profile")
        .with_string(1, "Microsoft")
        .with_string(2, "Xbox One Controller")
        .with_string(3, &format!("{id:016X}"))
        .with_string(0xee, "MSFT100\u{90}")
}

// MS-GIPUSB metadata v1. Offsets in the device record are relative to that record.
// Controller, Gamepad, NavigationController and the Windows PC USB interface (§5.1).
#[rustfmt::skip]
const METADATA: &[u8; 198] = &[
    16,0, 1,0, 0,0, 0,0, 0,0, 0,0, 0,0, 198,0,
    135,0, 22,0, 27,0, 28,0, 35,0, 41,0, 70,0, 0,0, 0,0, 0,0, 0,0,
    1, 1,0, 1,0, // firmware 1.1
    0, // no audio
    6, 1,2,3,4,6,7, // upstream system commands
    5, 1,4,5,6,10, // downstream system commands
    1, 26,0, // Windows.Xbox.Input.Gamepad
    87,105,110,100,111,119,115,46,88,98,111,120,46,73,110,112,117,116,46,71,97,109,101,112,97,100,
    4,
    0x56,0xff,0x76,0x97,0xfd,0x9b,0x81,0x45,0xad,0x45,0xb6,0x45,0xbb,0xa5,0x26,0xd6,
    0x2c,0x40,0x2e,0x08,0xdf,0x07,0xe1,0x45,0xa5,0xab,0xa3,0x12,0x7a,0xf1,0x97,0xb5,
    0xe7,0x1f,0xf3,0xb8,0x86,0x73,0xe9,0x40,0xa9,0xf8,0x2f,0x21,0x26,0x3a,0xcf,0xb7,
    0x77,0xce,0x34,0x7a,0xe2,0x7d,0xc6,0x45,0x8c,0xa4,0x00,0x42,0xc0,0x8b,0xd9,0x4a,
    2, // Input report (14 bytes), direct motor (9 bytes)
    23,0, 0x20,14,0, 1,0, 16,0,0,0, 0,0,0,0, 0,0,0,0, 0,0,0,0,
    23,0, 0x09, 9,0, 1,0,  8,0,0,0, 0,0,0,0, 0,0,0,0, 0,0,0,0,
];

fn next(seq: &mut u8) -> u8 {
    *seq = seq.wrapping_add(1).max(1);
    *seq
}

fn report(s: GamepadState, seq: u8) -> [u8; 18] {
    // Menu/View, ABXY, D-pad, bumpers, stick clicks. Guide is a separate command.
    let b = s.buttons.0;
    let buttons =
        (b & 0x30) >> 2 | (b & 0xf000) >> 8 | (b & 15) << 8 | (b & 0x300) << 4 | (b & 0xc0) << 8;
    let trigger = |v: u8| (u32::from(v) * 1023 + 127) / 255;
    let mut buf = [0; 18];
    buf[..4].copy_from_slice(&[0x20, 0, seq, 14]);
    for (chunk, value) in buf[4..].chunks_exact_mut(2).zip([
        buttons,
        trigger(s.left_trigger) as u16,
        trigger(s.right_trigger) as u16,
        s.left_x as u16,
        s.left_y as u16,
        s.right_x as u16,
        s.right_y as u16,
    ]) {
        chunk.copy_from_slice(&value.to_le_bytes());
    }
    buf
}

struct Motors {
    start: Instant,
    end: Instant,
    levels: (u8, u8),
}

impl Motors {
    fn parse(data: &[u8], now: Instant) -> Option<Self> {
        let &[0, mask, lt, rt, left, right, duration, delay, repeat] = data else {
            return None;
        };
        let level = |bit: u8, v: u8| if mask & bit != 0 { v.min(100) } else { 0 };
        // Airhand has two motors. Mix trigger impulses into the corresponding grip.
        let scale = |v: u8| ((u16::from(v) * 255 + 50) / 100) as u8;
        let levels = (
            scale(level(2, left).max(level(8, lt))),
            scale(level(1, right).max(level(4, rt))),
        );
        if duration == 0 || levels == (0, 0) {
            return None;
        }
        let start = now + Duration::from_millis(10 * u64::from(delay));
        let end = start + Duration::from_millis(10 * u64::from(duration) * (1 + u64::from(repeat)));
        Some(Self { start, end, levels })
    }
}

#[derive(Default)]
struct State {
    pad: GamepadState,
    fresh: bool,
    active: bool,
    command_seq: u8,
    input_seq: u8,
    pending: VecDeque<Vec<u8>>,
    // (sequence, expected acknowledged offset)
    metadata: Option<(u8, usize)>,
    timer: Option<Instant>,
    motors: Option<Motors>,
}

impl State {
    fn command(&mut self, kind: u8, body: &[u8]) {
        let mut msg = vec![kind, SYSTEM, next(&mut self.command_seq), body.len() as u8];
        msg.extend_from_slice(body);
        self.queue(msg);
    }

    fn queue(&mut self, msg: Vec<u8>) {
        if self.pending.len() == 32 {
            self.pending.pop_front();
        }
        self.pending.push_back(msg);
    }

    fn update(&mut self, pad: GamepadState) {
        if self.active && pad != self.pad {
            if (pad.buttons.0 ^ self.pad.buttons.0) & GUIDE != 0 {
                self.command(7, &[u8::from(pad.buttons.0 & GUIDE != 0), 0x5b]);
            }
            self.fresh = true;
        }
        self.pad = pad;
    }

    fn fragment(&mut self, seq: u8, offset: usize) {
        let total = METADATA.len();
        let end = (offset + 58).min(total);
        let size = (end - offset) as u8;
        let (flags, marker) = match offset {
            0 => (0xf0, total),
            _ if end == total && size != 0 => (0xb0, offset),
            _ => (0xa0, offset),
        };
        // Variable-length fields, padded to an even header (MS-GIPUSB Tables 35–38).
        let fields = if marker < 128 {
            [size | 128, 0, marker as u8]
        } else {
            [size, marker as u8 | 128, (marker >> 7) as u8]
        };
        let mut msg = vec![4, flags, seq];
        msg.extend_from_slice(&fields);
        msg.extend_from_slice(&METADATA[offset..end]);
        self.queue(msg);
    }

    fn receive(&mut self, kind: u8, flags: u8, seq: u8, body: &[u8], now: Instant) {
        if flags & 0xcf != 0 {
            return;
        } // no expansions or fragmented downstream packets
        if flags & 0x10 != 0 {
            self.queue(vec![
                1,
                SYSTEM,
                seq,
                9,
                0,
                kind,
                flags & SYSTEM,
                0,
                0,
                0,
                0,
                64,
                0,
            ]);
        }
        match (kind, flags & SYSTEM, body) {
            (4, SYSTEM, []) => {
                self.timer = None;
                self.pending.clear();
                self.metadata = Some((seq, 58));
                self.fragment(seq, 0);
            }
            (1, SYSTEM, [0, 4, SYSTEM, lo, hi, 0, 0, _, _]) => {
                let end = u16::from_le_bytes([*lo, *hi]) as usize;
                if self.metadata != Some((seq, end)) {
                    return;
                }
                if end == METADATA.len() {
                    self.fragment(seq, end);
                    self.metadata = None;
                } else {
                    for offset in (end..METADATA.len()).step_by(58) {
                        self.fragment(seq, offset);
                    }
                    self.metadata = Some((seq, METADATA.len()));
                }
            }
            // Some Windows drivers use the extended START form.
            (5, SYSTEM, [0] | [6, _, _, _, _, _, _, 0x55, 0x53, _, _, _, _, _, _]) => {
                self.active = true;
                self.fresh = true;
                self.timer = Some(now + Duration::from_secs(10));
                self.command(3, &[0x80, 0, 0, 0]);
                if self.pad.buttons.0 & GUIDE != 0 {
                    self.command(7, &[1, 0x5b]);
                }
            }
            (5, SYSTEM, [state @ (1 | 4 | 7)]) => {
                *self = Self {
                    pad: self.pad,
                    ..Self::default()
                };
                if *state != 1 {
                    self.command(3, &[0; 4]);
                }
                if *state == 7 {
                    self.timer = Some(now + HELLO_INTERVAL);
                }
            }
            (5, SYSTEM, [5]) => self.motors = None,
            (9, 0, _) if self.active => self.motors = Motors::parse(body, now),
            _ => {}
        }
    }

    fn tick(&mut self, now: Instant, id: u64) -> ((u8, u8), Option<Instant>) {
        if self.timer.is_some_and(|t| t <= now) {
            if self.active {
                self.command(3, &[0x80, 0, 0, 0]);
                self.timer = Some(now + Duration::from_secs(20));
            } else {
                let mut hello = id.to_le_bytes().to_vec();
                hello.extend_from_slice(&[
                    0x5e, 4, 0xd1, 2, 1, 0, 1, 0, 0, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0,
                ]);
                self.pending.clear();
                self.command(2, &hello);
                self.timer = Some(now + HELLO_INTERVAL);
            }
        }
        let (levels, deadline) = match &self.motors {
            Some(m) if now < m.start => ((0, 0), m.start),
            Some(m) if now < m.end => (m.levels, m.end),
            _ => {
                self.motors = None;
                return ((0, 0), self.timer);
            }
        };
        (
            levels,
            Some(self.timer.map_or(deadline, |t| deadline.min(t))),
        )
    }
}

struct Device {
    info: DeviceInfo,
    id: u64,
    state: Mutex<State>,
    wake: OnceLock<mpsc::SyncSender<()>>,
    output: Box<dyn Fn(u8, u8) + Send + Sync>,
}

impl Device {
    fn wake(&self) {
        if let Some(tx) = self.wake.get() {
            let _ = tx.try_send(());
        }
    }
}

impl UsbDevice for Device {
    fn info(&self) -> &DeviceInfo {
        &self.info
    }

    fn control(&self, s: &SetupPacket, _: &[u8], reply: &mut [u8]) -> ControlOutcome {
        if (s.request_type, s.request, s.index) != (0xc0, 0x90, 4) {
            return ControlOutcome::NotHandled;
        }
        let mut compat = [0; 40];
        compat[..9].copy_from_slice(&[40, 0, 0, 0, 0, 1, 4, 0, 1]);
        compat[17] = 1;
        compat[18..24].copy_from_slice(b"XGIP10");
        let n = reply.len().min(compat.len());
        reply[..n].copy_from_slice(&compat[..n]);
        ControlOutcome::Data(n)
    }

    fn on_link(&self, event: LinkEvent) {
        let timer = match event {
            LinkEvent::Configured(1) => Some(Instant::now()),
            LinkEvent::Configured(0) | LinkEvent::Reset | LinkEvent::Disconnected => None,
            _ => return,
        };
        let mut s = self.state.lock().unwrap();
        *s = State {
            pad: s.pad,
            timer,
            ..State::default()
        };
        drop(s);
        self.wake();
    }

    fn on_out(&self, ep: u8, mut data: &[u8]) -> bool {
        if ep != 1 {
            return false;
        }
        let mut s = self.state.lock().unwrap();
        while let [kind, flags, seq, size, rest @ ..] = data {
            let Some((body, tail)) = rest.split_at_checked(*size as usize) else {
                break;
            };
            if *flags & 0x80 != 0 || *size > 60 {
                break;
            }
            s.receive(*kind, *flags, *seq, body, Instant::now());
            data = tail;
        }
        drop(s);
        self.wake();
        true
    }

    fn poll_in(&self, ep: u8, buf: &mut [u8]) -> Option<usize> {
        if ep != IN {
            return None;
        }
        let mut s = self.state.lock().unwrap();
        if let Some(msg) = s.pending.front() {
            let n = msg.len();
            buf.get_mut(..n)?.copy_from_slice(msg);
            s.pending.pop_front();
            return Some(n);
        }
        if s.active && s.fresh && buf.len() >= 18 {
            buf[..18].copy_from_slice(&report(s.pad, next(&mut s.input_seq)));
            s.fresh = false;
            return Some(18);
        }
        None
    }
}

#[derive(Clone)]
pub(super) struct XboxOne(Arc<VirtualDevice<Device>>);

impl XboxOne {
    pub(super) fn new(output: impl Fn(u8, u8) + Send + Sync + 'static) -> Self {
        let id = 0x0000_fffb_0000_0000 | u64::from(rand::random::<u32>());
        Self(Arc::new(VirtualDevice::new(Device {
            info: info(id),
            id,
            state: Mutex::default(),
            wake: OnceLock::new(),
            output: Box::new(output),
        })))
    }

    #[cfg(test)]
    pub(super) fn started(&self) -> bool {
        let state = self.0.device().state.lock().unwrap();
        state.active && state.input_seq != 0
    }

    pub(super) fn set_state(&self, pad: GamepadState) {
        self.0.device().state.lock().unwrap().update(pad);
        self.0.notify_in(IN);
    }

    // OUT responses must wake pre-submitted IN requests, even for a stationary pad.
    // Sleep until the next hello, status or motor deadline. Never own the USB link
    // while asleep, so dropping the last handle disconnects the channel.
    pub(super) fn plug(&self, dock: &Dock) -> airhand_dock::Result<Plugged> {
        if self.0.device().wake.get().is_none() {
            let (tx, rx) = mpsc::sync_channel(1);
            let weak = Arc::downgrade(&self.0);
            std::thread::Builder::new()
                .name("airhand-xbox-one".into())
                .spawn(move || {
                    let mut last = (0, 0);
                    while let Some(link) = weak.upgrade() {
                        let d = link.device();
                        let (levels, deadline) = d.state.lock().unwrap().tick(Instant::now(), d.id);
                        if last != levels {
                            (d.output)(levels.0, levels.1);
                            last = levels;
                        }
                        link.notify_in(IN);
                        drop(link);
                        match deadline {
                            Some(t) => {
                                if matches!(
                                    rx.recv_timeout(t.saturating_duration_since(Instant::now())),
                                    Err(mpsc::RecvTimeoutError::Disconnected)
                                ) {
                                    break;
                                }
                            }
                            None => {
                                if rx.recv().is_err() {
                                    break;
                                }
                            }
                        }
                    }
                })?;
            let _ = self.0.device().wake.set(tx);
        }
        dock.plug(self.0.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use airhand_dock::Buttons;

    #[test]
    fn usb_discovery_and_metadata_handshake() {
        let pad = XboxOne::new(|_, _| {});
        let dev = pad.0.device();
        assert_eq!(dev.info().vendor_id(), 0x045e);
        assert_eq!(dev.info().product_id(), 0x02d1);
        assert_eq!(dev.info().string(0xee).unwrap()[16..], [0x90, 0]);
        let setup = SetupPacket::from_bytes([0xc0, 0x90, 0, 0, 4, 0, 40, 0]);
        let mut buf = [0; 64];
        assert_eq!(dev.control(&setup, &[], &mut buf), ControlOutcome::Data(40));
        assert_eq!(&buf[18..24], b"XGIP10");
        dev.on_link(LinkEvent::Configured(1));
        let now = Instant::now();
        dev.state.lock().unwrap().tick(now, dev.id);
        assert_eq!(dev.poll_in(IN, &mut buf), Some(32));
        assert_eq!(&buf[..4], &[2, SYSTEM, 1, 28]);
        assert_eq!(&buf[4..12], &dev.id.to_le_bytes());
        assert_eq!(&buf[12..16], &dev.info().device_descriptor()[8..12]);
        assert!(dev.on_out(1, &[4, SYSTEM, 8, 0]));
        assert_eq!(dev.poll_in(IN, &mut buf), Some(64));
        assert_eq!(&buf[..6], &[4, 0xf0, 8, 58, 0xc6, 1]);
        let mut metadata = buf[6..].to_vec();
        let ack = |seq, end| dev.on_out(1, &[1, SYSTEM, seq, 9, 0, 4, SYSTEM, end, 0, 0, 0, 64, 0]);
        ack(7, 58);
        ack(8, 198);
        assert_eq!(dev.poll_in(IN, &mut buf), None);
        ack(8, 58);
        for (flags, offset) in [(0xa0, 58), (0xa0, 116), (0xb0, 174)] {
            let n = dev.poll_in(IN, &mut buf).unwrap();
            assert_eq!(&buf[..3], &[4, flags, 8]);
            assert_eq!(buf[3] & 127, (n - 6) as u8);
            let at = if buf[3] >= 128 {
                buf[5]
            } else {
                (buf[4] & 127) | (buf[5] << 7)
            };
            assert_eq!(at, offset);
            metadata.extend_from_slice(&buf[6..n]);
        }
        assert_eq!(metadata, METADATA);
        ack(8, 198);
        assert_eq!(dev.poll_in(IN, &mut buf), Some(6));
        assert_eq!(&buf[..6], &[4, 0xa0, 8, 0, 0xc6, 1]);
    }

    #[test]
    fn input_at_start_guide_and_release() {
        let pad = XboxOne::new(|_, _| {});
        let dev = pad.0.device();
        let mut buf = [0; 64];
        pad.set_state(GamepadState {
            buttons: Buttons(0x1000 | 0x10 | 0x04 | 0x200 | 0x40 | GUIDE),
            left_trigger: 255,
            right_trigger: 128,
            left_x: i16::MIN,
            left_y: i16::MAX,
            right_x: -1,
            right_y: 1,
        });
        assert_eq!(dev.poll_in(IN, &mut buf), None);
        dev.on_out(1, &[5, SYSTEM, 1, 1, 0]);
        assert_eq!(dev.poll_in(IN, &mut buf), Some(8));
        assert_eq!(buf[0], 3);
        assert_eq!(dev.poll_in(IN, &mut buf), Some(6));
        assert_eq!(&buf[..6], &[7, SYSTEM, 2, 2, 1, 0x5b]);
        assert_eq!(dev.poll_in(IN, &mut buf), Some(18));
        assert_eq!(
            &buf[..18],
            &[
                0x20, 0, 1, 14, 0x14, 0x64, 255, 3, 2, 2, 0, 128, 255, 127, 255, 255, 1, 0
            ]
        );
        pad.set_state(GamepadState::default());
        assert_eq!(dev.poll_in(IN, &mut buf), Some(6));
        assert_eq!(&buf[4..6], &[0, 0x5b]);
        assert_eq!(dev.poll_in(IN, &mut buf), Some(18));
        assert_eq!(&buf[4..18], &[0; 14]);
        dev.on_link(LinkEvent::Reset);
        assert_eq!(dev.poll_in(IN, &mut buf), None);
    }

    #[test]
    fn motor_masks_deadlines_and_quiesce() {
        let now = Instant::now();
        let mut s = State::default();
        s.receive(5, SYSTEM, 1, &[0], now);
        s.receive(9, 0, 2, &[0, 11, 100, 100, 10, 50, 2, 1, 1], now);
        let at = |ms| now + Duration::from_millis(ms);
        assert_eq!(s.tick(now, 0), ((0, 0), Some(at(10))));
        assert_eq!(s.tick(at(10), 0), ((255, 128), Some(at(50))));
        assert_eq!(s.tick(at(50), 0).0, (0, 0));
        s.receive(9, 0, 3, &[0, 3, 0, 0, 100, 0, 20, 0, 0], at(60));
        assert_eq!(s.tick(at(60), 0).0, (255, 0));
        s.receive(5, SYSTEM, 4, &[5], at(61));
        assert_eq!(s.tick(at(61), 0).0, (0, 0));
    }

    #[test]
    #[ignore = "needs a USB/IP host and an Xbox One driver"]
    fn plug_idle_xbox_one() {
        let pad = XboxOne::new(|large, small| println!("rumble {large} {small}"));
        let _lease = pad.plug(&Dock::new().unwrap()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(12);
        while Instant::now() < deadline {
            if pad.started() {
                println!("Xbox One driver started and read input");
                std::thread::sleep(Duration::from_secs(6));
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let s = pad.0.device().state.lock().unwrap();
        panic!(
            "no input read: active={} hello/status seq={} metadata={:?}",
            s.active, s.command_seq, s.metadata
        );
    }
}
