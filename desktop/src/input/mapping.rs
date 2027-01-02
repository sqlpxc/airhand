//! Per-view translation of remote desktop input. This never installs a hook
//! or observes text: only edges the foreground view already chose to send.
use super::{InputEvent, KeyOptions, Keystroke, annotate_caps, edge, fallback, physical};
use crate::ui::tr;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const CTRL: u8 = 1;
const ALT: u8 = 2;
const SHIFT: u8 = 4;
const META: u8 = 8;
const MODS: [(u8, &str, &str); 4] = [
    (CTRL, "Ctrl", "ControlLeft"),
    (ALT, "Alt", "AltLeft"),
    (SHIFT, "Shift", "ShiftLeft"),
    (META, "Win", "MetaLeft"),
];
// Rules name modifier families. Keep the actual sides until comparing a
// trigger, so even an unrelated custom rule cannot turn right Ctrl into left.
const SIDES: [(u8, &str); 8] = [
    (CTRL, "ControlLeft"),
    (ALT, "AltLeft"),
    (SHIFT, "ShiftLeft"),
    (META, "MetaLeft"),
    (CTRL << 4, "ControlRight"),
    (ALT << 4, "AltRight"),
    (SHIFT << 4, "ShiftRight"),
    (META << 4, "MetaRight"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(into = "String")]
pub struct Chord {
    mods: u8,
    key: Option<&'static str>,
}

impl Chord {
    pub fn parse(text: &str) -> Option<Self> {
        let mut mods = 0;
        let mut key = None;
        for part in text.split('+').map(str::trim) {
            if key.is_some() || part.is_empty() {
                return None;
            }
            let name = part.to_ascii_lowercase();
            let modifier = match name.as_str() {
                "ctrl" | "control" => CTRL,
                "alt" | "option" | "⌥" => ALT,
                "shift" | "⇧" => SHIFT,
                "win" | "super" | "meta" | "cmd" | "command" | "⌘" => META,
                "del" => {
                    key = Some("Delete");
                    continue;
                }
                "prtsc" => {
                    key = Some("PrintScreen");
                    continue;
                }
                _ => {
                    let (code, shifted) = physical(&name)?;
                    if shifted {
                        mods |= SHIFT;
                    }
                    key = Some(code);
                    continue;
                }
            };
            if mods & modifier != 0 {
                return None;
            }
            mods |= modifier;
        }
        Some(Self { mods, key })
    }

    pub fn capture(key: &Keystroke) -> Option<Self> {
        let (code, shifted) = physical(&key.key).or_else(|| fallback(key))?;
        let m = key.modifiers;
        if m.function {
            return None;
        }
        Some(Self {
            mods: (u8::from(m.control) * CTRL)
                | (u8::from(m.alt) * ALT)
                | (u8::from(m.shift || shifted) * SHIFT)
                | (u8::from(m.platform) * META),
            key: Some(code),
        })
    }

    pub fn label(&self) -> String {
        let mut names: Vec<_> = MODS
            .iter()
            .filter(|(bit, _, _)| self.mods & bit != 0)
            .map(|(_, name, _)| *name)
            .collect();
        if let Some(key) = self.key {
            names.push(match key {
                "Escape" => "Esc",
                "Delete" => "Del",
                "PrintScreen" => "PrtSc",
                _ => key
                    .strip_prefix("Key")
                    .or_else(|| key.strip_prefix("Digit"))
                    .unwrap_or(key),
            });
        }
        names.join("+")
    }

    pub fn allowed_source(&self) -> bool {
        let Some(key) = self.key else { return false };
        !(key == "Delete" && self.mods & (CTRL | ALT) == CTRL | ALT)
    }

    pub fn events(&self) -> Vec<InputEvent> {
        let keys: Vec<_> = MODS
            .iter()
            .filter(|(bit, _, _)| self.mods & bit != 0)
            .map(|(_, _, code)| *code)
            .chain(self.key)
            .collect();
        chord(&keys)
    }
}

pub fn chord(codes: &[&str]) -> Vec<InputEvent> {
    codes
        .iter()
        .map(|code| edge(code, true))
        .chain(codes.iter().rev().map(|code| edge(code, false)))
        .collect()
}

impl<'de> Deserialize<'de> for Chord {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Self::parse(&String::deserialize(d)?)
            .ok_or_else(|| serde::de::Error::custom("invalid shortcut"))
    }
}

impl From<Chord> for String {
    fn from(value: Chord) -> String {
        value.label()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub name: String,
    pub source: Option<Chord>,
    pub target: Chord,
    pub enabled: bool,
    pub pinned: bool,
}

impl Binding {
    pub const LIMIT: usize = 24;
    pub const PINS: usize = 2;

