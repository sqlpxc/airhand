use super::{Duration, InputEvent, Instant, Mode, Mouse, MouseButton, button_batch, input};
use MouseButton::{Left, Right};

fn position() -> InputEvent {
    InputEvent::MouseMove {
        stream: 0,
        x: 0.4,
        y: 0.6,
    }
}

#[test]
fn a_saved_game_preference_waits_for_a_live_press_and_cannot_rearm_itself() {
    let mut m = Mouse::new(super::MouseMode::Game);
    m.disarm(); // The connection is initialized without input focus.
    assert!(!m.capturing());
    assert!(!m.wants_lock(true, false, Some(Instant::now())));
    assert!(!m.wants_lock(false, false, None));
    m.activate();
    assert!(m.capturing());
    assert!(m.wants_lock(false, false, None));
    m.disarm();
    m.activate();
    assert!(!m.wants_lock(true, false, None));
    assert!(m.local_only());
    assert!(Mouse::new(super::MouseMode::Desktop).local_only());
}

#[test]
fn deliberate_game_pause_releases_held_buttons_once_and_requires_a_new_click() {
    let mut m = Mouse::new(super::MouseMode::Game);
    m.activate();
    m.buttons.edge(Right, true).unwrap();
    m.buttons.edge(Left, true).unwrap();
    let releases = m.pause();
    assert_eq!(releases.len(), 2);
    assert!(releases.contains(&input::button(Left, false)));
    assert!(releases.contains(&input::button(Right, false)));
    assert!(m.buttons.is_empty() && m.paused() && !m.capturing());
    assert_eq!(m.mode, Mode::GameOnClick);
    m.disarm(); // switching windows while paused must not lose the saved mode
    assert!(!m.wants_lock(true, false, Some(Instant::now())));
    assert!(m.resume());
    assert!(m.game() && !m.paused());
    assert!(m.wants_lock(false, false, None));
    assert!(!m.resume());
    // A late release and the up from the local resume click are both unowned.
    assert!(m.buttons.edge(Right, false).is_none());
    assert!(m.buttons.edge(Left, false).is_none());
    assert_eq!(m.buttons.edge(Left, true), Some(input::button(Left, true)));
}

#[test]
fn paused_auto_ignores_motion_but_restores_the_auto_policy_on_click() {
    let mut m = Mouse::default();
    m.activate();
    assert!(m.pause().is_empty());
    let now = Instant::now();
    for i in 0..10 {
        assert!(!m.wants_lock(true, false, Some(now + Duration::from_millis(80 * i))));
    }
    assert!(m.resume());
    assert_eq!(m.mode, Mode::Auto);
    assert!(!m.wants_lock(false, false, None));
    assert!(m.wants_lock(true, true, None));
    assert!(!m.wants_lock(false, true, None));
    let mut desktop = Mouse::new(super::MouseMode::Desktop);
    assert!(!desktop.resume());
    assert!(desktop.local_only());
}

#[test]
fn auto_is_default_but_neither_hover_nor_remote_hiding_grants_capture() {
    let mut m = Mouse::default();
    assert_eq!(m.mode, Mode::Auto);
    assert!(!m.capturing());
    let start = Instant::now();
    for ms in (0..=900).step_by(30) {
        assert!(!m.wants_lock(true, false, Some(start + Duration::from_millis(ms))));
    }
    m.activate();
    assert!(!m.wants_lock(true, false, None));
    // Windows can hide while typing. A short motion, a pause or a cursor
    // reappearance must not count toward a later first-person gesture.
    let at = |ms| Some(start + Duration::from_millis(ms));
    for ms in [0, 100, 200, 900, 1000, 1100] {
        assert!(!m.wants_lock(true, false, at(ms)));
    }
    assert!(!m.wants_lock(false, false, None));
    for ms in [1200, 1300, 1400] {
        assert!(!m.wants_lock(true, false, at(ms)));
    }
    assert!(m.wants_lock(true, false, at(1500)));
    m.disarm();
    assert_eq!(m.mode, Mode::Auto);
    assert!(!m.capturing());
    assert!(!m.wants_lock(true, false, at(1600)));
}

