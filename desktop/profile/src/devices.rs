//! 桌面控制端的设备记录和校验。账户级 `profile.dat` 由 [`crate::Profile`] 维护。

use std::collections::HashMap;

use airhand_link::lan;
use airhand_proto::handshake::{ExtensionPosition, ExtensionResolution, RoutePolicy};
use airhand_proto::session::{
    QualitySettings, VirtualDisplaySettings, VirtualMonitor, valid_virtual_layout,
};
use airhand_proto::signal::ResumeToken;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

#[cfg(test)]
mod tests;

/// 每个账户最多保存多少台（控制台也按这个数截断）
pub const MAX_DEVICES: usize = 50;
/// 整理前允许的原始记录数（可能有重复项）。
pub(super) const MAX_DEVICE_RECORDS: usize = 200;
/// 名称等文字的长度上限（字符）
const MAX_TEXT: usize = 200;

/// 一台设备。`code` 是不带分隔符的 6 位数字，或局域网设备的规范 IP:端口。
#[derive(Serialize, Deserialize, Clone, Default, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Device {
    /// 中转服务器地址或独立的 `lan` 命名空间。主机公钥只属于这个 (server, code)。
    pub server: String,
    pub code: String,
    /// 用户起的名字（为空时显示对方的设备名）
    pub alias: Option<String>,
    /// 对方的设备名
    pub name: String,
    pub os: String,
    /// 重连凭证：对方不在线时等它上线，不算猜码
    // Unpaired records explicitly store null. Missing credential fields are
    // not a valid way to forget a saved key or token.
    #[serde(deserialize_with = "Option::deserialize")]
    pub resume: Option<ResumeToken>,
    /// 对方的端到端加密公钥（64 位十六进制）
    #[serde(deserialize_with = "Option::deserialize")]
    pub host_key: Option<String>,
    /// 最后一次连接的时间（Unix 毫秒）
    pub last_used: i64,
    /// 上次用的画质
    pub quality: Option<QualitySettings>,
    /// 仅用于已有配置和 v1 备份的往返校验；不会授权会话锁定鼠标。
    pub mouse: Option<String>,
    pub swap_ctrl_command: bool,
    /// 新建远程桌面时请求防窥，不保存会话中临时切换的状态。
    pub auto_privacy: bool,
    /// 新建远程桌面时请求静音对方的默认输出，与本机播放无关。
    pub auto_host_mute: bool,
    pub view_style: Option<ViewStyle>,
    /// 普通桌面的虚拟屏请求。Windows 读回的实际值、扩展屏的握手尺寸都不保存在这里。
    pub virtual_display: Option<VirtualDisplaySettings>,
    pub virtual_layout: Vec<VirtualMonitor>,
    pub connection: ConnectionPreferences,
    /// Kept separate from the quick-connect draft and legacy `mouse` string.
    #[serde(default, skip_serializing_if = "crate::SessionOverrides::is_empty")]
    pub session: crate::SessionOverrides,
}

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ConnectionPreferences {
    pub route: Option<RoutePolicy>,
    #[serde(deserialize_with = "read_sound")]
    pub sound: bool,
    pub extension: ExtensionSize,
    pub position: ExtensionPosition,
    /// Only new connections opt into window sizing. A saved cap without this
    /// field was a fixed choice, including zero (native resolution).
    #[serde(
        default,
        rename = "autoResolution",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub auto_resolution: bool,
}

impl Default for ConnectionPreferences {
    fn default() -> Self {
        Self {
            route: None,
            sound: true,
            extension: Default::default(),
            position: Default::default(),
            auto_resolution: true,
        }
    }
}

// A null preference is an unset choice, not a reference to another setting.
fn read_sound<'de, D: serde::Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    Ok(Option::deserialize(d)?.unwrap_or(ConnectionPreferences::default().sound))
}

/// Physical display resolution is independent of the video bitrate and scale.
#[derive(Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
pub enum ExtensionSize {
    #[default]
    FullHd,
    QuadHd,
    UltraHd,
    Portrait,
}

impl ExtensionSize {
    pub fn resolution(self) -> ExtensionResolution {
        let (width, height) = match self {
            Self::FullHd => (1920, 1080),
            Self::QuadHd => (2560, 1440),
            Self::UltraHd => (3840, 2160),
            Self::Portrait => (1080, 1920),
        };
        ExtensionResolution { width, height }
    }
}

impl Device {
    pub fn is_lan(&self) -> bool {
        self.server == lan::NAMESPACE
    }

