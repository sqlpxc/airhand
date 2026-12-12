//! Linux Wayland 被控端入口：后端自动探测与调度。
//!
//! 按合成器能力自动选择最优路线：
//! 1. **Wayland 原生扩展**（[`wlr`]：Hyprland、Sway、Labwc、River、Wayfire 等）：
//!    `zwlr_screencopy_manager_v1` 采集 + `zwlr_virtual_pointer_manager_v1` / `zwp_virtual_keyboard_manager_v1` 注入，
//!    无需弹窗确认即可无人值守远控与多屏切换；
//! 2. **XDG 桌面门户 + PipeWire**（[`portal`] + [`pw`]：GNOME Mutter、KDE KWin、Cosmic 等）：
//!    `org.freedesktop.portal.RemoteDesktop` + `ScreenCast` 联合会话，配合 `persist_mode = 2` 与 `config.toml` 保存的
//!    `wayland_restore_token`，首次在本机确认后后续连接静默恢复；
//! 3. **回退**：若合成器只提供 `ScreenCast` 门户而没有 `RemoteDesktop`，输入优先走 `wlr` 虚拟设备或 `/dev/uinput`；
//!    只有在 Wayland 会话里连上述两种采集都不可用、被迫退回 XWayland 的 X11 采集时，才向控制端发送 [`Notice::Wayland`]。

pub(crate) mod portal;
pub(crate) mod pw;
pub(crate) mod wlr;

use std::fmt;
use std::sync::OnceLock;

use airhand_proto::session::{DisplayInfo, Notice};
use anyhow::Result;
use tracing::info;

use crate::host::capture::Capturer;

