use super::{Event, LocalInput, Target, VideoRect, fit};
use crate::input;
use airhand_proto::session::{DisplayInfo, InputEvent};
use gpui_kit::{DevicePixels, Keystroke, Modifiers, MouseButton, ScrollDelta, point, px, size};

fn display(index: u8) -> DisplayInfo {
    DisplayInfo {
        index,
        name: format!("screen-{index}"),
        x: 0,
        y: 0,
        width: 1600,
        height: 1200,
        primary: false,
    }
}

fn area() -> Option<VideoRect> {
    fit(
        size(px(1000.), px(600.)),
        0.,
        1.5,
        size(DevicePixels(1600), DevicePixels(1200)),
    )
}

#[test]
fn windowed_video_respects_caption_and_fullscreen_has_no_inset() {
    let frame = size(DevicePixels(1280), DevicePixels(720));
    let view = size(px(1280.), px(720.));
    let full = fit(view, 0., 1.5, frame).unwrap();
    assert_eq!(full.pixels(1.5), [0, 0, 1920, 1080]);
    let windowed = fit(
        size(px(1280.), px(720. + crate::ui::CAPTION)),
        crate::ui::CAPTION,
        1.5,
        frame,
    )
    .unwrap();
    assert_eq!(windowed.top, crate::ui::CAPTION);
    assert_eq!((windowed.width, windowed.height), (full.width, full.height));
    assert!(!windowed.contains(point(px(500.), px(24.))));
}

fn keys(swap: bool) -> input::KeyOptions<'static> {
    input::KeyOptions {
        bindings: &[],
        swap,
        caps_lock: None,
    }
}

fn no_drag(_: gpui_kit::Point<gpui_kit::Pixels>) -> Option<InputEvent> {
    panic!("unexpected sibling lookup")
}

#[test]
fn reopened_session_removed_display_and_reassigned_slots_reject_old_targets() {
    let target = Target {
        sid: 42,
        stream: 1,
        display: display(8),
    };
    let mut shown = [display(2), display(8)];
    assert!(target.matches(Some(42), &shown));
    shown[1].x -= 1600;
    assert!(target.matches(Some(42), &shown));
    assert!(!target.matches(None, &shown));
    assert!(!target.matches(Some(41), &shown));
    assert!(!target.matches(Some(42), &shown[..1]));
    shown.swap(0, 1);
    assert!(!target.matches(Some(42), &shown));
    shown[1] = display(8);
    shown[1].name.push_str("-new");
    assert!(!target.matches(Some(42), &shown));
    shown[1] = display(8);
    shown[1].width += 1;
    assert!(!target.matches(Some(42), &shown));
}

#[test]
fn clicks_and_wheel_use_the_drawn_stream_and_not_the_toolbar_or_letterbox() {
    let rect = area();
    assert_eq!(rect.unwrap().pixels(1.5), [150, 0, 1200, 900]);
    let mut input = LocalInput::default();
    input.exclusion = Some(VideoRect {
        left: 200.,
        top: 12.,
        width: 600.,
        height: 52.,
    });
    let mut send = |event| input.events(event, true, rect, 1, keys(false), |_| None);
    let at = point(px(300.), px(300.));
    let position = InputEvent::MouseMove {
        stream: 1,
        x: 0.25,
        y: 0.5,
    };
    let wheel = ScrollDelta::Lines(point(0., -3.));
    let left = MouseButton::Left;
    for outside in [
        point(px(300.), px(13.)),
        point(px(99.), px(10.)),
        point(px(900.), px(10.)),
        point(px(300.), px(600.)),
    ] {
        assert!(send(Event::Move(outside)).is_empty());
        assert!(send(Event::Down(outside, left)).is_empty());
        assert!(send(Event::Scroll(outside, wheel)).is_empty());
        assert!(send(Event::Up(at, left)).is_empty());
    }
    assert_eq!(send(Event::Move(at)), std::slice::from_ref(&position));
    assert_eq!(
        send(Event::Scroll(at, wheel)),
        [position.clone(), input::wheel(wheel)]
    );
    assert_eq!(
        send(Event::Down(at, left)),
        [position, input::button(left, true)]
    );
    assert_eq!(
        send(Event::Up(point(px(0.), px(0.)), left)),
        [input::button(left, false)]
    );
    assert!(send(Event::Up(at, left)).is_empty());
    assert!(input.release().is_empty());
}

