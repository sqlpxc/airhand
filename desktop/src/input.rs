//! Translate GPUI input to the physical key codes and wheel units used by Airhand.
use airhand_proto::session::{InputEvent, MouseButton};
use gpui_kit::{
    KeyBinding, Keystroke, Modifiers, MouseButton as GpuiButton, NavigationDirection, NoAction,
    ScrollDelta,
};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
pub(crate) mod macos;
pub mod mapping;
mod shortcuts;
#[cfg(windows)]
mod windows;

pub(crate) const KEY_CONTEXT: &str = "RemoteInput";

// GPUI resolves actions before even capture_key_down. Only the focused picture,
// live terminal or shortcut recorder needs the original key (including repeat)
// instead of Root's focus/copy actions and the component menu and inspector.
pub(crate) fn bindings() -> impl Iterator<Item = KeyBinding> {
    let (copy, inspector) = if cfg!(target_os = "macos") {
        ("cmd-c", "cmd-alt-i")
    } else {
        ("ctrl-c", "ctrl-shift-i")
    };
    ["tab", "shift-tab", copy, "shift-f10", inspector]
        .into_iter()
        .map(|key| KeyBinding::new(key, NoAction, Some(KEY_CONTEXT)))
}

#[derive(Clone, Copy, Default)]
pub struct KeyOptions<'a> {
    pub swap: bool,
    pub caps_lock: Option<bool>,
    pub bindings: &'a [mapping::Binding],
}

#[derive(Default)]
pub struct Keyboard {
    mods: Modifiers,
    inferred_shift: bool,
    swap_for_chord: bool,
    translation: mapping::Translator,
    // When we needed key_char, remember the name in case key-up omits it.
    held: Vec<(&'static str, Option<String>)>,
    local: Vec<&'static str>,
    caps_lock: Option<bool>,
    // A terminal has no protocol key-up. Only repeat a press that actually
    // wrote to the PTY, not a local action whose shortcut has since changed.
    terminal_press: Option<(String, Modifiers)>,
    forwarding: shortcuts::Forwarding,
    #[cfg(target_os = "linux")]
    shortcut_display: linux::Display,
}

impl Keyboard {
    pub fn locked(&self) -> bool {
        matches!(self.forwarding, shortcuts::Forwarding::Active(_))
    }

    pub fn pressed(&self) -> bool {
        self.mods.modified() || !self.held.is_empty()
    }

    pub fn fullscreen_shortcut(&self, key: &Keystroke, repeat: bool) -> bool {
        !repeat
            && !key.modifiers.modified()
            && key.key.eq_ignore_ascii_case("f11")
            // Releasing Ctrl before F11 can produce a bare, unflagged repeat.
            // The remote press owns the key until its physical release.
            && !self.held.iter().any(|(code, _)| *code == "F11")
    }

    // X11 can report repeated downs without is_held. Remember local actions
    // until their matching physical up, even if the action changed modes.
    pub fn consume(&mut self, key: &Keystroke) {
        // Command shortcuts may never report an up. macOS supplies is_held.
        if cfg!(target_os = "macos") && key.modifiers.platform {
            return;
        }
        if let Some((code, _)) = physical(&key.key)
            && !self.local.contains(&code)
        {
            self.local.push(code);
        }
    }

    pub fn consumed(&mut self, key: &Keystroke, down: bool) -> bool {
        if self.local.is_empty() {
            return false;
        }
        if let Some((code, _)) = physical(&key.key)
            && let Some(i) = self.local.iter().position(|&local| local == code)
        {
            if !down {
                self.local.swap_remove(i);
            }
            return true;
        }
        false
    }

    pub fn terminal_key(&mut self, key: &Keystroke, down: bool, repeat: bool) -> bool {
        if repeat {
            return self
                .terminal_press
                .as_ref()
                .is_some_and(|(name, mods)| name == &key.key && *mods == key.modifiers);
        }
        if down
            || self
                .terminal_press
                .as_ref()
                .is_some_and(|(k, _)| *k == key.key)
        {
            self.terminal_press = None;
        }
        down
    }

    pub fn terminal_sent(&mut self, key: &Keystroke) {
        self.terminal_press = Some((key.key.clone(), key.modifiers));
    }

    // GPUI on Windows and macOS reports CapsLock as a modifier transition,
    // not a key. Establish a baseline without sending anything on focus.
    pub fn prime_caps(&mut self, on: Option<bool>) {
        if self.caps_lock.is_none() {
            self.caps_lock = on;
        }
    }

