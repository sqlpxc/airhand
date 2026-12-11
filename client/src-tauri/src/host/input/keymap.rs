//! W3C `KeyboardEvent.code` → PC/AT Set-1 扫描码。
//!
//! 使用扫描码（而不是虚拟键码）注入，远端的键盘布局/输入法可以正常工作，
//! 与本地按下物理键的行为一致。

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Key {
    /// (扫描码, 是否 E0 扩展)
    Scan(u16, bool),
    /// 没有稳定扫描码的按键（如 Pause），用虚拟键码
    Vk(u16),
}

// Both directions use the same physical-key table. Aliases decode to the canonical DOM name.
macro_rules! physical_keys {
    ($($name:literal $(| $alias:literal)* => $kind:ident($($arg:literal),+)),+ $(,)?) => {
        pub fn lookup(code: &str) -> Option<Key> {
            match code {
                $($name $(| $alias)* => Some(Key::$kind($($arg),+)),)+
                _ => None,
            }
        }
        pub fn dom_code(key: Key) -> Option<&'static str> {
            match key {
                $(Key::$kind($($arg),+) => Some($name),)+
                _ => None,
            }
        }
    }
}

physical_keys! {
        "Escape" => Scan(0x01, false),
        "Digit1" => Scan(0x02, false),
        "Digit2" => Scan(0x03, false),
        "Digit3" => Scan(0x04, false),
        "Digit4" => Scan(0x05, false),
        "Digit5" => Scan(0x06, false),
        "Digit6" => Scan(0x07, false),
        "Digit7" => Scan(0x08, false),
        "Digit8" => Scan(0x09, false),
        "Digit9" => Scan(0x0A, false),
        "Digit0" => Scan(0x0B, false),
        "Minus" => Scan(0x0C, false),
        "Equal" => Scan(0x0D, false),
        "Backspace" => Scan(0x0E, false),
        "Tab" => Scan(0x0F, false),
        "KeyQ" => Scan(0x10, false),
        "KeyW" => Scan(0x11, false),
        "KeyE" => Scan(0x12, false),
        "KeyR" => Scan(0x13, false),
        "KeyT" => Scan(0x14, false),
        "KeyY" => Scan(0x15, false),
        "KeyU" => Scan(0x16, false),
        "KeyI" => Scan(0x17, false),
        "KeyO" => Scan(0x18, false),
        "KeyP" => Scan(0x19, false),
        "BracketLeft" => Scan(0x1A, false),
        "BracketRight" => Scan(0x1B, false),
        "Enter" => Scan(0x1C, false),
        "ControlLeft" => Scan(0x1D, false),
        "KeyA" => Scan(0x1E, false),
        "KeyS" => Scan(0x1F, false),
        "KeyD" => Scan(0x20, false),
        "KeyF" => Scan(0x21, false),
        "KeyG" => Scan(0x22, false),
        "KeyH" => Scan(0x23, false),
        "KeyJ" => Scan(0x24, false),
        "KeyK" => Scan(0x25, false),
        "KeyL" => Scan(0x26, false),
        "Semicolon" => Scan(0x27, false),
        "Quote" => Scan(0x28, false),
        "Backquote" => Scan(0x29, false),
        "ShiftLeft" => Scan(0x2A, false),
        "Backslash" => Scan(0x2B, false),
        "KeyZ" => Scan(0x2C, false),
        "KeyX" => Scan(0x2D, false),
        "KeyC" => Scan(0x2E, false),
        "KeyV" => Scan(0x2F, false),
        "KeyB" => Scan(0x30, false),
        "KeyN" => Scan(0x31, false),
        "KeyM" => Scan(0x32, false),
        "Comma" => Scan(0x33, false),
        "Period" => Scan(0x34, false),
        "Slash" => Scan(0x35, false),
        "ShiftRight" => Scan(0x36, false),
        "NumpadMultiply" => Scan(0x37, false),
        "AltLeft" => Scan(0x38, false),
        "Space" => Scan(0x39, false),
        "CapsLock" => Scan(0x3A, false),
        "F1" => Scan(0x3B, false),
        "F2" => Scan(0x3C, false),
        "F3" => Scan(0x3D, false),
        "F4" => Scan(0x3E, false),
        "F5" => Scan(0x3F, false),
        "F6" => Scan(0x40, false),
        "F7" => Scan(0x41, false),
        "F8" => Scan(0x42, false),
        "F9" => Scan(0x43, false),
        "F10" => Scan(0x44, false),
        "NumLock" => Scan(0x45, true),
        "ScrollLock" => Scan(0x46, false),
        "Numpad7" => Scan(0x47, false),
        "Numpad8" => Scan(0x48, false),
        "Numpad9" => Scan(0x49, false),
        "NumpadSubtract" => Scan(0x4A, false),
        "Numpad4" => Scan(0x4B, false),
        "Numpad5" => Scan(0x4C, false),
        "Numpad6" => Scan(0x4D, false),
        "NumpadAdd" => Scan(0x4E, false),
        "Numpad1" => Scan(0x4F, false),
        "Numpad2" => Scan(0x50, false),
        "Numpad3" => Scan(0x51, false),
        "Numpad0" => Scan(0x52, false),
        "NumpadDecimal" => Scan(0x53, false),
        "IntlBackslash" => Scan(0x56, false),
        "F11" => Scan(0x57, false),
        "F12" => Scan(0x58, false),
        "NumpadEqual" => Scan(0x59, false),
        "F13" => Scan(0x64, false),
        "F14" => Scan(0x65, false),
        "F15" => Scan(0x66, false),
        "F16" => Scan(0x67, false),
        "F17" => Scan(0x68, false),
        "F18" => Scan(0x69, false),
        "F19" => Scan(0x6A, false),
        "F20" => Scan(0x6B, false),
        "F21" => Scan(0x6C, false),
        "F22" => Scan(0x6D, false),
        "F23" => Scan(0x6E, false),
        "F24" => Scan(0x76, false),
        "KanaMode" => Scan(0x70, false),
        "Lang2" => Scan(0xF1, false),
        "Lang1" => Scan(0xF2, false),
        "IntlRo" => Scan(0x73, false),
        "Convert" => Scan(0x79, false),
        "NonConvert" => Scan(0x7B, false),
        "IntlYen" => Scan(0x7D, false),
        "NumpadComma" => Scan(0x7E, false),
        // E0 扩展键
        "MediaTrackPrevious" => Scan(0x10, true),
        "MediaTrackNext" => Scan(0x19, true),
        "NumpadEnter" => Scan(0x1C, true),
        "ControlRight" => Scan(0x1D, true),
        "AudioVolumeMute" => Scan(0x20, true),
        "LaunchApp2" => Scan(0x21, true),
        "MediaPlayPause" => Scan(0x22, true),
        "MediaStop" => Scan(0x24, true),
        "AudioVolumeDown" => Scan(0x2E, true),
        "AudioVolumeUp" => Scan(0x30, true),
        "BrowserHome" => Scan(0x32, true),
        "NumpadDivide" => Scan(0x35, true),
        "PrintScreen" => Scan(0x37, true),
        "AltRight" => Scan(0x38, true),
        "Home" => Scan(0x47, true),
        "ArrowUp" => Scan(0x48, true),
        "PageUp" => Scan(0x49, true),
        "ArrowLeft" => Scan(0x4B, true),
        "ArrowRight" => Scan(0x4D, true),
        "End" => Scan(0x4F, true),
        "ArrowDown" => Scan(0x50, true),
        "PageDown" => Scan(0x51, true),
        "Insert" => Scan(0x52, true),
        "Delete" => Scan(0x53, true),
        "MetaLeft" | "OSLeft" => Scan(0x5B, true),
        "MetaRight" | "OSRight" => Scan(0x5C, true),
        "ContextMenu" => Scan(0x5D, true),
        "Power" => Scan(0x5E, true),
        "Sleep" => Scan(0x5F, true),
        "WakeUp" => Scan(0x63, true),
        "BrowserSearch" => Scan(0x65, true),
        "BrowserFavorites" => Scan(0x66, true),
        "BrowserRefresh" => Scan(0x67, true),
        "BrowserStop" => Scan(0x68, true),
        "BrowserForward" => Scan(0x69, true),
        "BrowserBack" => Scan(0x6A, true),
        "LaunchApp1" => Scan(0x6B, true),
        "LaunchMail" => Scan(0x6C, true),
        "MediaSelect" => Scan(0x6D, true),
        // 无单一扫描码
        "Pause" => Vk(0x13),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcut_keys_round_trip_across_capture_and_injection() {
        for code in [
            "MetaLeft",
            "MetaRight",
            "ControlLeft",
            "AltRight",
            "ArrowLeft",
            "ArrowRight",
            "Tab",
            "KeyV",
            "Numpad4",
            "NumLock",
            "Pause",
        ] {
            assert_eq!(lookup(code).and_then(dom_code), Some(code));
        }
        assert_eq!(lookup("OSLeft").and_then(dom_code), Some("MetaLeft"));
        assert_ne!(lookup("ArrowLeft"), lookup("Numpad4"));
    }
}