#[test]
fn drag_keeps_the_original_press_and_resolves_the_actual_drop_even_without_a_move() {
    let mut input = LocalInput::default();
    let start = point(px(500.), px(300.));
    let outside = point(px(-500.), px(300.));
    let left = MouseButton::Left;
    let here = InputEvent::MouseMove {
        stream: 1,
        x: 0.5,
        y: 0.5,
    };
    let there = InputEvent::MouseMove {
        stream: 0,
        x: 0.5,
        y: 0.5,
    };
    for moved in [true, false] {
        let mut send = |event| {
            input.events(event, true, area(), 1, keys(false), |point| {
                assert_eq!(point, outside);
                Some(there.clone())
            })
        };
        assert_eq!(
            send(Event::Down(start, left)),
            [here.clone(), input::button(left, true)]
        );
        if moved {
            assert_eq!(send(Event::Move(outside)), std::slice::from_ref(&there));
            assert_eq!(send(Event::Move(start)), std::slice::from_ref(&here));
        }
        assert_eq!(
            send(Event::Up(outside, left)),
            [there.clone(), input::button(left, false)]
        );
        assert!(input.release().is_empty());
    }
}

#[test]
fn only_a_forwarded_drag_consults_siblings_and_focus_loss_forgets_it() {
    let mut input = LocalInput::default();
    let start = point(px(500.), px(300.));
    let outside = point(px(1600.), px(300.));
    let left = MouseButton::Left;
    for event in [
        Event::Move(outside),
        Event::Down(outside, left),
        Event::Up(outside, left),
        Event::Scroll(outside, ScrollDelta::Lines(point(0., -1.))),
        Event::Down(start, left),
        Event::Move(start),
    ] {
        input.events(event, true, area(), 1, keys(false), no_drag);
    }
    assert_eq!(input.release(), [InputEvent::ReleaseAll]);
    for event in [Event::Move(outside), Event::Up(outside, left)] {
        assert!(
            input
                .events(event, true, area(), 1, keys(false), no_drag)
                .is_empty()
        );
    }
}

#[test]
fn neither_view_only_nor_an_undrawn_frame_can_start_an_interaction() {
    let mut input = LocalInput::default();
    let key = Keystroke::parse("ctrl-a").unwrap();
    let at = point(px(300.), px(200.));
    for (allowed, rect) in [(false, area()), (true, None)] {
        for event in [
            Event::KeyDown(&key, false),
            Event::Modifiers(key.modifiers),
            Event::Down(at, MouseButton::Right),
            Event::Move(at),
            Event::Scroll(at, ScrollDelta::Lines(point(0., 3.))),
        ] {
            assert!(
                input
                    .events(event, allowed, rect, 0, keys(false), no_drag)
                    .is_empty()
            );
        }
        assert!(input.release().is_empty());
    }
    for stale in [
        Event::KeyDown(&key, true),
        Event::KeyUp(&key),
        Event::Up(at, MouseButton::Right),
    ] {
        assert!(
            input
                .events(stale, true, area(), 0, keys(false), no_drag)
                .is_empty()
        );
    }
}

#[test]
fn focus_loss_releases_once_but_revocation_only_forgets_local_state() {
    let key = Keystroke::parse("ctrl-a").unwrap();
    let at = point(px(300.), px(200.));
    let button = MouseButton::Left;
    for revoked in [false, true] {
        let mut local = LocalInput::default();
        for event in [
            Event::KeyDown(&key, false),
            Event::KeyDown(&key, true),
            Event::Down(at, button),
        ] {
            assert!(
                !local
                    .events(event, true, area(), 1, keys(true), no_drag)
                    .is_empty()
            );
        }
        if revoked {
            assert!(
                local
                    .events(Event::Move(at), false, area(), 1, keys(true), no_drag)
                    .is_empty()
            );
        } else {
            assert_eq!(local.release(), [InputEvent::ReleaseAll]);
        }
        assert!(local.release().is_empty());
        for stale in [
            Event::Up(at, button),
            Event::KeyUp(&key),
            Event::KeyDown(&key, true),
        ] {
            assert!(
                local
                    .events(stale, true, area(), 1, keys(true), no_drag)
                    .is_empty()
            );
        }
    }
}

