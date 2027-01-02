//! Windows 的虚拟麦克风：经 [airhand-dock](https://github.com/sqlpxc/airhand-dock) 和 usbip-win2 插上的一个 USB 麦克风
//! （USB Audio Class 1.0，见 `airhand_dock::Microphone`），和控制端的手柄插在同一个 [`Dock`] 上（见 `crate::runtime::dock`）。
//! Windows 用自带的 usbaudio.sys 驱动它，程序里看到的是录音设备"麦克风 (Airhand Microphone)"：除了 usbip-win2
//! （Airhand 的安装程序带着）不用装别的驱动，不要管理员权限，不用独占模式，也不改声音设置。
//!
//! * 插上要几十毫秒，Windows 发布录音设备还要一秒左右。控制端打开麦克风时，播放线程插上它、等到录音设备
//!   能用了才说能接（[`open`]，之前是 `Preparing`）。这台电脑第一次插上它时要等得久一些（见 [`FIRST_SETTLE`]）；
//! * 拔掉的话，选了它的程序（会议软件）会换成别的麦克风：可能是这台电脑上真的麦克风！所以控制端关掉麦克风时
//!   不拔，只是不往里写，它就是一个静音的麦克风。打开过麦克风的会话（[`hold`]）都结束了才拔：
//!   会话一结束（[`release`]，任务被中止了也算）开始等 [`KEEP`]，这期间连回来接着用；正常结束的（控制端断开、
//!   本机断开了它）不等，马上拔（[`ended`]）；
//! * 序列号固定：Windows 每次都认得是同一个设备，程序里的选择、默认录音设备的设置都还在；
//! * 插拔都会阻塞（拔掉要等系统放开设备，最多几秒），不在异步任务里做：插在播放线程里，拔在单独的线程里。
//!   插、拔都拿着 [`DEVICE`] 的锁做，一个接一个。

use std::collections::BTreeSet;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use airhand_dock::{BackendKind, Dock, ErrorKind, Microphone, MicrophoneConfig, Plugged};
use airhand_proto::media::AUDIO_SAMPLE_RATE;
use airhand_proto::session::MicState;
use anyhow::{Result, bail};
use tracing::{info, warn};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_LOCATE_DEVNODE_PHANTOM, CM_Locate_DevNodeW, CR_SUCCESS,
};
use windows::core::HSTRING;

use super::wasapi::{self, Endpoint};
use super::{Format, Output, Sample, Status};

/// 录音设备的名字（USB 的产品名），程序里看到的是"麦克风 (Airhand Microphone)"。测试用另一个，不碰这台电脑上
/// 正在用的那个
pub(super) const NAME: &str = if cfg!(test) {
    "Airhand Test Microphone"
} else {
    "Airhand Microphone"
};
/// USB 的厂商、产品 ID（airhand-dock 默认的那一对，Linux 的 USB 声卡 gadget 也用它）。和序列号一起就是
/// Windows 认设备的依据：设备实例 `USB\VID_1D6B&PID_0101\<序列号>`
const VENDOR_ID: u16 = 0x1D6B;
const PRODUCT_ID: u16 = 0x0101;

/// USB 序列号（见模块说明）。测试可以用 `AIRHAND_TEST_MIC_SERIAL` 换一个，当作这台电脑第一次插上它
fn serial() -> String {
    #[cfg(test)]
    if let Ok(s) = std::env::var("AIRHAND_TEST_MIC_SERIAL") {
        return s;
    }
    if cfg!(test) {
        "AIRHANDTEST1"
    } else {
        "AIRHANDMIC1"
    }
    .into()
}

/// 这台电脑第一次插上它时，录音设备要一直能用这么久才算好了：Windows 还在装这个设备，录音设备出现
/// 一秒多之后会停用两秒左右再回来，这期间打开它的程序会断掉（这之后再插上就不会了）
const FIRST_SETTLE: Duration = Duration::from_secs(4);
/// 第一次插上时录音设备停用过又回来了（Windows 装好了）：再能用这么久就算好了
const SETTLED: Duration = Duration::from_millis(500);
/// 插不上（不是缺驱动）时过这么久再试：插一次最多要等十秒
const RETRY: Duration = Duration::from_secs(5);
/// 插上之后录音设备这么久还没出现，就告诉控制端打不开（接着等）
const ENDPOINT_WAIT: Duration = Duration::from_secs(20);
/// 最后一个打开过麦克风的会话断掉（不是正常结束）之后，麦克风留这么久等它重连（和手柄一样）
const KEEP: Duration = crate::runtime::gamepad::KEEP;

