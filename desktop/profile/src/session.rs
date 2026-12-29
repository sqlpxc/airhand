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
    pub shortcuts: ShortcutMode,
    pub mouse: MouseMode,
}

impl Default for SessionDefaults {
    fn default() -> Self {
        Self {
            clipboard_sync: true,
            auto_fullscreen: false,
            shortcuts: ShortcutMode::Focused,
            mouse: MouseMode::Auto,
        }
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
