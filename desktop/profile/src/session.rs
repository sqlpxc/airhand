//! A saved choice describes the next window, never a live input or clipboard grant.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MouseMode {
    Auto,
    Desktop,
    Game,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ShortcutMode {
    Off,
    Fullscreen,
    Focused,
}

impl ShortcutMode {
    /// Focus, control permission and the live picture are always required in
    /// addition to this policy. Each display window has its own fullscreen state.
    pub fn allows(self, fullscreen: bool) -> bool {
        match self {
            Self::Off => false,
            Self::Fullscreen => fullscreen,
            Self::Focused => true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionDefaults {
    pub clipboard_sync: bool,
    pub auto_fullscreen: bool,
    #[cfg_attr(not(windows), serde(with = "opt_in"))]
    pub shortcuts: ShortcutMode,
    pub mouse: MouseMode,
}

impl Default for SessionDefaults {
    fn default() -> Self {
        Self {
            clipboard_sync: true,
            auto_fullscreen: false,
            shortcuts: if cfg!(windows) {
                ShortcutMode::Focused
            } else {
                ShortcutMode::Off
            },
            mouse: MouseMode::Auto,
        }
    }
}

// Before native capture, changing *any* other preference serialized the
// invisible Windows-only "focused" default on Mac and Linux. It is not
// consent. Distinguish a newly chosen mode from these legacy strings.
#[cfg(not(windows))]
mod opt_in {
    use super::*;
    use serde::{Deserializer, Serializer};

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Choice {
        mode: ShortcutMode,
    }

    pub fn serialize<S: Serializer>(mode: &ShortcutMode, s: S) -> Result<S::Ok, S::Error> {
        Choice { mode: *mode }.serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<ShortcutMode, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Stored {
            Explicit(Choice),
            Legacy(ShortcutMode),
        }
        Ok(match Stored::deserialize(d)? {
            Stored::Explicit(choice) => choice.mode,
            Stored::Legacy(_old_default) => ShortcutMode::Off,
        })
    }

    #[test]
    fn upgrading_must_not_silently_grab_the_keyboard() {
        let old = r#"{"clipboardSync":false,"shortcuts":"focused"}"#;
        let mut prefs: SessionDefaults = serde_json::from_str(old).unwrap();
        assert!(!prefs.clipboard_sync);
        assert_eq!(prefs.shortcuts, ShortcutMode::Off);
        prefs.shortcuts = ShortcutMode::Focused;
        let saved = serde_json::to_string(&prefs).unwrap();
        assert_eq!(
            serde_json::from_str::<SessionDefaults>(&saved).unwrap(),
            prefs
        );
    }
}

impl SessionDefaults {
    pub(crate) fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// None means inherit, even when a saved explicit choice matches today's default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionOverrides {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clipboard_sync: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_fullscreen: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shortcuts: Option<ShortcutMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mouse: Option<MouseMode>,
}

impl SessionOverrides {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub fn resolve(self, defaults: SessionDefaults) -> SessionDefaults {
        SessionDefaults {
            clipboard_sync: self.clipboard_sync.unwrap_or(defaults.clipboard_sync),
            auto_fullscreen: self.auto_fullscreen.unwrap_or(defaults.auto_fullscreen),
            shortcuts: self.shortcuts.unwrap_or(defaults.shortcuts),
            mouse: self.mouse.unwrap_or(defaults.mouse),
        }
    }
}