/// 写进去的格式：和收到的声音一样是 48 kHz 单声道，16 位是麦克风自己的格式
const FORMAT: Format = Format {
    sample: Sample::I16,
    channels: 1,
    rate: AUDIO_SAMPLE_RATE,
    block_align: 2,
};

/// 插着的麦克风
struct Device {
    mic: Microphone,
    /// 丢掉就是拔掉（会阻塞）
    plugged: Plugged,
    /// 什么时候插上的
    at: Instant,
    /// 录音设备要一直能用多久才算好了：这台电脑认得的设备不用等，第一次插上的见 [`FIRST_SETTLE`]
    settle: Duration,
    /// 录音设备从什么时候起一直能用
    active_since: Option<Instant>,
}

struct Slot {
    device: Option<Device>,
    /// 上次插不上：告诉控制端的状态，这之前不再试
    failed: Option<(Status, Instant)>,
}

/// 插拔的锁（见模块说明）
static DEVICE: Mutex<Slot> = Mutex::new(Slot {
    device: None,
    failed: None,
});

fn slot() -> MutexGuard<'static, Slot> {
    DEVICE.lock().unwrap_or_else(|e| e.into_inner())
}

/// 打开过麦克风、还没结束的会话
struct Holders {
    sessions: BTreeSet<u64>,
    /// 每有一个会话打开麦克风加一：等着拔的线程据此知道这期间有没有会话用过它
    epoch: u64,
    /// 最后结束的会话和那时的 `epoch`（[`ended`] 据此认出它）
    last: Option<(u64, u64)>,
}

impl Holders {
    const fn new() -> Self {
        Self {
            sessions: BTreeSet::new(),
            epoch: 0,
            last: None,
        }
    }

    fn hold(&mut self, session_id: u64) {
        self.epoch += 1;
        self.sessions.insert(session_id);
    }

    /// 会话结束了：它是最后一个的话，返回现在的 `epoch`（该拔了）
    fn release(&mut self, session_id: u64) -> Option<u64> {
        if !(self.sessions.remove(&session_id) && self.sessions.is_empty()) {
            return None;
        }
        self.last = Some((session_id, self.epoch));
        Some(self.epoch)
    }

    /// 会话正常结束了：它是最后一个、之后也没有会话再打开过麦克风的话，返回它结束时的 `epoch`
    fn ended(&self, session_id: u64) -> Option<u64> {
        self.last
            .filter(|&(s, epoch)| s == session_id && self.unused_since(epoch))
            .map(|(_, epoch)| epoch)
    }

    /// 从 `epoch` 那时起没有会话再打开过麦克风
    fn unused_since(&self, epoch: u64) -> bool {
        self.sessions.is_empty() && self.epoch == epoch
    }
}

static HOLDERS: Mutex<Holders> = Mutex::new(Holders::new());

fn holders() -> MutexGuard<'static, Holders> {
    HOLDERS.lock().unwrap_or_else(|e| e.into_inner())
}

/// airhand-dock 说的原因 → 告诉控制端的（和手柄一样：缺驱动的装好就能用，别的是出错了）
fn state(reason: Option<ErrorKind>) -> MicState {
    match reason {
        Some(ErrorKind::BackendUnavailable) => MicState::NoDriver,
        _ => MicState::Failed,
    }
}

/// 能不能接（不插、没有副作用）：装好了能用的 usbip-win2 就能接。会阻塞（要打开 usbip-win2 的设备）
pub(super) fn probe() -> Status {
    let s = Dock::status(BackendKind::Auto);
    if s.available {
        (MicState::Ready, None)
    } else {
        (state(s.reason), s.problem)
    }
}

/// 会话 `session_id` 打开了麦克风：插上之后留到它结束（见模块说明）
pub(super) fn hold(session_id: u64) {
    holders().hold(session_id);
}

