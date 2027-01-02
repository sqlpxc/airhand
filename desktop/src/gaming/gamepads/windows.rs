//! XInput user indices are stable protocol slots. The link already refreshes
//! held pads, so only send an initial snapshot and subsequent changes.
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering::Relaxed};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::{Pad, SLOTS, Sample, changes, neutralize};
use crate::gaming::{GamepadFocusLost, native};
use airhand_proto::session::InputEvent;
use anyhow::{Result, ensure};
use windows::Win32::Foundation::{ERROR_SUCCESS, HWND};
use windows::Win32::UI::Input::XboxController::{
    XINPUT_GAMEPAD, XINPUT_STATE, XINPUT_VIBRATION, XInputGetState, XInputSetState,
};
use windows::Win32::UI::WindowsAndMessaging::{GUITHREADINFO, GetGUIThreadInfo};

const POLL: Duration = Duration::from_millis(4);
// Probing disconnected XInput indices can be expensive.
const RESCAN: Duration = Duration::from_millis(500);
impl From<XINPUT_GAMEPAD> for Pad {
    fn from(s: XINPUT_GAMEPAD) -> Self {
        Self {
            // The wire format assigns 0x0400 to Guide, but not 0x0800.
            buttons: s.wButtons.0 & !0x0800,
            left_trigger: s.bLeftTrigger,
            right_trigger: s.bRightTrigger,
            left_x: s.sThumbLX,
            left_y: s.sThumbLY,
            right_x: s.sThumbRX,
            right_y: s.sThumbRY,
        }
    }
}

pub struct Gamepads {
    control: Arc<Control>,
    worker: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct Control {
    stop: AtomicBool,
    // One replaceable pair of motor levels per pad, not a queue of effects.
    rumble: [AtomicU16; SLOTS],
}

impl Gamepads {
    pub fn start(
        parent: isize,
        send: impl Fn(Vec<InputEvent>) + Send + Sync + 'static,
    ) -> Result<Self> {
        ensure!(native::focused(HWND(parent as _)), GamepadFocusLost);
        let control = Arc::new(Control::default());
        let poll = control.clone();
        let worker = thread::Builder::new()
            .name("airhand-xinput".into())
            .spawn(move || poll.run(HWND(parent as _), send))?;
        Ok(Self {
            control,
            worker: Some(worker),
        })
    }

    pub fn finished(&self) -> bool {
        self.worker.as_ref().is_some_and(JoinHandle::is_finished)
    }

    pub fn rumble(&self, pad: u8, large: u8, small: u8) {
        if let Some(slot) = self.control.rumble.get(pad as usize) {
            slot.store(u16::from_be_bytes([large, small]), Relaxed);
        }
    }
}

impl Drop for Gamepads {
    fn drop(&mut self) {
        self.control.stop.store(true, Relaxed);
        if let Some(worker) = self.worker.take() {
            // Finish the neutral snapshot before the caller releases input or
            // hands these pads to another session. Polling never awaits UI work.
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}

impl Control {
    fn active(&self, hwnd: HWND) -> bool {
        // GetFocus would query the worker's own input queue. Thread 0 here
        // means the foreground GUI thread, without attaching input queues.
        let mut gui = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        !self.stop.load(Relaxed)
            && native::foreground(hwnd)
            && unsafe { GetGUIThreadInfo(0, &mut gui) }.is_ok()
            && gui.hwndActive == hwnd
            && gui.hwndFocus == hwnd
    }

    fn run(&self, hwnd: HWND, send: impl Fn(Vec<InputEvent>)) {
        let mut sent = [None; SLOTS];
        let mut motors = Motors::default();
        let mut first = true;
        let mut next_scan = Instant::now();
        while self.active(hwnd) {
            let now = Instant::now();
            let scan = now >= next_scan;
            if scan {
                next_scan = now + RESCAN;
            }
            let sample: Sample = std::array::from_fn(|i| {
                if !scan && sent[i].is_none() {
                    return None;
                }
                let mut state = XINPUT_STATE::default();
                if unsafe { XInputGetState(i as u32, &mut state) } != ERROR_SUCCESS.0 {
                    return None;
                }
                Some(state.Gamepad.into())
            });
            if !self.active(hwnd) {
                break;
            }
            for (i, request) in self.rumble.iter().enumerate() {
                let levels = if sample[i].is_none() || (!first && sent[i].is_none()) {
                    // Never replay an old controller's rumble on a new device.
                    request.store(0, Relaxed);
                    0
                } else {
                    request.load(Relaxed)
                };
                motors.set(i, levels);
            }
            // A motor update can block in a driver. Do not forward a packet
            // sampled before a focus change or while the view is closing.
            if !self.active(hwnd) {
                break;
            }
            let events = changes(&mut sent, sample, first);
            first = false;
            if !events.is_empty() {
                send(events);
            }
            thread::park_timeout(if sent.iter().any(Option::is_some) {
                POLL
            } else {
                RESCAN
            });
        }
        drop(motors);
        let release = neutralize(&mut sent);
        if !release.is_empty() {
            send(release);
        }
    }
}

fn vibration(levels: u16) -> XINPUT_VIBRATION {
    let [large, small] = levels.to_be_bytes();
    XINPUT_VIBRATION {
        wLeftMotorSpeed: u16::from(large) * 257,
        wRightMotorSpeed: u16::from(small) * 257,
    }
}

#[derive(Default)]
struct Motors([u16; SLOTS]);

impl Motors {
    fn set(&mut self, i: usize, levels: u16) {
        if self.0[i] != levels {
            self.0[i] = levels;
            unsafe { XInputSetState(i as u32, &vibration(levels)) };
        }
    }
}

impl Drop for Motors {
    fn drop(&mut self) {
        // Only touch devices this session actually requested to vibrate.
        for i in 0..SLOTS {
            self.set(i, 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use airhand_proto::session::{MAX_GAMEPADS, gamepad_buttons};
    use windows::Win32::UI::Input::XboxController::{XINPUT_GAMEPAD_A, XINPUT_GAMEPAD_DPAD_UP};

    #[test]
    fn preserves_xinput_layout() {
        let native = XINPUT_GAMEPAD {
            wButtons: XINPUT_GAMEPAD_A | XINPUT_GAMEPAD_DPAD_UP,
            bLeftTrigger: 255,
            bRightTrigger: 42,
            sThumbLX: i16::MIN,
            sThumbLY: i16::MAX,
            sThumbRX: -10,
            sThumbRY: 15,
        };
        assert_eq!(
            Pad::from(native),
            Pad {
                buttons: gamepad_buttons::A | gamepad_buttons::DPAD_UP,
                left_trigger: 255,
                right_trigger: 42,
                left_x: i16::MIN,
                left_y: i16::MAX,
                right_x: -10,
                right_y: 15,
            }
        );
    }

    #[test]
    fn rumble_uses_only_the_latest_pair_for_the_given_slot() {
        let pads = Gamepads {
            control: Arc::default(),
            worker: None,
        };
        let read = |i: usize| vibration(pads.control.rumble[i].load(Relaxed));
        pads.rumble(MAX_GAMEPADS, 255, 255);
        pads.rumble(1, 0, 100);
        pads.rumble(1, 255, 1);
        assert_eq!(read(0), XINPUT_VIBRATION::default());
        assert_eq!(
            read(1),
            XINPUT_VIBRATION {
                wLeftMotorSpeed: 65535,
                wRightMotorSpeed: 257
            }
        );
        pads.rumble(1, 0, 0);
        assert_eq!(read(1), XINPUT_VIBRATION::default());
    }
}
