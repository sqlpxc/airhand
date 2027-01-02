//! The session and each popout own separate, focus-scoped capture leases.
//! Native backends decide what the OS can yield, not when to ask for it.
#[cfg(target_os = "linux")]
use super::linux::Lock;
#[cfg(target_os = "macos")]
use super::macos::Lock;
#[cfg(windows)]
use super::windows::Lock;
use super::{InputEvent, Keyboard};
use gpui_kit::{Context, Modifiers, Task, Window};
use std::time::{Duration, Instant};

const HOLD: Duration = Duration::from_millis(800);
const HINT: Duration = Duration::from_millis(300);

#[derive(Default)]
pub(super) enum ReleaseHold {
    #[default]
    Idle,
    // Don't re-arm after Ctrl+Alt+Shift+K just because K was released first.
    Blocked,
    Holding {
        start: Instant,
        timer: Option<Task<()>>,
    },
}

impl ReleaseHold {
    pub(super) fn update(&mut self, mods: Modifiers, other: bool, now: Instant) {
        if !(mods.control && mods.alt && mods.shift) {
            *self = Self::Idle;
        } else if other || mods.platform || mods.function {
            *self = Self::Blocked;
        } else if matches!(self, Self::Idle) {
            *self = Self::Holding {
                start: now,
                timer: None,
            };
        }
    }

    pub(super) fn due(&self, now: Instant) -> bool {
        matches!(self, Self::Holding { start, .. } if now.duration_since(*start) >= HOLD)
    }
}

#[derive(Default)]
pub(super) enum Forwarding {
    #[default]
    Ready,
    Active(Lock),
    // Neither a deliberate pause nor a failed installation should retry on every frame.
    Paused,
    Unavailable,
}

impl Keyboard {
    pub fn stop_lock(&mut self) {
        self.hold = ReleaseHold::Idle;
        self.forwarding = Forwarding::Ready;
    }

    pub fn pause_shortcuts(&mut self) -> Vec<InputEvent> {
        let events = self.release_chord();
        self.forwarding = Forwarding::Paused;
        events
    }

    fn release_chord(&mut self) -> Vec<InputEvent> {
        // ReleaseAll would also drop a held mouse button. Unwind just the
        // physical keys through the same swap and mapping state as key-down.
        let ignored = self.mods;
        let events = self.release_keys();
        self.ignored_mods = ignored;
        events
    }

    // A new mouse press can complete a game binding too. Motion and button
    // releases never interrupt the hold, even during an existing drag.
    pub fn interrupt_hold(&mut self) {
        if matches!(self.hold, ReleaseHold::Holding { .. }) {
            self.hold = ReleaseHold::Blocked;
        }
    }

    fn finish_hold(&mut self, mouse_captured: bool, now: Instant) -> Option<Vec<InputEvent>> {
        if !self.locked() && !mouse_captured {
            self.hold = ReleaseHold::Idle;
            return None;
        }
        if !self.hold.due(now) {
            return None;
        }
        Some(if self.locked() {
            self.pause_shortcuts()
        } else {
            // Mouse only: unwind the modifiers without changing the keyboard
            // policy (including an unavailable or previously paused lease).
            self.release_chord()
        })
    }

