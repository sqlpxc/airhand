//! Input guards for one foreground GPUI window. Losing focus drops both
//! guards. A session with gamepads enabled can acquire new ones on return.
mod gamepads;
pub use gamepads::Gamepads;

// Native focus can change before GPUI delivers its activation event. This
// suspends an existing gamepad grant; a device error instead requires retry.
#[derive(Debug)]
pub struct GamepadFocusLost;

impl std::fmt::Display for GamepadFocusLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("game window does not have focus")
    }
}
impl std::error::Error for GamepadFocusLost {}

#[cfg_attr(windows, path = "gaming/windows.rs")]
#[cfg_attr(target_os = "macos", path = "gaming/macos.rs")]
#[cfg_attr(target_os = "linux", path = "gaming/linux.rs")]
mod native;
pub use native::MouseLock;
#[cfg(windows)]
pub use native::pointer;
#[cfg(target_os = "linux")]
pub use native::{Display, wayland};

// Both Linux protocols deliver fractional counts. Carry the remainder rather
// than losing slow motion or rounding each packet up to a whole pixel.
#[cfg(any(target_os = "linux", test))]
#[derive(Default)]
struct Motion([f64; 2]);

#[cfg(any(target_os = "linux", test))]
impl Motion {
    fn add(&mut self, x: f64, y: f64) {
        self.0[0] += x;
        self.0[1] += y;
    }

    fn take(&mut self) -> Option<airhand_proto::session::InputEvent> {
        let [dx, dy] = self.0.map(|n| n.trunc() as i32);
        self.0 = self.0.map(f64::fract);
        (dx != 0 || dy != 0).then_some(airhand_proto::session::InputEvent::MouseDelta { dx, dy })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use airhand_proto::session::InputEvent;

    #[test]
    fn motion_accumulates_in_both_directions_without_a_zero_packet() {
        let mut m = Motion::default();
        m.add(0.25, -0.75);
        assert_eq!(m.take(), None);
        m.add(0.75, -1.5);
        assert_eq!(m.take(), Some(InputEvent::MouseDelta { dx: 1, dy: -2 }));
        m.add(0., -0.75);
        assert_eq!(m.take(), Some(InputEvent::MouseDelta { dx: 0, dy: -1 }));
        assert_eq!(m.take(), None);
    }
}