#[test]
fn wow_drag_raw_motion_and_visibility_flashes_never_manufacture_a_release() {
    // Trace from 8779ec5: the right press predates Raw Input registration.
    // Pure moves have zero button bits, including just before a real up.
    let mut m = Mouse::default();
    let right = m.buttons.edge(Right, true).unwrap();
    m.activate();
    assert!(!m.wants_lock(false, false, None));
    let mut sent = button_batch(Some(position()), right, false);
    assert!(m.wants_lock(true, false, None));
    for _ in 0..5 {
        let delta = InputEvent::MouseDelta { dx: 5, dy: 0 };
        assert!(m.buttons.accept(&delta));
        sent.push(delta);
        assert!(m.wants_lock(false, true, None));
        assert!(m.wants_lock(true, true, None));
    }
    for down in [true, false] {
        let edge = m.buttons.edge(Left, down).unwrap();
        sent.extend(button_batch(Some(position()), edge, true));
        assert!(m.buttons.edge(Left, down).is_none());
        assert!(m.wants_lock(false, true, None));
    }
    let up = m.buttons.edge(Right, false).unwrap();
    sent.extend(button_batch(Some(position()), up, true));
    assert!(m.buttons.is_empty());
    assert!(!m.wants_lock(false, true, None));
    assert_eq!(sent[0], position());
    assert!(
        !sent[1..]
            .iter()
            .any(|e| matches!(e, InputEvent::MouseMove { .. }))
    );
    sent.retain(|e| matches!(e, InputEvent::MouseButton { .. }));
    assert_eq!(
        sent,
        [
            input::button(Right, true),
            input::button(Left, true),
            input::button(Left, false),
            input::button(Right, false),
        ]
    );
}

#[test]
fn hidden_before_press_locks_immediately_and_last_up_waits_for_the_cursor() {
    let mut m = Mouse::default();
    let edge = m.buttons.edge(Right, true).unwrap();
    m.activate();
    let lock = m.wants_lock(true, false, None);
    assert!(lock);
    assert_eq!(
        button_batch(Some(position()), edge, lock),
        [input::button(Right, true)]
    );
    // A private X11 queue can receive the matching up instead of GPUI.
    assert!(m.buttons.accept(&input::button(Right, false)));
    assert!(m.buttons.edge(Right, false).is_none());
    assert!(m.wants_lock(true, true, None));
    assert!(!m.wants_lock(false, true, None));
}

#[test]
fn desktop_overrides_platform_drawing_and_game_cannot_rearm_on_focus() {
    let mut m = Mouse {
        mode: Mode::Desktop,
        ..Default::default()
    };
    m.activate();
    assert!(m.local_only());
    assert!(!m.wants_lock(true, false, None));
    assert!(!m.mode.draw_cursor(true, false));
    m.mode = Mode::Game;
    assert!(m.wants_lock(false, false, None));
    assert!(!m.mode.draw_cursor(false, false));
    assert!(m.mode.draw_cursor(false, true));
    m.disarm();
    assert!(!m.capturing());
    assert_eq!(m.mode, Mode::Desktop);
    assert!(!m.wants_lock(true, false, None));
    // Auto transitions never change the platform's video subscription.
    for platform in [true, false] {
        for captured in [true, false] {
            assert_eq!(Mode::Auto.draw_cursor(platform, captured), platform);
        }
    }
}

#[test]
fn capture_failure_stops_retrying_but_preserves_the_pending_up() {
    let mut m = Mouse::default();
    m.buttons.edge(Right, true).unwrap();
    m.activate();
    assert!(m.wants_lock(true, false, None));
    m.disarm();
    assert!(!m.wants_lock(true, false, Some(Instant::now())));
    let up = m.buttons.edge(Right, false).unwrap();
    assert_eq!(button_batch(None, up, false), [input::button(Right, false)]);
}