    /// Device addresses must already be canonical before looking up or
    /// presenting a pinned key. Relay resume tokens never belong on LAN.
    pub fn valid_target(&self) -> bool {
        if self.is_lan() {
            self.resume.is_none()
                && lan::parse_address(&self.code).is_ok_and(|a| a.to_string() == self.code)
        } else {
            valid_code(&self.code)
        }
    }

    /// SessionInfo groups the digits of relay codes, but always returns
    /// the full numeric endpoint (including the port) for LAN.
    pub fn matches_session_code(&self, code: &str) -> bool {
        self.valid_target()
            && if self.is_lan() {
                self.code == code
            } else {
                airhand_proto::parse_code(code).is_some_and(|n| n.to_string() == self.code)
            }
    }

    /// A control code is only unique within its relay. This locates a saved
    /// record; it does not authenticate the peer or replace a host-key check.
    pub fn matches_target(&self, server: &str, code: &str) -> bool {
        self.server == server && self.code == code
    }

    pub fn same_target(&self, other: &Self) -> bool {
        self.matches_target(&other.server, &other.code)
    }

    /// Alias, remote computer name, LAN address or grouped control code.
    pub fn title(&self) -> String {
        for label in [self.alias.as_deref().unwrap_or_default(), &self.name] {
            if !label.trim().is_empty() {
                return label.trim().to_owned();
            }
        }
        if self.is_lan() {
            self.code.clone()
        } else if valid_code(&self.code) {
            format!("{} {}", &self.code[..3], &self.code[3..])
        } else {
            String::new()
        }
    }
}

// 控制码和重连凭证不能出现在日志里；别名、设备名也可能含有控制码。
impl std::fmt::Debug for Device {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Device")
            .field("server", &self.server)
            .field("has_resume", &self.resume.is_some())
            .field("has_host_key", &self.host_key.is_some())
            .finish_non_exhaustive()
    }
}

/// Display in the window, independently of the encoder's resolution cap.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ViewStyle {
    #[default]
    LocalFit,
    Native,
}

fn custom_display(settings: &VirtualDisplaySettings) -> bool {
    settings.valid() && *settings != VirtualDisplaySettings::default()
}

/// 自动模式不另存值。
fn mouse_mode(s: &str) -> Option<&'static str> {
    match s.trim() {
        "desktop" => Some("desktop"),
        "game" => Some("game"),
        _ => None,
    }
}

/// 6 位数字、不以 0 开头（与 airhand_proto::parse_code 相同）
pub fn valid_code(code: &str) -> bool {
    code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit()) && !code.starts_with('0')
}

fn clip(s: &str) -> String {
    s.trim().chars().take(MAX_TEXT).collect()
}

/// 先校验全部凭证（包括将被去重或截断的记录），每个目标只保留最近的一条。
pub(super) fn checked(mut list: Vec<Device>) -> Result<Vec<Device>> {
    list.sort_by_key(|d| std::cmp::Reverse(d.last_used));
    let mut keys = HashMap::new();
    let mut saved = Vec::new();
    for mut d in list {
        if d.is_lan() {
            ensure!(d.resume.is_none(), "LAN device cannot have a relay token");
            d.code = lan::parse_address(&d.code)?.to_string();
            d.connection.route = None;
        } else {
            d.server = crate::address(&d.server)?;
            ensure!(valid_code(&d.code), "invalid saved device code");
        }
        if let Some(key) = &mut d.host_key {
            ensure!(
                key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()),
                "invalid saved host key"
            );
            key.make_ascii_lowercase();
        }
        let target = (d.server.clone(), d.code.clone());
        if let Some(previous) = keys.insert(target, d.host_key.clone()) {
            ensure!(previous == d.host_key, "conflicting saved host keys");
            continue;
        }
        if saved.len() == MAX_DEVICES {
            continue;
        }
        if let Some(q) = &mut d.quality {
            *q = q.sanitized();
            q.draw_cursor = false;
            q.video_paused = false;
            q.riv_video_mask = 0;
        }
        d.name = clip(&d.name);
        d.os = clip(&d.os);
        d.alias = d.alias.as_deref().map(clip).filter(|a| !a.is_empty());
        d.mouse = d.mouse.as_deref().and_then(mouse_mode).map(Into::into);
        d.virtual_display = d.virtual_display.filter(custom_display);
        if !valid_virtual_layout(&d.virtual_layout) {
            d.virtual_layout.clear();
        }
        saved.push(d);
    }
    Ok(saved)
}