    pub fn key_event(
        &mut self,
        key: &Keystroke,
        down: bool,
        repeat: bool,
        options: KeyOptions,
    ) -> Vec<InputEvent> {
        let mut events = self.raw_shortcuts(options);
        if down && (repeat || self.locked()) {
            let mapped = physical(&key.key).or_else(|| fallback(key)).map(|k| k.0);
            // A repeat after a local action, focus change or reset must not
            // create a press. Match physical keys in case Shift changed.
            if repeat && !self.held.iter().any(|(code, _)| Some(*code) == mapped) {
                return self.translate(events, options);
            }
            // While locked, Win itself stays local. Don't reconstruct a
            // secure chord through GPUI or the Ctrl/Win swap.
            if self.locked() && reserved(key.modifiers, mapped, options.swap) {
                return self.translate(events, options);
            }
        }
        let mut keys = self.key(key, down, options.swap);
        if !keys.is_empty() {
            self.caps_lock = options.caps_lock;
            annotate_caps(&mut keys, options.caps_lock);
            events.extend(keys);
        }
        self.translate(events, options)
    }

    pub fn modifiers_changed(
        &mut self,
        mut mods: Modifiers,
        options: KeyOptions,
    ) -> Vec<InputEvent> {
        let mut events = self.raw_shortcuts(options);
        filter_platform(&mut mods, self.locked());
        // On Linux the compositor can consume Super+Left but still send
        // GPUI both edges of Super. Forwarding that orphan tap opens the
        // remote Start menu. Outside a confirmed grab, wait for an actual
        // key event (which carries its own modifiers) before pressing it.
        #[cfg(target_os = "linux")]
        if !self.mods.platform && (!self.locked() || self.shortcut_pending()) {
            mods.platform = false;
        }
        events.extend(self.modifiers(mods, options.swap));
        if let (Some(old), Some(on)) = (self.caps_lock, options.caps_lock)
            && old != on
            && !self.held.iter().any(|(code, _)| *code == "CapsLock")
        {
            // Modifier-only notifications lack physical edges. Windows uses
            // the state on key-up, not the possibly pre-toggle value on down.
            events.extend([edge("CapsLock", true), edge("CapsLock", false)]);
        }
        self.caps_lock = options.caps_lock;
        annotate_caps(&mut events, options.caps_lock);
        self.translate(events, options)
    }

    fn translate(&mut self, events: Vec<InputEvent>, options: KeyOptions) -> Vec<InputEvent> {
        self.translation
            .translate(events, options, self.swap_for_chord)
    }

    pub fn shortcuts(&mut self, options: KeyOptions) -> Vec<InputEvent> {
        let events = self.raw_shortcuts(options);
        self.translate(events, options)
    }

    fn raw_shortcuts(&mut self, options: KeyOptions) -> Vec<InputEvent> {
        #[cfg(windows)]
        if let shortcuts::Forwarding::Active(lock) = &self.forwarding {
            let mut events = Vec::new();
            // Flush before ordinary GPUI events too: a quick Alt-up must
            // follow the intercepted Tab even if the wake hasn't run yet.
            for shortcut in lock.take() {
                events.extend(self.shortcut(shortcut.code, shortcut.mods, options));
            }
            return events;
        }
        #[cfg(not(windows))]
        let _ = options;
        Vec::new()
    }

    #[cfg(any(windows, test))]
    fn shortcut(&mut self, code: &str, mods: Modifiers, options: KeyOptions) -> Vec<InputEvent> {
        if self.held.iter().any(|(held, _)| *held == code) {
            return Vec::new();
        }
        let before = self.mods;
        let mut events = self.modifiers(mods, options.swap);
        events.extend([edge(code, true), edge(code, false)]);
        events.extend(self.modifiers(before, options.swap));
        annotate_caps(&mut events, options.caps_lock);
        events
    }

