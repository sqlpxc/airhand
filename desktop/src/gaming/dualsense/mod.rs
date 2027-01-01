//! Native wired DualSense. Each OS owns its HID and audio handles on this worker.
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos::Device;
#[cfg(windows)]
mod wasapi;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows::Device;

use airhand_link::controller::dualsense::Io;
use airhand_proto::session::DualSenseUp as Up;
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

pub fn run(io: &Io) -> Result<(), String> {
    pump(io).map_err(|e| format!("{e:#}"))
}

fn pump(io: &Io) -> anyhow::Result<()> {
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
            anyhow::bail!("DualSense busy");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let mut device = Device::open()?;
    if !io.active() {
        return Ok(());
    }
    if !io.send(Up::Open {
        calibration: device.feature(5, 41)?,
        pairing: device.feature(9, 20)?,
        firmware: device.feature(32, 64)?,
    }) {
        anyhow::bail!("USB/IP");
    }
    let mut recording = false;
    let mut permission_check = Instant::now();
    let mut report = [0; 64];
    let mut pcm = [0; 192 * 4];
    let mut last = Instant::now();
    let mut last_audio: Option<Instant> = None;
    while io.active() {
        for b in io.output.try_iter().take(32) {
            device.output(&b)?;
        }
        for b in io.playback.try_iter().take(32) {
            device.audio(&b);
            last_audio = Some(Instant::now());
        }
        if last_audio.is_some_and(|t| t.elapsed() >= Duration::from_millis(600)) {
            device.idle();
            last_audio = None;
        }
        let want = io.recording();
        if want != recording && (!want || Instant::now() >= permission_check) {
            if device.record(want)? {
                recording = want;
            } else {
                permission_check = Instant::now() + Duration::from_millis(100);
            }
        }
        match device.poll(&mut report)? {
            true => {
                last = Instant::now();
                if !io.send(Up::Input(report.to_vec())) {
                    break;
                }
            }
            false if last.elapsed() < Duration::from_secs(3) => {}
            _ => anyhow::bail!("DualSense disconnected"),
        }
        // Audio drivers can deliver several 4 ms blocks at once. Bound catch-up
        // so a busy microphone never starves HID or playback.
        if recording {
            for _ in 0..4 {
                if !device.read(&mut pcm)? || !io.send(Up::Microphone(pcm.to_vec())) {
                    break;
                }
            }
        }
    }
    Ok(())
}