/// 会话结束了（丢掉它的 [`super::MicSession`] 时）。打开过麦克风的会话都结束了的话，过 [`KEEP`] 拔掉它
/// （正常结束的会话接着由 [`ended`] 马上拔）。不阻塞
pub(super) fn release(session_id: u64) {
    if let Some(epoch) = holders().release(session_id) {
        unplug_later(epoch, KEEP);
    }
}

/// 会话正常结束了（控制端断开、本机断开了它，在 [`release`] 之后）：它是最后一个打开过麦克风的话，不等它重连，
/// 马上拔掉。不阻塞
pub(super) fn ended(session_id: u64) {
    if let Some(epoch) = holders().ended(session_id) {
        unplug_later(epoch, Duration::ZERO);
    }
}

/// 在另一个线程上：等 `wait`，这期间没有会话再打开过麦克风的话拔掉它
fn unplug_later(epoch: u64, wait: Duration) {
    let spawned = std::thread::Builder::new()
        .name("airhand-mic-unplug".into())
        .spawn(move || {
            std::thread::sleep(wait);
            unplug_unused(epoch);
        });
    if let Err(e) = spawned {
        warn!("can't start the thread that unplugs the virtual microphone: {e}");
    }
}

/// 从 `epoch` 那时起没有会话再打开过麦克风的话，拔掉它
fn unplug_unused(epoch: u64) {
    let mut slot = slot();
    // 拿到插拔的锁之后再看：等着的时候可能又有会话打开了麦克风（它的播放线程可能正插着）
    if !holders().unused_since(epoch) {
        return;
    }
    slot.failed = None;
    if let Some(d) = slot.device.take() {
        info!("no session uses the virtual microphone any more, unplugging it");
        drop(d.plugged);
    }
}

/// 播放线程打开麦克风（[`super::Opener`]）：没插上就插上，等到 Windows 发布了它的录音设备
pub(super) fn open() -> Result<Result<Box<dyn Output>, Status>> {
    let mut slot = slot();
    // 插着的断开了（usbip-win2 拔掉了它、被卸载了……）：重新插
    if slot
        .device
        .as_ref()
        .is_some_and(|d| !d.plugged.is_connected())
    {
        warn!("the virtual microphone was unplugged, plugging it in again");
        slot.device = None;
    }
    if slot.device.is_none() {
        if let Some((status, until)) = &slot.failed
            && Instant::now() < *until
        {
            return Ok(Err(status.clone()));
        }
        // 会话在插上之前就都结束了（播放线程马上也会停下）：不插，不然没人拔
        if holders().sessions.is_empty() {
            return Ok(Err((MicState::Preparing, None)));
        }
        match plug() {
            Ok(d) => {
                info!(plugged = ?d.plugged, "plugged the virtual microphone");
                slot.failed = None;
                slot.device = Some(d);
            }
            Err(e) => {
                warn!("can't plug the virtual microphone: {e}");
                let status = (state(Some(e.kind())), Some(e.to_string()));
                slot.failed = Some((status.clone(), Instant::now() + RETRY));
                return Ok(Err(status));
            }
        }
    }
    let Some(d) = &mut slot.device else {
        unreachable!("plugged above")
    };
    let endpoint = wasapi::capture_endpoint(NAME)?;
    if endpoint != Endpoint::Active {
        d.active_since = None;
    }
    let waiting = d.at.elapsed() < ENDPOINT_WAIT;
    match endpoint {
        Endpoint::Active => {
            let since = *d.active_since.get_or_insert_with(Instant::now);
            if since.elapsed() < d.settle {
                return Ok(Err((MicState::Preparing, None)));
            }
            Ok(Ok(Box::new(UsbOutput {
                mic: d.mic.clone(),
                bytes: Vec::new(),
                samples: Vec::new(),
            })))
        }
        // 第一次插上，Windows 还在装它（见 FIRST_SETTLE）
        Endpoint::Disabled if !d.settle.is_zero() && waiting => {
            d.settle = SETTLED;
            Ok(Err((MicState::Preparing, None)))
        }
        Endpoint::Disabled => bail!("{NAME} is disabled in the Windows sound settings"),
        Endpoint::Missing if waiting => Ok(Err((MicState::Preparing, None))),
        Endpoint::Missing => Ok(Err((
            MicState::Failed,
            Some(format!("Windows hasn't set up {NAME} yet")),
        ))),
    }
}