    /// The editor and persisted settings use exactly the same validation.
    pub fn validate(
        &self,
        rules: &[Binding],
        replacing: Option<usize>,
    ) -> Result<(), &'static str> {
        if self.name.chars().count() > 24 || self.name.chars().any(char::is_control) {
            return Err(tr(
                "名称最多 24 个字符。",
                "Use at most 24 characters for the name.",
            ));
        }
        if self.source.is_some_and(|s| !s.allowed_source()) {
            return Err(tr(
                "触发键已保留，请换一个组合键。",
                "Reserved trigger. Try another shortcut.",
            ));
        }
        let others = || {
            rules
                .iter()
                .enumerate()
                .filter(|(i, _)| Some(*i) != replacing)
                .map(|(_, b)| b)
        };
        if self.enabled
            && self.source.is_some()
            && others().any(|b| b.enabled && b.source == self.source)
        {
            return Err(tr(
                "触发键已被其他映射使用。",
                "Another mapping already uses this trigger.",
            ));
        }
        if self.pinned && others().filter(|b| b.pinned).count() >= Self::PINS {
            return Err(tr(
                "工具栏最多固定 2 项。",
                "Unpin a shortcut first. The toolbar holds two.",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Keymaps {
    pub global: Vec<Binding>,
    // Key by authenticated host public identity, never by a reusable code.
    pub devices: BTreeMap<String, Vec<Binding>>,
}

impl Keymaps {
    pub fn effective(&self, host: Option<&str>) -> &[Binding] {
        host.and_then(|key| self.devices.get(key))
            .unwrap_or(&self.global)
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if self.devices.len() > 128
            || self
                .devices
                .keys()
                .any(|k| k.len() != 64 || !k.bytes().all(|c| c.is_ascii_hexdigit()))
        {
            return Err(tr(
                "设备映射列表无效或已满。",
                "Invalid or full device mapping list.",
            ));
        }
        for list in std::iter::once(&self.global).chain(self.devices.values()) {
            if list.len() > Binding::LIMIT {
                return Err(tr(
                    "最多 24 条快捷键，可固定 2 项。",
                    "Up to 24 shortcuts and two pins.",
                ));
            }
            for (i, b) in list.iter().enumerate() {
                b.validate(&list[..i], None)?;
            }
        }
        Ok(())
    }
}

/// The main key owns its output until physical key-up, even if the user
/// releases a modifier first or another window replaces the preferences.
struct Held {
    source: String,
    mask: u8,
    target: Option<Chord>,
}

impl Held {
    fn output(&self) -> Option<&str> {
        match self.target {
            Some(target) => target.key,
            None => Some(&self.source),
        }
    }
}

#[derive(Default)]
pub(super) struct Translator {
    physical: u8,
    sent: u8,
    held: Vec<Held>,
}

impl Translator {
    fn modifiers(&mut self, out: &mut Vec<InputEvent>) {
        let mut wanted = self.physical;
        for h in &self.held {
            wanted &= !h.mask;
        }
        for h in &self.held {
            if let Some(target) = h.target {
                wanted |= target.mods;
            }
        }
        for (bit, code) in SIDES.into_iter().rev() {
            if self.sent & !wanted & bit != 0 {
                out.push(edge(code, false));
            }
        }
        for (bit, code) in SIDES {
            if wanted & !self.sent & bit != 0 {
                out.push(edge(code, true));
            }
        }
        self.sent = wanted;
    }

    fn update_modifier(&mut self, code: &str, down: bool) -> bool {
        let Some(&(bit, _)) = SIDES.iter().find(|(_, name)| *name == code) else {
            return false;
        };
        if down {
            self.physical |= bit;
        } else {
            self.physical &= !bit;
        }
        true
    }

    pub(super) fn translate(
        &mut self,
        raw: Vec<InputEvent>,
        options: KeyOptions,
        swap: bool,
    ) -> Vec<InputEvent> {
        if raw.is_empty() {
            return raw;
        }
        let bindings = options.bindings;
        if bindings.is_empty() && self.held.is_empty() {
            // Leave unmapped sessions on the original, allocation-free path.
            for ev in &raw {
                if let InputEvent::Key { code, down, .. } = ev {
                    self.update_modifier(code, *down);
                }
            }
            self.sent = self.physical;
            return raw;
        }
        let mut out = Vec::with_capacity(raw.len());
        let mapped_caps = bindings
            .iter()
            .any(|b| b.enabled && b.source.is_some_and(|s| s.key == Some("CapsLock")));
        for ev in raw {
            let InputEvent::Key {
                code,
                down,
                caps_lock,
            } = ev
            else {
                out.push(ev);
                continue;
            };
            if self.update_modifier(&code, down) {
                continue;
            }
            let caps_lock = if mapped_caps { None } else { caps_lock };
            let active = self.held.iter().position(|h| h.source == code);
            if !down {
                let held = active.map(|i| self.held.remove(i));
                let output = match &held {
                    Some(h) => h.output(),
                    None => Some(code.as_str()),
                };
                if let Some(key) = output
                    && !self.held.iter().any(|p| p.output() == output)
                {
                    out.push(InputEvent::Key {
                        code: key.into(),
                        down: false,
                        caps_lock,
                    });
                }
                continue;
            }
            let index = if let Some(i) = active {
                i
            } else {
                // Match the local chord before Ctrl/Meta swap. Explicit
                // targets are already host keys, never feed them back in.
                let mut mods = (self.physical & 0x0f) | (self.physical >> 4);
                if swap && matches!(mods & (CTRL | META), CTRL | META) {
                    mods ^= CTRL | META;
                }
                let target = bindings
                    .iter()
                    .find(|b| {
                        b.enabled
                            && b.source
                                .is_some_and(|s| s.mods == mods && s.key == Some(&code))
                    })
                    .map(|b| b.target);
                let index = self.held.len();
                self.held.push(Held {
                    source: code,
                    mask: if target.is_some() { self.physical } else { 0 },
                    target,
                });
                index
            };
            self.modifiers(&mut out);
            if let Some(key) = self.held[index].output()
                && (active.is_some() || !self.held[..index].iter().any(|h| h.output() == Some(key)))
            {
                out.push(InputEvent::Key {
                    code: key.into(),
                    down: true,
                    caps_lock,
                });
            }
        }
        self.modifiers(&mut out);
        if !mapped_caps {
            annotate_caps(&mut out, options.caps_lock);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::{Keyboard, Modifiers};

    fn rule(source: &str, target: &str) -> Binding {
        Binding {
            name: String::new(),
            source: Chord::parse(source),
            target: Chord::parse(target).unwrap(),
            enabled: true,
            pinned: false,
        }
    }

    fn keys(bindings: &[Binding]) -> KeyOptions<'_> {
        KeyOptions {
            bindings,
            ..Default::default()
        }
    }

    #[test]
    fn editable_chords_round_trip_with_canonical_physical_codes() {
        for (text, label) in [
            (" Control + shift + escape ", "Ctrl+Shift+Esc"),
            ("cmd+space", "Win+Space"),
            ("Win", "Win"),
            ("Ctrl+9", "Ctrl+9"),
            ("alt+tab", "Alt+Tab"),
            ("↵", ""),
            ("Ctrl+-", "Ctrl+Minus"),
            ("PrtSc", "PrtSc"),
            ("CapsLock", "CapsLock"),
            ("F24", "F24"),
            ("CTRL+;", "Ctrl+Semicolon"),
            ("ctrl+!", "Ctrl+Shift+1"),
        ] {
            if label.is_empty() {
                assert!(Chord::parse(text).is_none());
                continue;
            }
            let key = Chord::parse(text).unwrap();
            assert_eq!(key.label(), label);
            let value = serde_json::to_string(&key).unwrap();
            assert_eq!(serde_json::from_str::<Chord>(&value).unwrap(), key);
        }
        for bad in ["", "Ctrl++C", "Ctrl+", "A+B", "Ctrl+Control+A", "unknown"] {
            assert_eq!(Chord::parse(bad), None);
        }
        for reserved in ["Ctrl+Alt+Del", "Alt"] {
            assert!(!Chord::parse(reserved).unwrap().allowed_source());
        }
        for available in ["Esc", "F11", "Win+G", "Win+Shift+S"] {
            assert!(Chord::parse(available).unwrap().allowed_source());
        }
        assert_eq!(
            Chord::capture(&Keystroke::parse("ctrl-shift-k").unwrap()),
            Chord::parse("Ctrl+Shift+K")
        );
    }

    #[test]
    fn recorded_navigation_and_modified_function_keys_can_trigger_mappings() {
        for (name, label) in [
            ("tab", "Tab"),
            ("shift-tab", "Shift+Tab"),
            ("ctrl-tab", "Ctrl+Tab"),
            ("ctrl-shift-tab", "Ctrl+Shift+Tab"),
            ("ctrl-c", "Ctrl+C"),
            #[cfg(target_os = "macos")]
            ("cmd-c", "Win+C"),
            ("shift-f10", "Shift+F10"),
            ("ctrl-shift-i", "Ctrl+Shift+I"),
            #[cfg(target_os = "macos")]
            ("cmd-alt-i", "Alt+Win+I"),
            ("ctrl-f11", "Ctrl+F11"),
        ] {
            let mut key = Keystroke::parse(name).unwrap();
            let captured = Chord::capture(&key).unwrap();
            assert_eq!(captured.label(), label);
            let bindings = [rule(label, "F8")];
            bindings[0].validate(&[], None).unwrap();
            let mut keyboard = Keyboard::default();
            let options = keys(&bindings);
            assert_eq!(
                keyboard.key_event(&key, true, false, options),
                [edge("F8", true)],
                "{name}"
            );
            key.modifiers = Modifiers::none();
            assert_eq!(
                keyboard.key_event(&key, false, false, options),
                [edge("F8", false)],
                "{name}"
            );
            assert!(!keyboard.pressed());
        }
    }

    #[test]
    fn exact_source_does_not_recurse_and_repeat_has_one_release() {
        let bindings = [
            rule("F8", "Ctrl+Shift+Esc"),
            rule("F9", "F10"),
            rule("F10", "F9"),
        ];
        let options = keys(&bindings);
        let mut k = Keyboard::default();
        let f8 = Keystroke::parse("f8").unwrap();
        assert_eq!(
            k.key_event(&f8, true, false, options),
            [
                edge("ControlLeft", true),
                edge("ShiftLeft", true),
                edge("Escape", true)
            ]
        );
        assert_eq!(
            k.key_event(&f8, true, true, options),
            [edge("Escape", true)]
        );
        assert_eq!(
            k.key_event(&f8, false, false, KeyOptions::default()),
            [
                edge("Escape", false),
                edge("ShiftLeft", false),
                edge("ControlLeft", false)
            ]
        );
        let f9 = Keystroke::parse("f9").unwrap();
        assert_eq!(k.key_event(&f9, true, false, options), [edge("F10", true)]);
        assert_eq!(k.release(), [InputEvent::ReleaseAll]);
        assert!(k.key_event(&f9, false, false, options).is_empty());
        assert!(k.key_event(&f9, true, true, options).is_empty());
    }

    #[test]
    fn combo_masks_source_modifiers_until_main_key_up_even_with_swap() {
        let bindings = [rule("Ctrl+J", "Alt+Tab")];
        let mut k = Keyboard::default();
        for swap in [false, true] {
            let options = KeyOptions {
                swap,
                ..keys(&bindings)
            };
            let ctrl = if swap { "MetaLeft" } else { "ControlLeft" };
            let key = Keystroke::parse("ctrl-j").unwrap();
            assert_eq!(
                k.modifiers_changed(key.modifiers, options),
                [edge(ctrl, true)]
            );
            assert_eq!(
                k.key_event(&key, true, false, options),
                [edge(ctrl, false), edge("AltLeft", true), edge("Tab", true)]
            );
            assert!(k.modifiers_changed(Modifiers::none(), options).is_empty());
            assert_eq!(
                k.key_event(&key, false, false, options),
                [edge("Tab", false), edge("AltLeft", false)]
            );
            assert!(!k.pressed());
        }
    }

    #[test]
    fn overlapping_remaps_and_real_keys_share_the_final_release() {
        let bindings = [rule("F8", "A"), rule("F9", "A")];
        let opts = keys(&bindings);
        let mut k = Keyboard::default();
        let [a, b, c] = ["f8", "a", "f9"].map(|key| Keystroke::parse(key).unwrap());
        assert_eq!(k.key_event(&a, true, false, opts), [edge("KeyA", true)]);
        assert!(k.key_event(&b, true, false, opts).is_empty());
        assert!(k.key_event(&c, true, false, opts).is_empty());
        assert!(k.key_event(&a, false, false, opts).is_empty());
        assert!(k.key_event(&c, false, false, opts).is_empty());
        assert_eq!(k.key_event(&b, false, false, opts), [edge("KeyA", false)]);
    }

    #[test]
    fn disabled_shortcuts_and_caps_lock_are_not_leaked() {
        let mut disabled = rule("F8", "F7");
        disabled.enabled = false;
        let bindings = [disabled, rule("CapsLock", "Esc")];
        let opts = KeyOptions {
            caps_lock: Some(true),
            ..keys(&bindings)
        };
        let mut k = Keyboard::default();
        k.prime_caps(Some(false));
        assert_eq!(
            k.modifiers_changed(Modifiers::none(), opts),
            chord(&["Escape"])
        );
        assert_eq!(
            k.key_event(&Keystroke::parse("f8").unwrap(), true, false, opts),
            [edge("F8", true)]
        );
    }

    #[test]
    fn mappings_are_scoped_and_reject_conflicts_and_excess_pins() {
        let host = "a".repeat(64);
        let mut maps = Keymaps {
            global: vec![rule("F8", "A")],
            ..Default::default()
        };
        assert_eq!(maps.effective(Some(&host)), maps.global);
        maps.devices.insert(host.clone(), vec![]);
        assert!(maps.effective(Some(&host)).is_empty());
        maps.global.push(rule("f8", "B"));
        assert!(maps.validate().is_err());
        maps.global[1].enabled = false;
        assert!(maps.validate().is_ok());
        maps.global.push(rule("F9", "C"));
        for b in &mut maps.global {
            b.pinned = true;
        }
        assert!(maps.validate().is_err());
    }
}
