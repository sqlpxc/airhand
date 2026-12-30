//! The session and each popout own separate, focus-scoped capture leases.
//! Native backends decide what the OS can yield, not when to ask for it.
use super::Keyboard;
#[cfg(target_os = "linux")]
use super::linux::Lock;
#[cfg(target_os = "macos")]
use super::macos::Lock;
#[cfg(windows)]
use super::windows::Lock;
use gpui_kit::{Context, Window};

#[derive(Default)]
pub(super) enum Forwarding {
    #[default]
    Ready,
    Active(Lock),
    // Neither Esc nor a failed installation should retry on every frame.
    Paused,
    Unavailable,
}

impl Keyboard {
    pub fn stop_lock(&mut self) {
        self.forwarding = Forwarding::Ready;
    }

    pub fn pause_shortcuts(&mut self) {
        self.forwarding = Forwarding::Paused;
    }

    pub fn resume_shortcuts(&mut self) {
        if self.shortcuts_paused() {
            self.stop_lock();
        }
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
    fn escape_stays_local_until_refocus_or_click_and_does_not_split_a_chord() {
        let mut keyboard = Keyboard::default();
        assert!(keyboard.ready_for_shortcuts());
        let escape = Keystroke::parse("escape").unwrap();
        keyboard.pause_shortcuts();
        keyboard.consume(&escape);
        assert!(keyboard.consumed(&escape, false));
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

    #[cfg(not(windows))]
    #[test]
    fn platform_keys_are_delivered_through_gpui() {
        let mut mods = Modifiers::command();
        super::super::filter_platform(&mut mods, true);
        assert!(mods.platform);
        assert!(!super::super::reserved(mods, Some("Space"), false));
        assert!(super::super::reserved(
            Modifiers::control() | Modifiers::alt(),
            Some("Delete"),
            false
        ));
    }
}