/// Wayland 桌面门户正在等待本机用户点"共享"或已被拒绝：由会话通过 `Notice::MissingPermissions` 提示控制端，不算采集故障。
#[derive(Debug)]
pub struct PermissionDenied(pub &'static str);

impl fmt::Display for PermissionDenied {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for PermissionDenied {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureBackend {
    Wlr,
    Portal,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputBackend {
    Wlr,
    Portal,
    Uinput,
    None,
}

#[derive(Debug, Clone, Copy)]
pub struct Detected {
    pub capture: CaptureBackend,
    pub input: InputBackend,
    pub data_control: bool,
}

/// 当前进程是否处于目标 Wayland 会话中。
///
/// 注意：若 `WAYLAND_DISPLAY` 被显式设为空字符串（例如 `linux-test.sh` 在虚拟屏幕 `Xvfb` 上跑测试），
/// 即使外层终端继承了 `XDG_SESSION_TYPE=wayland` 也视为 X11 目标，不连接宿主的 Wayland 合成器。
pub fn is_session() -> bool {
    if let Some(v) = std::env::var_os("WAYLAND_DISPLAY") {
        return !v.is_empty();
    }
    std::env::var("XDG_SESSION_TYPE").is_ok_and(|v| v.eq_ignore_ascii_case("wayland"))
        && wlr::connect().is_ok()
}

pub fn detect() -> &'static Detected {
    static DETECTED: OnceLock<Detected> = OnceLock::new();
    DETECTED.get_or_init(|| {
        if !is_session() {
            return Detected {
                capture: CaptureBackend::None,
                input: InputBackend::None,
                data_control: false,
            };
        }
        let wlr_caps = wlr::probe().unwrap_or_default();
        let need_portal =
            !wlr_caps.screencopy || !(wlr_caps.virtual_pointer && wlr_caps.virtual_keyboard);
        let portal_caps = if need_portal {
            portal::probe()
        } else {
            portal::PortalCapabilities::default()
        };

        let capture = if wlr_caps.screencopy {
            CaptureBackend::Wlr
        } else if portal_caps.has_screencast() {
            CaptureBackend::Portal
        } else {
            CaptureBackend::None
        };

        let input = if wlr_caps.virtual_pointer && wlr_caps.virtual_keyboard {
            InputBackend::Wlr
        } else if portal_caps.has_remote_desktop() && portal_caps.has_screencast() {
            InputBackend::Portal
        } else if crate::host::input::uinput_available() {
            InputBackend::Uinput
        } else {
            InputBackend::None
        };

        info!(
            ?capture,
            ?input,
            data_control = wlr_caps.data_control,
            "Wayland host capabilities detected"
        );
        Detected {
            capture,
            input,
            data_control: wlr_caps.data_control,
        }
    })
}

/// Wayland 原生或门户采集是否可用（为 `false` 时退回 X11 / XWayland）
pub fn active() -> bool {
    is_session() && detect().capture != CaptureBackend::None
}

/// 采集器是否由合成器在采集阶段按需把光标画进画面（与 macOS ScreenCaptureKit 相同：要带光标与不要带光标各开一路）
pub fn uses_system_cursor() -> bool {
    is_session() && detect().capture == CaptureBackend::Wlr
}

pub fn displays() -> Result<Vec<DisplayInfo>> {
    match detect().capture {
        CaptureBackend::Wlr => wlr::displays(),
        CaptureBackend::Portal => {
            // Keep output indices stable when the portal shares only some monitors.
            if let Ok(outputs) = wlr::displays()
                && !outputs.is_empty()
            {
                return Ok(outputs);
            }
            if let Some(sess) = portal::current_session() {
                let ds = sess.displays();
                if !ds.is_empty() {
                    return Ok(ds);
                }
            }
            // 门户尚未打开或正在等待本机用户点"共享"：先用核心 wl_output 列出显示器，避免阻塞握手
            wlr::displays()
        }
        CaptureBackend::None => crate::host::x11::displays(),
    }
}

pub fn open_capturer(index: u8, shows_cursor: bool) -> Result<Box<dyn Capturer>> {
    match detect().capture {
        CaptureBackend::Wlr => Ok(Box::new(wlr::WlrCapturer::open(index, shows_cursor)?)),
        CaptureBackend::Portal => Ok(Box::new(pw::PortalCapturer::open(
            index,
            detect().input == InputBackend::Portal,
        )?)),
        CaptureBackend::None => anyhow::bail!("Wayland capture is unavailable"),
    }
}

/// Wayland 被控端缺少的授权：`(屏幕共享, 键鼠控制)`，`true` 表示缺少
pub fn missing_permissions() -> (bool, bool) {
    if !active() {
        return (false, false);
    }
    match detect().capture {
        CaptureBackend::Portal => {
            let local_input = matches!(detect().input, InputBackend::Wlr | InputBackend::Uinput);
            let (screen, input) = portal::missing_permissions(local_input);
            (screen, input || detect().input == InputBackend::None)
        }
        CaptureBackend::Wlr => match detect().input {
            InputBackend::Portal => (false, portal::missing_permissions(false).1),
            InputBackend::None => (false, true),
            _ => (false, false),
        },
        CaptureBackend::None => (false, false),
    }
}

/// 被控端环境提示：Wayland 原生或门户采集可用时不提示；只有退回 XWayland（只能采集 X11 窗口）时才提示 `Notice::Wayland`
pub fn environment_notice() -> Option<Notice> {
    if active() {
        return None;
    }
    let xwayland = crate::host::x11::X11::connect().is_ok_and(|x| x.has_extension("XWAYLAND"));
    (is_session() || xwayland).then_some(Notice::Wayland)
}

pub fn session_started(session_id: u64) {
    if is_session()
        && (detect().capture == CaptureBackend::Portal || detect().input == InputBackend::Portal)
    {
        portal::session_started(session_id);
    }
}

pub fn session_ended(session_id: u64, clean: bool) {
    if is_session()
        && (detect().capture == CaptureBackend::Portal || detect().input == InputBackend::Portal)
    {
        portal::session_ended(session_id, clean);
    }
}

/// 跟踪一个桌面远控会话在 Wayland 门户里的生命周期（纯终端会话不启用，不触发屏幕共享弹窗）。
struct ActiveSession {
    session_id: u64,
    ended: bool,
}

impl Drop for ActiveSession {
    fn drop(&mut self) {
        if !self.ended {
            session_ended(self.session_id, false);
        }
    }
}

#[derive(Clone, Default)]
pub struct SessionSlot(std::sync::Arc<std::sync::Mutex<Option<ActiveSession>>>);

impl SessionSlot {
    pub fn activate(&self, session_id: u64) {
        let mut g = self.0.lock().unwrap();
        if g.is_none() {
            session_started(session_id);
            *g = Some(ActiveSession {
                session_id,
                ended: false,
            });
        }
    }

    pub fn end(&self, clean: bool) {
        if let Some(mut s) = self.0.lock().unwrap().take() {
            s.ended = true;
            session_ended(s.session_id, clean);
        }
    }
}

pub fn inhibit_idle(reason: &str) -> Option<portal::IdleInhibit> {
    portal::inhibit_idle(reason)
}