fn plug() -> airhand_dock::Result<Device> {
    let serial = serial();
    let known = known(&serial);
    let mic = Microphone::with_config(
        MicrophoneConfig::default()
            .ids(VENDOR_ID, PRODUCT_ID)
            .manufacturer("Airhand")
            .product(NAME)
            .serial(serial),
    )?;
    let plugged = crate::runtime::dock::get()?.plug(&mic)?;
    if !known {
        info!("this computer hasn't seen the virtual microphone before, Windows is setting it up");
    }
    Ok(Device {
        mic,
        plugged,
        at: Instant::now(),
        settle: if known { Duration::ZERO } else { FIRST_SETTLE },
        active_since: None,
    })
}

/// 这台电脑以前插过序列号是 `serial` 的麦克风没有（PnP 里有它的设备实例，现在不在也算）
fn known(serial: &str) -> bool {
    let id = HSTRING::from(format!(
        r"USB\VID_{VENDOR_ID:04X}&PID_{PRODUCT_ID:04X}\{serial}"
    ));
    let mut node = 0u32;
    unsafe { CM_Locate_DevNodeW(&mut node, &id, CM_LOCATE_DEVNODE_PHANTOM) == CR_SUCCESS }
}

/// 往麦克风里写：它的队列按时间清空，不管有没有程序在录（见 `airhand_dock::Microphone`），排着的就是延迟
struct UsbOutput {
    mic: Microphone,
    bytes: Vec<u8>,
    samples: Vec<i16>,
}

impl Output for UsbOutput {
    fn format(&self) -> Format {
        FORMAT
    }

    fn buffered(&mut self) -> Result<(usize, usize)> {
        if !self.mic.is_connected() {
            bail!("{NAME} was unplugged");
        }
        Ok((self.mic.queued(), self.mic.capacity()))
    }

    fn write(&mut self, frames: usize, fill: &mut dyn FnMut(&mut [u8])) -> Result<()> {
        self.bytes.resize(frames * FORMAT.block_align, 0);
        fill(&mut self.bytes);
        self.samples.clear();
        self.samples.extend(
            self.bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| i16::from_le_bytes(*b)),
        );
        self.mic.write(&self.samples);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 打开过麦克风的会话都结束了才拔；等着拔的期间有会话打开过的，不拔；正常结束的只有最后一个算数
    #[test]
    fn unplugged_when_the_last_holder_ends() {
        let mut h = Holders::new();
        h.hold(1);
        h.hold(2);
        h.hold(1);
        assert_eq!(h.release(1), None, "session 2 still holds it");
        assert_eq!(h.ended(1), None, "not the last one");
        assert_eq!(h.release(3), None, "never held it");
        let epoch = h.release(2).unwrap();
        assert!(h.unused_since(epoch));
        assert_eq!(h.ended(2), Some(epoch));
        assert_eq!(h.release(2), None, "already released");
        // 断掉的会话在等它重连：连回来又打开了（还开着，或者又结束了）
        h.hold(4);
        assert!(!h.unused_since(epoch));
        assert_eq!(h.ended(2), None, "used again since");
        let later = h.release(4).unwrap();
        assert!(!h.unused_since(epoch), "a newer wait decides");
        assert!(h.unused_since(later));
        assert_eq!(h.ended(4), Some(later));
    }