    /// Called after forwarding, including on timer wakes. Each wake rechecks
    /// the view's focus and permission and drains any queued native edges first.
    pub fn check_release<T: 'static>(
        &mut self,
        mouse_captured: bool,
        w: &Window,
        cx: &Context<T>,
        wake: fn(&mut T, &mut Window, &mut Context<T>),
    ) -> Option<Vec<InputEvent>> {
        if let Some(events) = self.finish_hold(mouse_captured, Instant::now()) {
            return Some(events);
        }
        if let ReleaseHold::Holding { start, timer } = &mut self.hold
            && timer.is_none()
        {
            let start = *start;
            *timer = Some(cx.spawn_in(w, async move |view, cx| {
                for delay in [HINT, HOLD] {
                    // Some platform timers round delays down to milliseconds.
                    while let Some(left) = delay.checked_sub(start.elapsed()) {
                        cx.background_executor()
                            .timer(left.max(Duration::from_millis(1)))
                            .await;
                    }
                    if delay == HINT && view.update_in(cx, |_, _, cx| cx.notify()).is_err() {
                        return;
                    }
                }
                let _ = view.update_in(cx, wake);
            }));
        }
        None
    }

    pub fn release_progress(&self) -> Option<f32> {
        let ReleaseHold::Holding { start, .. } = self.hold else {
            return None;
        };
        let elapsed = start.elapsed();
        (elapsed >= HINT).then(|| (elapsed.as_secs_f32() / HOLD.as_secs_f32()).min(1.))
    }

    pub fn resume_shortcuts(&mut self) -> bool {
        if self.shortcuts_paused() {
            self.stop_lock();
            return true;
        }
        false
    }

    pub fn shortcuts_paused(&self) -> bool {
        matches!(self.forwarding, Forwarding::Paused)
    }

    pub fn shortcuts_unavailable(&self) -> bool {
        matches!(self.forwarding, Forwarding::Unavailable)
    }

    pub fn shortcut_pending(&self) -> bool {
        #[cfg(target_os = "linux")]
        if let Forwarding::Active(lock) = &self.forwarding {
            return lock.pending();
        }
        false
    }

    pub fn lost_shortcuts(&mut self) {
        self.hold = ReleaseHold::Idle;
        // The native window can resign focus before GPUI reports the blur.
        // Retire that lease just like release() would. Only an actual failure
        // (including a compositor denial) should require a policy change.
        self.forwarding = match &self.forwarding {
            #[cfg(windows)]
            Forwarding::Active(lock) if !lock.failed() => Forwarding::Ready,
            #[cfg(target_os = "macos")]
            Forwarding::Active(_) => Forwarding::Ready,
            _ => Forwarding::Unavailable,
        };
    }

    pub fn ready_for_shortcuts(&self) -> bool {
        matches!(self.forwarding, Forwarding::Ready) && !self.pressed() && self.local.is_empty()
    }

    pub fn ensure_shortcuts<T: 'static>(
        &mut self,
        window: &Window,
        cx: &Context<T>,
        deliver: fn(&mut T, &mut Window, &mut Context<T>),
    ) {
        // Never take the second half of a chord used to focus this window.
        if self.ready_for_shortcuts() && !window.modifiers().modified() {
            self.acquire(window, cx, deliver);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{Keystroke, Modifiers};

    #[test]
    fn pause_survives_reset_until_refocus_or_click_and_does_not_split_a_chord() {
        let mut keyboard = Keyboard::default();
        assert!(keyboard.ready_for_shortcuts());
        assert!(keyboard.pause_shortcuts().is_empty());
        assert!(!keyboard.ready_for_shortcuts());
        assert!(!keyboard.locked());
        keyboard.release();
        assert!(!keyboard.ready_for_shortcuts());
        keyboard.resume_shortcuts();
        assert!(keyboard.ready_for_shortcuts());
        keyboard.modifiers(Modifiers::alt(), false);
        assert!(!keyboard.ready_for_shortcuts());
        keyboard.modifiers(Modifiers::none(), false);
        assert!(keyboard.ready_for_shortcuts());
        let key = Keystroke::parse("a").unwrap();
        keyboard.key(&key, true, false);
        assert!(!keyboard.ready_for_shortcuts());
        keyboard.release();
        assert!(keyboard.ready_for_shortcuts());
    }

    #[test]
    fn a_denied_request_needs_an_explicit_retry() {
        let mut keyboard = Keyboard {
            forwarding: Forwarding::Unavailable,
            ..Default::default()
        };
        keyboard.release();
        keyboard.resume_shortcuts();
        assert!(keyboard.shortcuts_unavailable());
        assert!(!keyboard.ready_for_shortcuts());
        keyboard.stop_lock();
        assert!(keyboard.ready_for_shortcuts());
    }

    #[test]
    fn only_a_continuous_isolated_trio_arms_and_repeats_do_not_restart_it() {
        let now = Instant::now();
        let pair = Modifiers::control() | Modifiers::alt();
        let trio = pair | Modifiers::shift();
        let mut hold = ReleaseHold::Idle;
        hold.update(pair, false, now);
        assert!(matches!(hold, ReleaseHold::Idle));
        hold.update(trio, false, now);
        hold.update(trio, false, now + HINT);
        assert!(!hold.due(now + Duration::from_millis(799)));
        assert!(hold.due(now + Duration::from_millis(800)));
        assert!(matches!(hold, ReleaseHold::Holding { start, .. } if start == now));
        for (mods, other) in [
            (trio, true),
            (trio | Modifiers::command(), false),
            (trio | Modifiers::function(), false),
        ] {
            hold.update(mods, other, now);
            hold.update(trio, false, now + HOLD);
            assert!(matches!(hold, ReleaseHold::Blocked));
            assert!(!hold.due(now + HOLD + HOLD));
            hold.update(pair, false, now + HOLD);
            hold.update(trio, false, now + HOLD);
            assert!(matches!(hold, ReleaseHold::Holding { start, .. } if start == now + HOLD));
        }
    }

    #[test]
    fn mouse_only_can_release_without_a_keyboard_hook_or_changing_its_policy() {
        use super::super::KeyOptions;
        let trio = Modifiers::control() | Modifiers::alt() | Modifiers::shift();
        for forwarding in [
            Forwarding::Ready,
            Forwarding::Unavailable,
            Forwarding::Paused,
        ] {
            let mut keyboard = Keyboard {
                forwarding,
                ..Default::default()
            };
            let policy = std::mem::discriminant(&keyboard.forwarding);
            assert_eq!(
                keyboard
                    .modifiers_changed(trio, KeyOptions::default())
                    .len(),
                3
            );
            let now = Instant::now();
            assert!(keyboard.finish_hold(true, now).is_none());
            let releases = keyboard.finish_hold(true, now + HOLD).unwrap();
            assert_eq!(releases.len(), 3);
            assert!(
                releases
                    .iter()
                    .all(|e| matches!(e, InputEvent::Key { down: false, .. }))
            );
            assert_eq!(std::mem::discriminant(&keyboard.forwarding), policy);
            assert!(!keyboard.pressed());
            assert!(keyboard.finish_hold(true, now + HOLD).is_none());
            assert!(
                keyboard
                    .modifiers_changed(Modifiers::alt(), KeyOptions::default())
                    .is_empty()
            );
        }
    }

    #[test]
    fn a_mouse_press_interrupts_the_trio_until_a_modifier_is_released() {
        let mut keyboard = Keyboard::default();
        let now = Instant::now();
        let mods = Modifiers::control() | Modifiers::alt() | Modifiers::shift();
        keyboard.hold.update(mods, false, now);
        keyboard.interrupt_hold();
        keyboard.hold.update(mods, false, now + HOLD);
        assert!(keyboard.finish_hold(true, now + HOLD + HOLD).is_none());
        keyboard
            .hold
            .update(Modifiers::alt(), false, now + HOLD + HOLD);
        assert!(matches!(keyboard.hold, ReleaseHold::Idle));
    }

    #[test]
    fn no_capture_or_a_fourth_key_cannot_release_a_later_mouse_lock() {
        use super::super::KeyOptions;
        let mods = Modifiers::control() | Modifiers::alt() | Modifiers::shift();
        let mut keyboard = Keyboard::default();
        let opts = KeyOptions::default();
        keyboard.modifiers_changed(mods, opts);
        let now = Instant::now();
        assert!(keyboard.finish_hold(false, now).is_none());
        assert!(keyboard.finish_hold(true, now + HOLD).is_none());
        keyboard.modifiers_changed(Modifiers::none(), opts);
        keyboard.modifiers_changed(mods, opts);
        let key = Keystroke::parse("ctrl-alt-shift-escape").unwrap();
        for down in [true, false] {
            assert!(keyboard.key_event(&key, down, false, opts).iter().any(|event|
                matches!(event, InputEvent::Key { code, down: pressed, .. } if code == "Escape" && *pressed == down)
            ));
        }
        assert!(keyboard.finish_hold(true, Instant::now() + HOLD).is_none());
        assert!(keyboard.pressed());
    }

    #[test]
    fn pause_unwinds_only_keyboard_and_does_not_replay_the_releasing_modifiers() {
        use super::super::{KeyOptions, edge};
        let mut keyboard = Keyboard::default();
        let pair = Modifiers::control() | Modifiers::shift();
        keyboard.modifiers_changed(pair | Modifiers::alt(), KeyOptions::default());
        assert_eq!(
            keyboard.pause_shortcuts(),
            [
                edge("ControlLeft", false),
                edge("AltLeft", false),
                edge("ShiftLeft", false),
            ]
        );
        for mods in [pair, Modifiers::shift(), Modifiers::none()] {
            assert!(
                keyboard
                    .modifiers_changed(mods, KeyOptions::default())
                    .is_empty()
            );
        }
        assert_eq!(
            keyboard.modifiers_changed(Modifiers::alt(), KeyOptions::default()),
            [edge("AltLeft", true)]
        );
    }
}