    fn key(&mut self, key: &Keystroke, down: bool, swap: bool) -> Vec<InputEvent> {
        let mut mods = key.modifiers;
        filter_platform(&mut mods, self.locked());
        let modifier = match key.key.as_str() {
            "control" | "ctrl" => Some(&mut mods.control),
            "alt" | "option" => Some(&mut mods.alt),
            "shift" => Some(&mut mods.shift),
            "platform" | "cmd" | "win" | "super" | "meta" => Some(&mut mods.platform),
            "function" | "fn" => Some(&mut mods.function),
            _ => None,
        };
        if let Some(flag) = modifier {
            *flag = down;
            return self.modifiers(if down { mods } else { mods & self.mods }, swap);
        }

        let direct = physical(&key.key);
        let mapped = direct.or_else(|| fallback(key));
        // Windows GPUI folds Shift into punctuation (e.g. "!", shift=false).
        let folded = !mods.shift && mapped.is_some_and(|(_, shifted)| shifted);
        if !down {
            let Some(index) = self.held.iter().position(|(code, fallback)| match mapped {
                Some((mapped, _)) => mapped == *code,
                None => fallback.as_ref() == Some(&key.key),
            }) else {
                // A late key-up after losing focus must not restore old modifiers.
                return Vec::new();
            };
            let (code, _) = self.held.remove(index);
            let mut events = vec![edge(code, false)];
            // Only a real Shift press should outlive the symbol.
            mods.shift |= folded && !self.inferred_shift;
            events.extend(self.modifiers(mods & self.mods, swap));
            return events;
        }

        let Some((code, _)) = mapped else {
            return Vec::new();
        };
        let inferred = folded && (!self.mods.shift || self.inferred_shift);
        mods.shift |= folded;
        let mut events = self.modifiers(mods, swap);
        self.inferred_shift = inferred;
        // Forward auto-repeat, but only expect one release.
        if !self.held.iter().any(|&(held, _)| held == code) {
            self.held
                .push((code, direct.is_none().then(|| key.key.clone())));
        }
        events.push(edge(code, true));
        events
    }

    fn modifiers(&mut self, mods: Modifiers, swap: bool) -> Vec<InputEvent> {
        self.inferred_shift = false;
        if !self.mods.modified() && self.held.is_empty() {
            self.swap_for_chord = swap;
        }
        let mut events = Vec::new();
        // macOS may swallow the key-up of a Command shortcut.
        if cfg!(target_os = "macos") && self.mods.platform && !mods.platform {
            for (code, _) in self.held.drain(..) {
                events.push(edge(code, false));
            }
        }

        // GPUI reports both sides of each modifier as a single flag.
        let (control, platform) = if self.swap_for_chord {
            ("MetaLeft", "ControlLeft")
        } else {
            ("ControlLeft", "MetaLeft")
        };
        let changes = [
            (control, self.mods.control, mods.control),
            ("AltLeft", self.mods.alt, mods.alt),
            ("ShiftLeft", self.mods.shift, mods.shift),
            (platform, self.mods.platform, mods.platform),
            ("Fn", self.mods.function, mods.function),
        ];
        // Release first so replacing one modifier with another never creates a chord.
        for down in [false, true] {
            for (code, before, after) in changes {
                if before != after && after == down {
                    events.push(edge(code, down));
                }
            }
        }
        self.mods = mods;
        events
    }