    /// 真的插上虚拟麦克风（要装好 usbip-win2），像控制端那样每 20 ms 发一包 1 kHz 的声音，从它的录音设备录到的应该
    /// 还是 1 kHz。关掉麦克风之后它还插着，会话结束了才拔掉。
    /// `cargo test --lib mic_reaches_airhand_microphone -- --ignored --nocapture`
    #[test]
    #[ignore = "plugs a USB microphone through usbip-win2"]
    fn mic_reaches_airhand_microphone() {
        use crate::runtime::mic::wasapi::tests::Recorder;
        use crate::runtime::mic::{MicInput, MicSession, open as open_mic, tests::goertzel};
        use airhand_link::host::MicSink;
        use airhand_proto::media::{self, AudioHeader};
        use std::sync::Arc;

        let _ = tracing_subscriber::fmt()
            .with_env_filter("debug")
            .try_init();
        assert_eq!(probe().0, MicState::Ready, "{:?}", probe());
        let session = 7;
        let held = MicSession::new(session);
        let input = Arc::new(MicInput::default());
        let lease = open_mic(session, &input).expect("the microphone is free");
        // 插上，等 Windows 发布录音设备（第一次插上时还要装好设备）
        let deadline = Instant::now() + Duration::from_secs(60);
        while lease.status().0 != MicState::Ready {
            assert!(Instant::now() < deadline, "{:?}", lease.status());
            std::thread::sleep(Duration::from_millis(50));
        }
        let took = slot().device.as_ref().map(|d| d.at.elapsed());
        println!("ready {took:?} after plugging");
        assert!(known(&serial()), "Windows knows it from now on");
        let mut rec = Recorder::open().expect("record from the virtual microphone");
        let mut enc = opus::Encoder::new(
            AUDIO_SAMPLE_RATE,
            opus::Channels::Mono,
            opus::Application::Voip,
        )
        .unwrap();
        let mut phase = 0f64;
        let mut opus_buf = vec![0u8; 1000];
        let mut recorded = Vec::new();
        let start = Instant::now();
        for seq in 1..=100u32 {
            let at = start + Duration::from_millis(20 * (seq as u64 - 1));
            std::thread::sleep(at.saturating_duration_since(Instant::now()));
            let pcm: Vec<f32> = (0..960)
                .map(|_| {
                    let v = phase.sin() as f32 * 0.5;
                    phase += 2.0 * std::f64::consts::PI * 1000.0 / AUDIO_SAMPLE_RATE as f64;
                    v
                })
                .collect();
            let len = enc.encode_float(&pcm, &mut opus_buf).unwrap();
            let h = AudioHeader {
                seq,
                start: seq == 1,
                capture_us: seq as u64 * 20_000,
            };
            input.packet(media::frame(&h.encode(), &[&opus_buf[..len]])[4..].to_vec());
            rec.read(&mut recorded).unwrap();
        }
        std::thread::sleep(Duration::from_millis(200));
        rec.read(&mut recorded).unwrap();
        assert_eq!(lease.status().0, MicState::Ready, "{:?}", lease.status());
        let voice: Vec<f32> = recorded
            .iter()
            .copied()
            .skip_while(|v| v.abs() < 0.05)
            .collect();
        let secs = voice.len() as f64 / AUDIO_SAMPLE_RATE as f64;
        let windows: Vec<f32> = voice
            .chunks(480)
            .take(150)
            .map(|w| (w.iter().map(|v| v * v).sum::<f32>() / w.len() as f32).sqrt())
            .collect();
        let quiet = windows.iter().filter(|r| **r < 0.1).count();
        let at = |f| goertzel(&voice, AUDIO_SAMPLE_RATE as f64, f);
        let (tone, others) = (at(1000.0), [at(500.0), at(918.0), at(1088.0)]);
        println!(
            "recorded {secs:.2} s of voice, {quiet} quiet 10 ms windows: 1 kHz {tone:.3}, \
             500/918/1088 Hz {others:.4?}"
        );
        assert!(secs > 1.0, "too little voice came out of the microphone");
        assert!(quiet <= 3, "the voice broke up");
        assert!(tone > 0.15, "too quiet: {tone}");
        assert!(
            others.iter().all(|o| tone > o * 20.0),
            "the voice came out at the wrong pitch"
        );
        drop(rec);

        // 关掉：还插着（一个静音的麦克风），选了它的程序不会换成别的麦克风
        drop(lease);
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(wasapi::capture_endpoint(NAME).unwrap(), Endpoint::Active);
        // 会话结束了：断掉的会等它重连，正常结束的马上拔掉
        drop(held);
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(wasapi::capture_endpoint(NAME).unwrap(), Endpoint::Active);
        super::super::ended(session, true);
        let deadline = Instant::now() + Duration::from_secs(10);
        while wasapi::capture_endpoint(NAME).unwrap() != Endpoint::Missing {
            assert!(Instant::now() < deadline, "still plugged");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(slot().device.is_none());
    }
}
