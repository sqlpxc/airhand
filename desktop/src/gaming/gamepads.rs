//! Full XInput-shaped snapshots. The link refreshes held controls; only send
//! an initial snapshot, real changes and releases from the controller.
use airhand_proto::session::{InputEvent, MAX_GAMEPADS};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::Gamepads;
#[cfg(any(not(windows), test))]
mod foreground;
#[cfg(not(windows))]
pub use foreground::Gamepads;

const SLOTS: usize = MAX_GAMEPADS as usize;
type Sample = [Option<Pad>; SLOTS];

#[repr(C)]
#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
struct Pad {
    buttons: u16,
    left_trigger: u8,
    right_trigger: u8,
    left_x: i16,
    left_y: i16,
    right_x: i16,
    right_y: i16,
}

// Compare with the last transmitted sample, not the previous poll. Keep even
// small transitions to/from zero, matching the other Airhand controllers.
fn changed(a: Pad, b: Pad) -> bool {
    let moved = |x: i16, y: i16| x.abs_diff(y) >= 64 || (x == 0) != (y == 0);
    a.buttons != b.buttons
        || a.left_trigger != b.left_trigger
        || a.right_trigger != b.right_trigger
        || moved(a.left_x, b.left_x)
        || moved(a.left_y, b.left_y)
        || moved(a.right_x, b.right_x)
        || moved(a.right_y, b.right_y)
}

fn changes(sent: &mut Sample, sample: Sample, first: bool) -> Vec<InputEvent> {
    let mut events = Vec::new();
    for (i, (prev, next)) in sent.iter_mut().zip(sample).enumerate() {
        let pad = i as u8;
        let event = match (*prev, next) {
            // A resumed host may still have virtual devices in empty slots.
            (None, None) if !first => continue,
            (_, None) => InputEvent::GamepadRemoved { pad },
            (Some(a), Some(b)) if !changed(a, b) => continue,
            (_, Some(s)) => InputEvent::Gamepad {
                pad,
                buttons: s.buttons,
                left_trigger: s.left_trigger,
                right_trigger: s.right_trigger,
                left_x: s.left_x,
                left_y: s.left_y,
                right_x: s.right_x,
                right_y: s.right_y,
                xbox_one: None,
            },
        };
        events.push(event);
        *prev = next;
    }
    events
}

// Local disarm releases held controls without unplugging a virtual device
// from a running game. A physical disconnect instead sends GamepadRemoved.
fn neutralize(sent: &mut Sample) -> Vec<InputEvent> {
    let neutral = sent.map(|s| s.map(|_| Pad::default()));
    changes(sent, neutral, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use airhand_proto::session::gamepad_buttons;

    #[test]
    fn first_snapshot_syncs_empty_slots_and_disconnect_removes_only_one_pad() {
        let mut sent = [None; SLOTS];
        let mut sample = sent;
        let buttons = gamepad_buttons::A | gamepad_buttons::DPAD_UP;
        sample[2] = Some(Pad {
            buttons,
            left_trigger: 255,
            right_trigger: 42,
            left_x: i16::MIN,
            left_y: i16::MAX,
            right_x: -10,
            right_y: 15,
        });
        assert_eq!(
            changes(&mut sent, sample, true),
            [
                InputEvent::GamepadRemoved { pad: 0 },
                InputEvent::GamepadRemoved { pad: 1 },
                InputEvent::Gamepad {
                    pad: 2,
                    buttons,
                    left_trigger: 255,
                    right_trigger: 42,
                    left_x: i16::MIN,
                    left_y: i16::MAX,
                    right_x: -10,
                    right_y: 15,
                    xbox_one: None,
                },
                InputEvent::GamepadRemoved { pad: 3 },
            ]
        );
        assert!(changes(&mut sent, sample, false).is_empty());
        sample[2] = None;
        assert_eq!(
            changes(&mut sent, sample, false),
            [InputEvent::GamepadRemoved { pad: 2 }]
        );
        assert!(changes(&mut sent, sample, false).is_empty());
    }

    #[test]
    fn noise_accumulates_but_buttons_triggers_and_return_to_rest_are_immediate() {
        let mut sent = [None; SLOTS];
        let mut update = |state| {
            let mut sample = [None; SLOTS];
            sample[1] = Some(state);
            changes(&mut sent, sample, false)
        };
        let mut pad = Pad::default();
        let rest = update(pad);
        assert_eq!(rest.len(), 1);
        pad.right_y = 1;
        assert_eq!(update(pad).len(), 1);
        assert_eq!(update(Default::default()), rest);
        assert_eq!(update(pad).len(), 1);
        pad.right_y = 64;
        assert!(update(pad).is_empty());
        pad.right_y = 65;
        assert_eq!(update(pad).len(), 1);
        pad.right_y = i16::MIN;
        assert_eq!(update(pad).len(), 1);
        pad.right_y = i16::MAX;
        assert_eq!(update(pad).len(), 1);
        pad.buttons = gamepad_buttons::A;
        assert_eq!(update(pad).len(), 1);
        pad.right_trigger = 1;
        assert_eq!(update(pad).len(), 1);
        assert_eq!(update(Default::default()), rest);
    }
}