    pub fn release(&mut self) -> Vec<InputEvent> {
        // A display change also releases held keys. It is not a click or a
        // focus change and must not undo the user's Esc pause.
        *self = Self {
            #[cfg(target_os = "linux")]
            shortcut_display: std::mem::take(&mut self.shortcut_display),
            forwarding: match std::mem::take(&mut self.forwarding) {
                s @ (shortcuts::Forwarding::Paused | shortcuts::Forwarding::Unavailable) => s,
                _ => shortcuts::Forwarding::Ready,
            },
            ..Self::default()
        };
        vec![InputEvent::ReleaseAll]
    }
}

// Only the Windows allowlist synthesizes taps out-of-band. Other backends
// let GPUI deliver the complete chord, including Command or Super.
fn filter_platform(mods: &mut Modifiers, locked: bool) {
    if cfg!(windows) && locked {
        mods.platform = false;
    }
}

fn reserved(mods: Modifiers, code: Option<&str>, swap: bool) -> bool {
    mods.platform && (cfg!(windows) || code == Some("KeyL"))
        || (mods.control || swap && mods.platform) && mods.alt && code == Some("Delete")
        || mods.control && mods.platform && code == Some("KeyQ")
        || swap && mods.control && code == Some("KeyL")
}

fn fallback(key: &Keystroke) -> Option<(&'static str, bool)> {
    key.key_char
        .as_deref()
        .filter(|s| s.len() == 1)
        .and_then(physical)
}

fn annotate_caps(events: &mut [InputEvent], on: Option<bool>) {
    for event in events {
        if let InputEvent::Key {
            code,
            down,
            caps_lock,
        } = event
            && (*down || code == "CapsLock")
        {
            *caps_lock = on;
        }
    }
}

fn edge(code: &str, down: bool) -> InputEvent {
    InputEvent::Key {
        code: code.into(),
        down,
        caps_lock: None,
    }
}

// Keystroke exposes key labels rather than scan codes. Prefer its key over
// produced text and use US positions for symbols. Never infer Shift from case.
fn physical(name: &str) -> Option<(&'static str, bool)> {
    const LETTERS: [&str; 26] = [
        "KeyA", "KeyB", "KeyC", "KeyD", "KeyE", "KeyF", "KeyG", "KeyH", "KeyI", "KeyJ", "KeyK",
        "KeyL", "KeyM", "KeyN", "KeyO", "KeyP", "KeyQ", "KeyR", "KeyS", "KeyT", "KeyU", "KeyV",
        "KeyW", "KeyX", "KeyY", "KeyZ",
    ];
    const SYMBOLS: &[(&str, &str, &str)] = &[
        ("1", "!", "Digit1"),
        ("2", "@", "Digit2"),
        ("3", "#", "Digit3"),
        ("4", "$", "Digit4"),
        ("5", "%", "Digit5"),
        ("6", "^", "Digit6"),
        ("7", "&", "Digit7"),
        ("8", "*", "Digit8"),
        ("9", "(", "Digit9"),
        ("0", ")", "Digit0"),
        ("`", "~", "Backquote"),
        ("-", "_", "Minus"),
        ("=", "+", "Equal"),
        ("[", "{", "BracketLeft"),
        ("]", "}", "BracketRight"),
        ("\\", "|", "Backslash"),
        (";", ":", "Semicolon"),
        ("'", "\"", "Quote"),
        (",", "<", "Comma"),
        (".", ">", "Period"),
        ("/", "?", "Slash"),
    ];
    #[rustfmt::skip]
    const NAMED: &[&str] = &[
        "Enter", "Escape", "Backspace", "Tab", "Space", "Delete", "Insert", "ContextMenu",
        "Home", "End", "PageUp", "PageDown", "ArrowLeft", "ArrowRight", "ArrowUp", "ArrowDown",
        "CapsLock", "NumLock", "ScrollLock", "PrintScreen", "Pause",
        "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12",
        "F13", "F14", "F15", "F16", "F17", "F18", "F19", "F20", "F21", "F22", "F23", "F24",
        "Numpad0", "Numpad1", "Numpad2", "Numpad3", "Numpad4",
        "Numpad5", "Numpad6", "Numpad7", "Numpad8", "Numpad9",
        "NumpadAdd", "NumpadSubtract", "NumpadMultiply",
        "NumpadDivide", "NumpadDecimal", "NumpadEnter", "NumpadEqual", "NumpadComma",
    ];
    if let [c] = name.as_bytes() {
        if c.is_ascii_alphabetic() {
            return Some((LETTERS[(c.to_ascii_lowercase() - b'a') as usize], false));
        }
        for &(plain, shifted, code) in SYMBOLS {
            if name == plain || name == shifted {
                return Some((code, name == shifted));
            }
        }
    }
    let code = match name {
        " " => "Space",
        "\t" => "Tab",
        "\r" | "\n" | "return" => "Enter",
        "esc" => "Escape",
        "caps_lock" | "caps-lock" => "CapsLock",
        "left" => "ArrowLeft",
        "right" => "ArrowRight",
        "up" => "ArrowUp",
        "down" => "ArrowDown",
        "menu" => "ContextMenu",
        "back" | "browserback" => "BrowserBack",
        "forward" | "browserforward" => "BrowserForward",
        _ if let Some(&(_, _, code)) = SYMBOLS
            .iter()
            .find(|(_, _, code)| code.eq_ignore_ascii_case(name)) =>
        {
            code
        }
        _ => *NAMED.iter().find(|code| code.eq_ignore_ascii_case(name))?,
    };
    Some((code, false))
}

pub fn wheel(delta: ScrollDelta) -> InputEvent {
    // GPUI's positive axes point left/up; the protocol's point right/up.
    // A Windows notch is normally three lines, or 120 protocol units.
    let (x, y, unit) = match delta {
        ScrollDelta::Lines(p) => (p.x, p.y, 40.0),
        ScrollDelta::Pixels(p) => (p.x.as_f32(), p.y.as_f32(), 1.2),
        // With "one screen at a time" Windows reports one page per notch.
        // The remote machine applies its own scrolling preference.
        #[cfg(windows)]
        ScrollDelta::Pages(p) => (p.x, p.y, 120.0),
    };
    let ticks = |d: f32| (d * unit).round().clamp(-32000.0, 32000.0) as i16;
    InputEvent::Wheel {
        dx: ticks(-x),
        dy: ticks(y),
    }
}

pub fn button(button: GpuiButton, down: bool) -> InputEvent {
    let button = match button {
        GpuiButton::Left => MouseButton::Left,
        GpuiButton::Middle => MouseButton::Middle,
        GpuiButton::Right => MouseButton::Right,
        GpuiButton::Navigate(NavigationDirection::Back) => MouseButton::Back,
        GpuiButton::Navigate(NavigationDirection::Forward) => MouseButton::Forward,
    };
    InputEvent::MouseButton { button, down }
}

/// Track only forwarded button edges. Raw motion has no reliable snapshot
/// of the buttons already down when pointer capture started (notably Windows).
#[derive(Default)]
pub struct MouseButtons(u8);

impl MouseButtons {
    pub fn is_empty(&self) -> bool {
        self.0 == 0
    }

