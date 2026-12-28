//! Native USB only. All IOKit calls, including teardown, run on this worker.
use airhand_link::controller::dualsense::Io;
use airhand_proto::session::DualSenseUp as Up;
use std::{
    ffi::c_void,
    sync::Mutex,
    time::{Duration, Instant},
};

unsafe extern "C" {
    fn ah_ds_open(error: *mut i32, detail: *mut u8, detail_len: usize) -> *mut c_void;
    fn ah_ds_feature(device: *mut c_void, id: u8, bytes: *mut u8, len: usize) -> bool;
    fn ah_ds_poll(device: *mut c_void, report: *mut u8) -> i32;
    fn ah_ds_output(device: *mut c_void, report: *const u8, len: usize) -> bool;
    fn ah_ds_audio(device: *mut c_void, bytes: *const u8, len: usize);
    fn ah_ds_audio_idle(device: *mut c_void);
    fn ah_ds_record(device: *mut c_void, on: bool) -> i32;
    fn ah_ds_read(device: *mut c_void, bytes: *mut u8, len: usize) -> bool;
    fn ah_ds_close(device: *mut c_void);
}

struct Device(*mut c_void);
impl Drop for Device {
    fn drop(&mut self) {
        unsafe { ah_ds_close(self.0) }
    }
}
impl Device {
    fn feature(&self, id: u8, n: usize) -> Result<Vec<u8>, String> {
        let mut bytes = vec![0; n];
        if !unsafe { ah_ds_feature(self.0, id, bytes.as_mut_ptr(), n) } {
            return Err(format!("USB HID GET_REPORT {id:#04x}"));
        }
        Ok(bytes)
    }
}

pub fn run(io: &Io) -> Result<(), String> {
    // A second tab must never take over the same physical device. Allow the
    // previous run loop to drain when switching tabs or microphone consent.
    static EXCLUSIVE: Mutex<()> = Mutex::new(());
    let start = Instant::now();
    let _guard = loop {
        if let Ok(lock) = EXCLUSIVE.try_lock() {
            break lock;
        }
        if !io.active() {
            return Ok(());
        }
        if start.elapsed() > Duration::from_secs(2) {
            return Err("DualSense busy".into());
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let mut error = 0;
    let mut detail = [0u8; 256];
    let raw = unsafe { ah_ds_open(&mut error, detail.as_mut_ptr(), detail.len()) };
    if raw.is_null() {
        let len = detail.iter().position(|&b| b == 0).unwrap_or(detail.len());
        let msg = String::from_utf8_lossy(&detail[..len]).trim().to_string();
        if !msg.is_empty() {
            return Err(msg);
        }
        return Err(match error {
            2 => "USB HID access",
            3 => "DualSense 48 kHz / 4 ch output",
            4 => "Multiple USB DualSense controllers",
            _ => "USB DualSense (054c:0ce6)",
        }
        .into());
    }
    let device = Device(raw);
    if !io.send(Up::Open {
        calibration: device.feature(5, 41)?,
        pairing: device.feature(9, 20)?,
        firmware: device.feature(32, 64)?,
    }) {
        return Err("USB/IP".into());
    }
    let mut recording = false;
    let mut permission_check = Instant::now();
    let mut report = [0; 64];
    let mut pcm = [0; 192 * 4];
    let mut last = Instant::now();
    let mut last_audio: Option<Instant> = None;
    while io.active() {
        for b in io.output.try_iter().take(32) {
            if !unsafe { ah_ds_output(raw, b.as_ptr(), b.len()) } {
                return Err("USB HID SET_REPORT".into());
            }
        }
        for b in io.playback.try_iter().take(32) {
            unsafe { ah_ds_audio(raw, b.as_ptr(), b.len()) };
            last_audio = Some(Instant::now());
        }
        if last_audio.is_some_and(|t| t.elapsed() >= Duration::from_millis(600)) {
            unsafe { ah_ds_audio_idle(raw) };
            last_audio = None;
        }
        let want = io.recording();
        if want != recording && (!want || Instant::now() >= permission_check) {
            match unsafe { ah_ds_record(raw, want) } {
                1 => recording = want,
                0 => permission_check = Instant::now() + Duration::from_millis(100),
                _ => return Err("DualSense microphone permission / 48 kHz".into()),
            }
        }
        match unsafe { ah_ds_poll(raw, report.as_mut_ptr()) } {
            1 => {
                last = Instant::now();
                if !io.send(Up::Input(report.to_vec())) {
                    break;
                }
            }
            0 if last.elapsed() < Duration::from_secs(3) => {}
            _ => return Err("DualSense disconnected".into()),
        }
        // CoreAudio can deliver several 4 ms blocks at once. Bound catch-up
        // so a busy microphone never starves HID or playback.
        if recording {
            for _ in 0..4 {
                if !unsafe { ah_ds_read(raw, pcm.as_mut_ptr(), pcm.len()) }
                    || !io.send(Up::Microphone(pcm.to_vec()))
                {
                    break;
                }
            }
        }
    }
    Ok(())
}