#[test]
fn a_paused_display_consumes_only_the_first_in_picture_click() {
    let mut local = LocalInput::default();
    assert!(local.keyboard.pause_shortcuts().is_empty());
    let at = point(px(300.), px(200.));
    let outside = point(px(0.), px(0.));
    let left = MouseButton::Left;
    for event in [Event::Down(outside, left), Event::Up(outside, left)] {
        assert!(
            local
                .events(event, true, area(), 0, keys(false), no_drag)
                .is_empty()
        );
    }
    assert!(local.keyboard.shortcuts_paused());
    for event in [Event::Down(at, left), Event::Up(at, left)] {
        assert!(
            local
                .events(event, true, area(), 0, keys(false), no_drag)
                .is_empty()
        );
    }
    assert!(local.keyboard.ready_for_shortcuts());
    assert!(!local.dragging());
    for event in [Event::Down(at, left), Event::Up(at, left)] {
        assert!(
            !local
                .events(event, true, area(), 0, keys(false), no_drag)
                .is_empty()
        );
    }
}

#[test]
fn pausing_keyboard_capture_does_not_end_a_drag() {
    let mut local = LocalInput::default();
    let at = point(px(300.), px(200.));
    let button = MouseButton::Left;
    for event in [
        Event::Down(at, button),
        Event::Modifiers(Modifiers::control() | Modifiers::shift() | Modifiers::alt()),
    ] {
        assert!(
            !local
                .events(event, true, area(), 0, keys(false), no_drag)
                .is_empty()
        );
    }
    let released = local.keyboard.pause_shortcuts();
    assert_eq!(released.len(), 3);
    assert!(
        released
            .iter()
            .all(|e| matches!(e, InputEvent::Key { down: false, .. }))
    );
    assert!(local.dragging());
    assert!(
        !local
            .events(Event::Up(at, button), true, area(), 0, keys(false), no_drag)
            .is_empty()
    );
    assert!(!local.dragging());
}

#[test]
fn only_outstanding_local_presses_need_a_session_wide_release() {
    let mut local = LocalInput::default();
    let key = Keystroke::parse("a").unwrap();
    for event in [
        Event::Modifiers(Modifiers::shift()),
        Event::KeyDown(&key, false),
        Event::Down(point(px(300.), px(200.)), MouseButton::Middle),
    ] {
        assert!(
            !local
                .events(event, true, area(), 0, keys(false), no_drag)
                .is_empty()
        );
        assert_eq!(local.release(), [InputEvent::ReleaseAll]);
        assert!(local.release().is_empty());
    }
    for event in [
        Event::KeyDown(&key, false),
        Event::KeyDown(&key, true),
        Event::KeyUp(&key),
        Event::Modifiers(Modifiers::control()),
        Event::Modifiers(Modifiers::none()),
    ] {
        assert!(
            !local
                .events(event, true, area(), 0, keys(false), no_drag)
                .is_empty()
        );
    }
    assert!(local.release().is_empty());
}

#[test]
fn popout_caps_is_per_window_and_cannot_send_without_a_live_target() {
    let mut local = LocalInput::default();
    let options = input::KeyOptions {
        bindings: &[],
        swap: false,
        caps_lock: Some(true),
    };
    let key = Keystroke::parse("a").unwrap();
    let marked = |code: &str, down| InputEvent::Key {
        code: code.into(),
        down,
        caps_lock: Some(true),
    };
    local.keyboard.prime_caps(Some(false));
    let toggle = Event::Modifiers(Modifiers::none());
    assert_eq!(
        local.events(toggle, true, area(), 0, options, no_drag),
        [marked("CapsLock", true), marked("CapsLock", false)]
    );
    assert!(local.release().is_empty());
    assert_eq!(
        local.events(
            Event::KeyDown(&key, false),
            true,
            area(),
            0,
            options,
            no_drag
        ),
        [marked("KeyA", true)]
    );
    assert!(
        local
            .events(Event::KeyUp(&key), false, area(), 0, options, no_drag)
            .is_empty()
    );
    assert!(
        local
            .events(
                Event::KeyDown(&key, true),
                true,
                area(),
                0,
                options,
                no_drag
            )
            .is_empty()
    );
    assert!(local.release().is_empty());
}