    pub fn edge(&mut self, key: GpuiButton, down: bool) -> Option<InputEvent> {
        let event = button(key, down);
        self.accept(&event).then_some(event)
    }

    // X11 can deliver a press through GPUI and its release through the
    // independent grab. Both must update exactly the same set.
    pub fn accept(&mut self, event: &InputEvent) -> bool {
        let InputEvent::MouseButton { button, down } = event else {
            return true;
        };
        if !button.is_known() {
            return false;
        }
        let bit = 1 << button.code();
        if (self.0 & bit != 0) == *down {
            return false;
        }
        self.0 ^= bit;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{point, px};

    #[test]
    fn only_remote_input_bypasses_root_and_global_actions() {
        use gpui_kit::{KeyContext, Keymap, base::input};

        // Kit's Tab actions are private. Model the same keys and context depths.
        let (copy, inspector) = if cfg!(target_os = "macos") {
            ("cmd-c", "cmd-alt-i")
        } else {
            ("ctrl-c", "ctrl-shift-i")
        };
        let mut map = Keymap::new(vec![
            KeyBinding::new("tab", input::IndentInline, Some("Root")),
            KeyBinding::new("shift-tab", input::OutdentInline, Some("Root")),
            KeyBinding::new(copy, input::Copy, Some("Root")),
            KeyBinding::new("shift-f10", input::Copy, None),
            KeyBinding::new(inspector, input::Copy, None),
        ]);
        map.add_bindings(bindings());
        let contexts = [
            KeyContext::parse("Root").unwrap(),
            KeyContext::parse(KEY_CONTEXT).unwrap(),
        ];
        for name in ["tab", "shift-tab", copy, "shift-f10", inspector] {
            let key = [Keystroke::parse(name).unwrap()];
            assert_eq!(map.bindings_for_input(&key, &contexts[..1]).0.len(), 1);
            let (actions, pending) = map.bindings_for_input(&key, &contexts);
            assert!(actions.is_empty() && !pending, "{name}");
        }
    }

    #[test]
    fn only_a_fresh_unmodified_f11_toggles_fullscreen() {
        let mut keyboard = Keyboard::default();
        let options = KeyOptions::default();
        let bare = Keystroke::parse("f11").unwrap();
        assert!(keyboard.fullscreen_shortcut(&bare, false));
        assert!(!keyboard.fullscreen_shortcut(&bare, true));
        for name in [
            "ctrl-f11",
            "shift-f11",
            "alt-f11",
            "cmd-f11",
            "ctrl-shift-f11",
        ] {
            let key = Keystroke::parse(name).unwrap();
            assert!(!keyboard.fullscreen_shortcut(&key, false));
        }
        let ctrl = Keystroke::parse("ctrl-f11").unwrap();
        assert_eq!(
            keyboard.key_event(&ctrl, true, false, options),
            [edge("ControlLeft", true), edge("F11", true)]
        );
        keyboard.modifiers_changed(Modifiers::none(), options);
        assert!(!keyboard.fullscreen_shortcut(&bare, false));
        assert_eq!(
            keyboard.key_event(&bare, false, false, options),
            [edge("F11", false)]
        );
        assert!(!keyboard.pressed());
        assert!(keyboard.fullscreen_shortcut(&bare, false));
    }

    #[test]
    fn desktop_keys_use_physical_codes() {
        let mut keyboard = Keyboard::default();
        for (name, code) in [
            ("a", "KeyA"),
            ("Z", "KeyZ"),
            ("0", "Digit0"),
            (";", "Semicolon"),
            ("space", "Space"),
            ("tab", "Tab"),
            ("left", "ArrowLeft"),
            ("pagedown", "PageDown"),
            ("backspace", "Backspace"),
            ("escape", "Escape"),
            ("menu", "ContextMenu"),
            ("back", "BrowserBack"),
            ("f24", "F24"),
            ("numpadenter", "NumpadEnter"),
        ] {
            let key = Keystroke {
                key: name.into(),
                ..Default::default()
            };
            for down in [true, false] {
                assert_eq!(keyboard.key(&key, down, false), [edge(code, down)]);
            }
        }
        for name in ["f0", "f25", "unidentified", "汉"] {
            let key = Keystroke::parse(name).unwrap();
            assert!(keyboard.key(&key, true, false).is_empty());
        }
    }

    #[test]
    fn key_char_is_only_a_fallback_and_can_disappear_on_release() {
        let mut keyboard = Keyboard::default();
        let mut key = Keystroke::parse("a->q").unwrap();
        assert_eq!(keyboard.key(&key, true, false), [edge("KeyA", true)]);
        assert_eq!(keyboard.key(&key, false, false), [edge("KeyA", false)]);
        key.key = "unidentified".into();
        assert_eq!(keyboard.key(&key, true, false), [edge("KeyQ", true)]);
        key.key_char = None;
        assert_eq!(keyboard.key(&key, false, false), [edge("KeyQ", false)]);
    }

    #[test]
    fn folded_shift_survives_punctuation_and_can_be_released_first() {
        let mut keyboard = Keyboard::default();
        let shift = Keystroke::parse("shift").unwrap();
        let bang = Keystroke::parse("!").unwrap();
        let one = Keystroke::parse("1").unwrap();
        assert_eq!(keyboard.key(&shift, true, false), [edge("ShiftLeft", true)]);
        assert!(keyboard.modifiers(Modifiers::shift(), false).is_empty());
        assert_eq!(keyboard.key(&bang, true, false), [edge("Digit1", true)]);
        assert_eq!(
            keyboard.key(&shift, false, false),
            [edge("ShiftLeft", false)]
        );
        assert_eq!(keyboard.key(&one, false, false), [edge("Digit1", false)]);
    }

    #[test]
    fn a_symbol_alone_does_not_leave_shift_held() {
        let mut keyboard = Keyboard::default();
        let key = Keystroke::parse("?").unwrap();
        assert_eq!(
            keyboard.key(&key, true, false),
            [edge("ShiftLeft", true), edge("Slash", true)]
        );
        assert_eq!(keyboard.key(&key, true, false), [edge("Slash", true)]);
        assert_eq!(
            keyboard.key(&key, false, false),
            [edge("Slash", false), edge("ShiftLeft", false)]
        );
    }

    #[test]
    fn shortcut_repeats_only_the_key_and_pins_swap_until_all_keys_are_up() {
        let mut keyboard = Keyboard::default();
        let copy = Keystroke::parse("cmd-c").unwrap();
        assert_eq!(
            keyboard.key(&copy, true, true),
            [edge("ControlLeft", true), edge("KeyC", true)]
        );
        assert_eq!(keyboard.key(&copy, true, false), [edge("KeyC", true)]);
        assert_eq!(keyboard.key(&copy, false, false), [edge("KeyC", false)]);
        assert_eq!(
            keyboard.modifiers(Modifiers::none(), false),
            [edge("ControlLeft", false)]
        );
        assert_eq!(
            keyboard.modifiers(Modifiers::command(), false),
            [edge("MetaLeft", true)]
        );
    }

    #[test]
    fn modifiers_release_before_replacement_and_reset_on_focus_loss() {
        let mut keyboard = Keyboard::default();
        let mods = Modifiers::alt() | Modifiers::function();
        assert_eq!(
            keyboard.modifiers(mods, true),
            [edge("AltLeft", true), edge("Fn", true)]
        );
        let key = Keystroke::parse("ctrl-x").unwrap();
        assert_eq!(
            keyboard.key(&key, true, false),
            [
                edge("AltLeft", false),
                edge("Fn", false),
                edge("MetaLeft", true),
                edge("KeyX", true)
            ]
        );
        assert_eq!(keyboard.release(), [InputEvent::ReleaseAll]);
        assert!(keyboard.key(&key, false, true).is_empty());
        assert_eq!(
            keyboard.key(&key, true, false),
            [edge("ControlLeft", true), edge("KeyX", true)]
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn command_release_recovers_missing_key_up() {
        let mut keyboard = Keyboard::default();
        let key = Keystroke::parse("cmd-v").unwrap();
        keyboard.key(&key, true, true);
        assert_eq!(
            keyboard.modifiers(Modifiers::none(), true),
            [edge("KeyV", false), edge("ControlLeft", false)]
        );
        assert!(keyboard.key(&key, false, true).is_empty());
    }

    fn caps(on: bool) -> KeyOptions<'static> {
        KeyOptions {
            bindings: &[],
            caps_lock: Some(on),
            swap: false,
        }
    }

    fn marked(code: &str, down: bool, on: bool) -> InputEvent {
        InputEvent::Key {
            code: code.into(),
            down,
            caps_lock: Some(on),
        }
    }

    #[test]
    fn caps_metadata_uses_gpui_state_not_letter_case_or_shift() {
        let mut keyboard = Keyboard::default();
        let key = Keystroke::parse("ctrl-a").unwrap();
        assert_eq!(
            keyboard.key_event(&key, true, false, caps(true)),
            [
                marked("ControlLeft", true, true),
                marked("KeyA", true, true)
            ]
        );
        assert_eq!(
            keyboard.key_event(&key, true, true, caps(false)),
            [marked("KeyA", true, false)]
        );
        assert_eq!(
            keyboard.key_event(&key, false, false, caps(true)),
            [edge("KeyA", false)]
        );
        assert_eq!(
            keyboard.modifiers_changed(Modifiers::shift(), caps(true)),
            [edge("ControlLeft", false), marked("ShiftLeft", true, true)]
        );
        keyboard.release();
        assert_eq!(
            keyboard.key_event(&key, true, false, KeyOptions::default()),
            [edge("ControlLeft", true), edge("KeyA", true)]
        );
    }

    #[test]
    fn caps_modifier_only_and_physical_backends_each_send_one_complete_toggle() {
        let mut keyboard = Keyboard::default();
        let mods = Modifiers::none();
        keyboard.prime_caps(Some(true));
        assert!(keyboard.modifiers_changed(mods, caps(true)).is_empty());
        assert_eq!(
            keyboard.modifiers_changed(mods, caps(false)),
            [
                marked("CapsLock", true, false),
                marked("CapsLock", false, false)
            ]
        );
        assert!(keyboard.modifiers_changed(mods, caps(false)).is_empty());
        let key = Keystroke::parse("caps_lock").unwrap();
        assert_eq!(
            keyboard.key_event(&key, true, false, caps(false)),
            [marked("CapsLock", true, false)]
        );
        assert!(keyboard.modifiers_changed(mods, caps(true)).is_empty());
        assert_eq!(
            keyboard.key_event(&key, false, false, caps(true)),
            [marked("CapsLock", false, true)]
        );
        keyboard.release();
        assert!(
            keyboard
                .key_event(&key, false, false, caps(false))
                .is_empty()
        );
        assert!(keyboard.modifiers_changed(mods, caps(false)).is_empty());
        assert!(
            keyboard
                .modifiers_changed(mods, KeyOptions::default())
                .is_empty()
        );
    }

    #[test]
    fn local_actions_own_unflagged_repeats_until_release_and_reset_blocks_late_repeats() {
        let mut keyboard = Keyboard::default();
        for (press, repeat) in [
            ("escape", "escape"),
            ("f11", "f11"),
            ("ctrl-shift-v", "v"),
            ("ctrl-+", "="),
        ] {
            let key = Keystroke::parse(press).unwrap();
            let repeated = Keystroke::parse(repeat).unwrap();
            keyboard.consume(&key);
            assert!(keyboard.consumed(&repeated, true));
            assert!(keyboard.consumed(&repeated, true));
            assert!(keyboard.consumed(&repeated, false));
            assert!(!keyboard.consumed(&key, true));
            assert!(!keyboard.pressed());
        }
        let key = Keystroke::parse("escape").unwrap();
        assert!(keyboard.key_event(&key, true, true, caps(false)).is_empty());
        assert_eq!(
            keyboard.key_event(&key, true, false, caps(false)),
            [marked("Escape", true, false)]
        );
        keyboard.release();
        assert!(keyboard.key_event(&key, true, true, caps(false)).is_empty());
    }

    #[test]
    fn terminal_repeat_requires_an_initial_forwarded_press() {
        let mut keyboard = Keyboard::default();
        let key = Keystroke::parse("v").unwrap();
        assert!(keyboard.terminal_key(&key, true, false));
        assert!(!keyboard.terminal_key(&key, true, true));
        keyboard.terminal_sent(&key);
        assert!(keyboard.terminal_key(&key, true, true));
        assert!(!keyboard.terminal_key(&key, false, false));
        assert!(!keyboard.terminal_key(&key, true, true));
        keyboard.terminal_sent(&key);
        keyboard.release();
        assert!(!keyboard.terminal_key(&key, true, true));
    }

    #[test]
    fn shortcut_taps_preserve_held_modifiers_and_do_not_reconstruct_secure_chords() {
        let mut keyboard = Keyboard::default();
        let alt = Modifiers::alt();
        let win = Modifiers::command();
        let ctrl = Modifiers::control();
        assert!(reserved(ctrl | alt, Some("Delete"), false));
        assert!(reserved(win | alt, Some("Delete"), true));
        assert!(reserved(win, Some("KeyL"), false));
        assert!(reserved(ctrl, Some("KeyL"), true));
        assert!(!reserved(ctrl, Some("KeyL"), false));
        keyboard.modifiers(alt, false);
        assert_eq!(
            keyboard.shortcut("Tab", alt, caps(true)),
            [marked("Tab", true, true), edge("Tab", false)]
        );
        assert_eq!(keyboard.mods, alt);
        keyboard.release();
        let mut swap = caps(false);
        swap.swap = true;
        assert_eq!(
            keyboard.shortcut("KeyR", win, swap),
            [
                marked("ControlLeft", true, false),
                marked("KeyR", true, false),
                edge("KeyR", false),
                edge("ControlLeft", false)
            ]
        );
        assert!(!keyboard.pressed());
        assert!(!keyboard.locked());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn compositor_owned_shortcut_does_not_tap_remote_super() {
        let mut keyboard = Keyboard::default();
        let options = KeyOptions::default();
        let win = Modifiers::command();
        let none = Modifiers::none();
        assert!(keyboard.modifiers_changed(win, options).is_empty());
        assert!(keyboard.modifiers_changed(none, options).is_empty());
        // A complete chord actually delivered by the desktop still works.
        let mut key = Keystroke::parse("left").unwrap();
        key.modifiers = win;
        assert!(keyboard.modifiers_changed(win, options).is_empty());
        assert_eq!(
            keyboard.key_event(&key, true, false, options),
            [edge("MetaLeft", true), edge("ArrowLeft", true)]
        );
        assert_eq!(
            keyboard.key_event(&key, false, false, options),
            [edge("ArrowLeft", false)]
        );
        assert_eq!(
            keyboard.modifiers_changed(none, options),
            [edge("MetaLeft", false)]
        );
        assert!(!keyboard.pressed());
    }

    #[test]
    fn swapped_win_arrow_is_one_control_arrow_and_unwinds() {
        let mut keyboard = Keyboard::default();
        let options = KeyOptions {
            swap: true,
            ..Default::default()
        };
        assert_eq!(
            keyboard.shortcut("ArrowLeft", Modifiers::command(), options),
            [
                edge("ControlLeft", true),
                edge("ArrowLeft", true),
                edge("ArrowLeft", false),
                edge("ControlLeft", false)
            ]
        );
        assert!(!keyboard.pressed());
    }

    #[test]
    fn wheel_is_positive_right_and_up_and_bounded() {
        assert_eq!(
            wheel(ScrollDelta::Lines(point(-3.0, 3.0))),
            InputEvent::Wheel { dx: 120, dy: 120 }
        );
        assert_eq!(
            wheel(ScrollDelta::Pixels(point(px(50.0), px(-100.0)))),
            InputEvent::Wheel { dx: -60, dy: -120 }
        );
        assert_eq!(
            wheel(ScrollDelta::Lines(point(1000.0, 1000.0))),
            InputEvent::Wheel {
                dx: -32000,
                dy: 32000
            }
        );
    }

    #[test]
    fn mouse_buttons_include_navigation_in_both_directions() {
        use GpuiButton::*;
        use NavigationDirection::*;
        for (local, button_code) in [
            (Left, MouseButton::Left),
            (Middle, MouseButton::Middle),
            (Right, MouseButton::Right),
            (Navigate(Back), MouseButton::Back),
            (Navigate(Forward), MouseButton::Forward),
        ] {
            for down in [true, false] {
                assert_eq!(
                    button(local, down),
                    InputEvent::MouseButton {
                        button: button_code,
                        down,
                    }
                );
            }
        }
    }
}
