//! Wayland 原生协议后端（wlroots / Hyprland / Sway / Labwc / River / Wayfire 等合成器）。
//!
//! * **显示器枚举**（[`outputs`] / [`displays`]）：基于核心协议 `wl_output` 与 `zxdg_output_manager_v1`
//!   （所有 Wayland 合成器通用，包括 GNOME 与 KDE，无需弹窗授权即可瞬间列出显示器物理分辨率、逻辑位置与旋转方向）；
//! * **屏幕采集**（[`WlrCapturer`]）：基于 `zwlr_screencopy_manager_v1`（v1–v3）与 `wl_shm` 共享内存（memfd），
//!   首帧立即采集，后续帧通过 `copy_with_damage` 在合成器侧等待屏幕变化，桌面静止时零开销；
//!   支持 8 位（`XRGB8888` / `ARGB8888` / `XBGR8888` / `ABGR8888`）与 10 位（`XRGB2101010` / `XBGR2101010` 等）
//!   像素格式，以及 OpenGL 渲染器的 `Y_INVERT` 垂直翻转；
//! * **输入注入**（[`WlrInput`]）：基于 `zwlr_virtual_pointer_manager_v1`（v2 按目标 `wl_output` 绑定绝对坐标，
//!   不受多屏分数缩放影响；v1 按全局逻辑桌面范围映射）与 `zwp_virtual_keyboard_manager_v1`（复用当前座位的 XKB 键表
//!   注入物理 evdev 键码并同步修饰键状态；输入任意 Unicode 文字时用临时虚拟键盘动态生成最小 XKB 键表，不改动用户布局）；
//! * **剪贴板监听**（[`watch_clipboard`]）：基于 `ext_data_control_manager_v1` / `zwlr_data_control_manager_v1`
//!   监听原生 Wayland 剪贴板变化。

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io::Write as _;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use airhand_proto::session::{CursorVisibility, DisplayInfo, MouseButton};
use anyhow::{Context, Result, anyhow, bail};
use wayland_client::protocol::{
    wl_buffer, wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1, ext_data_control_manager_v1, ext_data_control_offer_v1,
};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1, zwp_virtual_keyboard_v1,
};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1, zwlr_data_control_manager_v1, zwlr_data_control_offer_v1,
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1, zwlr_screencopy_manager_v1,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1, zwlr_virtual_pointer_v1,
};

use crate::host::capture::{CaptureUpdate, Capturer, FramePool};

/// Linux `input-event-codes.h` 鼠标按键码
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
const BTN_SIDE: u32 = 0x113;
const BTN_EXTRA: u32 = 0x114;

/// 滚轮：120 = 一格
const WHEEL_STEP: i32 = 120;

/// XKB v1 标准修饰键位（X11 / XKB 规范固定顺序：Shift, Lock, Control, Mod1..Mod5）
const XKB_MOD_SHIFT: u32 = 1 << 0;
const XKB_MOD_CAPS: u32 = 1 << 1;
const XKB_MOD_CTRL: u32 = 1 << 2;
const XKB_MOD_ALT: u32 = 1 << 3;
const XKB_MOD_NUM: u32 = 1 << 4;
const XKB_MOD_SUPER: u32 = 1 << 6;
const XKB_MOD_ALTGR: u32 = 1 << 7;

/// 无物理键盘连接时的兜底美式 XKB 键表（保证 `zwp_virtual_keyboard_v1` 始终能完成初始化）
const FALLBACK_US_KEYMAP: &str = r#"xkb_keymap {
xkb_keycodes "evdev" {
    minimum = 8;
    maximum = 255;
    <ESC> = 9; <AE01> = 10; <AE02> = 11; <AE03> = 12; <AE04> = 13; <AE05> = 14;
    <AE06> = 15; <AE07> = 16; <AE08> = 17; <AE09> = 18; <AE10> = 19; <AE11> = 20;
    <AE12> = 21; <BKSP> = 22; <TAB> = 23; <AD01> = 24; <AD02> = 25; <AD03> = 26;
    <AD04> = 27; <AD05> = 28; <AD06> = 29; <AD07> = 30; <AD08> = 31; <AD09> = 32;
    <AD10> = 33; <AD11> = 34; <AD12> = 35; <RTRN> = 36; <LCTL> = 37; <AC01> = 38;
    <AC02> = 39; <AC03> = 40; <AC04> = 41; <AC05> = 42; <AC06> = 43; <AC07> = 44;
    <AC08> = 45; <AC09> = 46; <AC10> = 47; <AC11> = 48; <TLDE> = 49; <LFSH> = 50;
    <BKSL> = 51; <AB01> = 52; <AB02> = 53; <AB03> = 54; <AB04> = 55; <AB05> = 56;
    <AB06> = 57; <AB07> = 58; <AB08> = 59; <AB09> = 60; <AB10> = 61; <RTSH> = 62;
    <KPMU> = 63; <LALT> = 64; <SPCE> = 65; <CAPS> = 66; <FK01> = 67; <FK02> = 68;
    <FK03> = 69; <FK04> = 70; <FK05> = 71; <FK06> = 72; <FK07> = 73; <FK08> = 74;
    <FK09> = 75; <FK10> = 76; <NMLK> = 77; <SCLK> = 78; <FK11> = 95; <FK12> = 96;
    <KPEN> = 104; <RCTL> = 105; <KPDV> = 106; <RALT> = 108; <HOME> = 110; <UP> = 111;
    <PGUP> = 112; <LEFT> = 113; <RGHT> = 114; <END> = 115; <DOWN> = 116; <PGDN> = 117;
    <INS> = 118; <DELE> = 119; <LWIN> = 133; <RWIN> = 134; <COMP> = 135;
};
xkb_types "minimal" {
    virtual_modifiers NumLock,Alt,Super,LevelThree;
    type "ONE_LEVEL" { modifiers= none; level_name[Level1]= "Any"; };
    type "TWO_LEVEL" { modifiers= Shift; map[Shift]= Level2; level_name[Level1]= "Base"; level_name[Level2]= "Shift"; };
    type "ALPHABETIC" { modifiers= Shift+Lock; map[Shift]= Level2; map[Lock]= Level2; level_name[Level1]= "Base"; level_name[Level2]= "Caps"; };
};
xkb_compatibility "minimal" {
    virtual_modifiers NumLock,Alt,Super,LevelThree;
    interpret Shift_L { action= SetMods(modifiers=Shift); };
    interpret Shift_R { action= SetMods(modifiers=Shift); };
    interpret Control_L { action= SetMods(modifiers=Control); };
    interpret Control_R { action= SetMods(modifiers=Control); };
    interpret Alt_L { action= SetMods(modifiers=Mod1); };
    interpret Alt_R { action= SetMods(modifiers=Mod1); };
    interpret Super_L { action= SetMods(modifiers=Mod4); };
    interpret Super_R { action= SetMods(modifiers=Mod4); };
    interpret Caps_Lock { action= LockMods(modifiers=Lock); };
};
xkb_symbols "us" {
    name[group1]="English (US)";
    key <ESC>  { [ Escape ] };
    key <AE01> { [ 1, exclam ] };
    key <AE02> { [ 2, at ] };
    key <AE03> { [ 3, numbersign ] };
    key <AE04> { [ 4, dollar ] };
    key <AE05> { [ 5, percent ] };
    key <AE06> { [ 6, asciicircum ] };
    key <AE07> { [ 7, ampersand ] };
    key <AE08> { [ 8, asterisk ] };
    key <AE09> { [ 9, parenleft ] };
    key <AE10> { [ 0, parenright ] };
    key <AE11> { [ minus, underscore ] };
    key <AE12> { [ equal, plus ] };
    key <BKSP> { [ BackSpace ] };
    key <TAB>  { [ Tab ] };
    key <AD01> { [ q, Q ] };
    key <AD02> { [ w, W ] };
    key <AD03> { [ e, E ] };
    key <AD04> { [ r, R ] };
    key <AD05> { [ t, T ] };
    key <AD06> { [ y, Y ] };
    key <AD07> { [ u, U ] };
    key <AD08> { [ i, I ] };
    key <AD09> { [ o, O ] };
    key <AD10> { [ p, P ] };
    key <AD11> { [ bracketleft, braceleft ] };
    key <AD12> { [ bracketright, braceright ] };
    key <RTRN> { [ Return ] };
    key <LCTL> { [ Control_L ] };
    key <AC01> { [ a, A ] };
    key <AC02> { [ s, S ] };
    key <AC03> { [ d, D ] };
    key <AC04> { [ f, F ] };
    key <AC05> { [ g, G ] };
    key <AC06> { [ h, H ] };
    key <AC07> { [ j, J ] };
    key <AC08> { [ k, K ] };
    key <AC09> { [ l, L ] };
    key <AC10> { [ semicolon, colon ] };
    key <AC11> { [ apostrophe, quotedbl ] };
    key <TLDE> { [ grave, asciitilde ] };
    key <LFSH> { [ Shift_L ] };
    key <BKSL> { [ backslash, bar ] };
    key <AB01> { [ z, Z ] };
    key <AB02> { [ x, X ] };
    key <AB03> { [ c, C ] };
    key <AB04> { [ v, V ] };
    key <AB05> { [ b, B ] };
    key <AB06> { [ n, N ] };
    key <AB07> { [ m, M ] };
    key <AB08> { [ comma, less ] };
    key <AB09> { [ period, greater ] };
    key <AB10> { [ slash, question ] };
    key <RTSH> { [ Shift_R ] };
    key <LALT> { [ Alt_L ] };
    key <SPCE> { [ space ] };
    key <CAPS> { [ Caps_Lock ] };
    key <RCTL> { [ Control_R ] };
    key <RALT> { [ Alt_R ] };
    key <HOME> { [ Home ] };
    key <UP>   { [ Up ] };
    key <PGUP> { [ Prior ] };
    key <LEFT> { [ Left ] };
    key <RGHT> { [ Right ] };
    key <END>  { [ End ] };
    key <DOWN> { [ Down ] };
    key <PGDN> { [ Next ] };
    key <INS>  { [ Insert ] };
    key <DELE> { [ Delete ] };
    key <LWIN> { [ Super_L ] };
    key <RWIN> { [ Super_R ] };
    modifier_map Shift { <LFSH>, <RTSH> };
    modifier_map Lock { <CAPS> };
    modifier_map Control { <LCTL>, <RCTL> };
    modifier_map Mod1 { <LALT>, <RALT> };
    modifier_map Mod4 { <LWIN>, <RWIN> };
};
};
"#;

/// 当前 Wayland 合成器支持的扩展能力
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub screencopy: bool,
    pub virtual_pointer: bool,
    pub virtual_keyboard: bool,
    pub data_control: bool,
}

/// 连接 Wayland 合成器。若 `WAYLAND_DISPLAY` 被显式设为空字符串（例如 `linux-test.sh` 在 Xvfb 上跑测试），则拒绝连接。
pub fn connect() -> Result<Connection> {
    if let Some(v) = std::env::var_os("WAYLAND_DISPLAY")
        && v.is_empty()
    {
        bail!("WAYLAND_DISPLAY is explicitly empty");
    }
    Connection::connect_to_env().context("can't connect to the Wayland compositor")
}

/// 探测合成器公开的全局接口
pub fn probe() -> Result<Capabilities> {
    let conn = connect()?;
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    let mut state = ProbeState::default();
    conn.display().get_registry(&qh, ());
    queue
        .roundtrip(&mut state)
        .context("Wayland registry roundtrip failed")?;
    Ok(Capabilities {
        screencopy: state.shm && state.screencopy,
        virtual_pointer: state.virtual_pointer,
        virtual_keyboard: state.virtual_keyboard && state.seat,
        data_control: state.data_control && state.seat,
    })
}

#[derive(Default)]
struct ProbeState {
    shm: bool,
    seat: bool,
    screencopy: bool,
    virtual_pointer: bool,
    virtual_keyboard: bool,
    data_control: bool,
}

impl Dispatch<wl_registry::WlRegistry, ()> for ProbeState {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { interface, .. } = event {
            match interface.as_str() {
                "wl_shm" => state.shm = true,
                "wl_seat" => state.seat = true,
                "zwlr_screencopy_manager_v1" => state.screencopy = true,
                "zwlr_virtual_pointer_manager_v1" => state.virtual_pointer = true,
                "zwp_virtual_keyboard_manager_v1" => state.virtual_keyboard = true,
                "ext_data_control_manager_v1" | "zwlr_data_control_manager_v1" => {
                    state.data_control = true;
                }
                _ => {}
            }
        }
    }
}

// ───────────────────────────── 显示器枚举 ─────────────────────────────

/// Wayland 输出设备的物理像素与逻辑布局信息
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputInfo {
    pub global_name: u32,
    pub name: String,
    /// 逻辑桌面坐标（`zxdg_output_v1` 优先，退回 `wl_output.geometry`）
    pub x: i32,
    pub y: i32,
    /// 旋转后的物理像素宽高
    pub width: u32,
    pub height: u32,
    /// 逻辑宽高（与桌面门户流和全局虚拟指针范围一致）
    pub logical_width: u32,
    pub logical_height: u32,
    pub primary: bool,
}

#[derive(Default)]
struct RawOutput {
    global_name: u32,
    wl: Option<wl_output::WlOutput>,
    xdg: Option<zxdg_output_v1::ZxdgOutputV1>,
    name: String,
    description: String,
    geom_x: i32,
    geom_y: i32,
    transform: Option<wl_output::Transform>,
    mode_w: i32,
    mode_h: i32,
    scale: i32,
    xdg_x: Option<i32>,
    xdg_y: Option<i32>,
    xdg_w: Option<i32>,
    xdg_h: Option<i32>,
    xdg_name: Option<String>,
}

impl RawOutput {
    fn to_info(&self) -> Option<OutputInfo> {
        let scale = self.scale.max(1);
        let rotated = matches!(
            self.transform,
            Some(
                wl_output::Transform::_90
                    | wl_output::Transform::_270
                    | wl_output::Transform::Flipped90
                    | wl_output::Transform::Flipped270
            )
        );
        let (phys_w, phys_h) = if self.mode_w > 0 && self.mode_h > 0 {
            if rotated {
                (self.mode_h as u32, self.mode_w as u32)
            } else {
                (self.mode_w as u32, self.mode_h as u32)
            }
        } else if let (Some(lw), Some(lh)) = (self.xdg_w, self.xdg_h)
            && lw > 0
            && lh > 0
        {
            ((lw * scale) as u32, (lh * scale) as u32)
        } else {
            return None;
        };
        let (lw, lh) = match (self.xdg_w, self.xdg_h) {
            (Some(w), Some(h)) if w > 0 && h > 0 => (w as u32, h as u32),
            _ => (
                (phys_w / scale as u32).max(1),
                (phys_h / scale as u32).max(1),
            ),
        };
        let x = self.xdg_x.unwrap_or(self.geom_x);
        let y = self.xdg_y.unwrap_or(self.geom_y);
        let name = self
            .xdg_name
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| (!self.name.is_empty()).then_some(self.name.as_str()))
            .or_else(|| (!self.description.is_empty()).then_some(self.description.as_str()))
            .map(str::to_owned)
            .unwrap_or_else(|| format!("Wayland-{}", self.global_name));
        Some(OutputInfo {
            global_name: self.global_name,
            name,
            x,
            y,
            width: phys_w,
            height: phys_h,
            logical_width: lw,
            logical_height: lh,
            primary: false,
        })
    }
}

/// 排序输出并标记主显示器（原点 `(0, 0)` 处的显示器优先作为主显示器，其余按从左到右、从上到下排列）
fn finalize_outputs(mut list: Vec<OutputInfo>) -> Vec<OutputInfo> {
    if let Some(p) = list.iter_mut().find(|o| o.x == 0 && o.y == 0) {
        p.primary = true;
    }
    list.sort_by(|a, b| (!a.primary, a.x, a.y, &a.name).cmp(&(!b.primary, b.x, b.y, &b.name)));
    if let Some(first) = list.first_mut()
        && !first.primary
    {
        first.primary = true;
    }
    list
}

#[derive(Default)]
struct EnumState {
    xdg_mgr: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    outputs: Vec<RawOutput>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for EnumState {
    fn event(
        state: &mut Self,
        reg: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_output" => {
                    let wl = reg.bind::<wl_output::WlOutput, _, _>(name, version.min(4), qh, name);
                    state.outputs.push(RawOutput {
                        global_name: name,
                        wl: Some(wl),
                        scale: 1,
                        ..Default::default()
                    });
                }
                "zxdg_output_manager_v1" => {
                    state.xdg_mgr = Some(
                        reg.bind::<zxdg_output_manager_v1::ZxdgOutputManagerV1, _, _>(
                            name,
                            version.min(3),
                            qh,
                            (),
                        ),
                    );
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<zxdg_output_manager_v1::ZxdgOutputManagerV1, ()> for EnumState {
    fn event(
        _: &mut Self,
        _: &zxdg_output_manager_v1::ZxdgOutputManagerV1,
        _: zxdg_output_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_output::WlOutput, u32> for EnumState {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        global_name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(out) = state
            .outputs
            .iter_mut()
            .find(|o| o.global_name == *global_name)
        else {
            return;
        };
        match event {
            wl_output::Event::Geometry {
                x, y, transform, ..
            } => {
                out.geom_x = x;
                out.geom_y = y;
                if let WEnum::Value(t) = transform {
                    out.transform = Some(t);
                }
            }
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                ..
            } => {
                if flags.contains(wl_output::Mode::Current) || (out.mode_w == 0 && out.mode_h == 0)
                {
                    out.mode_w = width;
                    out.mode_h = height;
                }
            }
            wl_output::Event::Scale { factor } => out.scale = factor.max(1),
            wl_output::Event::Name { name } => out.name = name,
            wl_output::Event::Description { description } => out.description = description,
            _ => {}
        }
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, u32> for EnumState {
    fn event(
        state: &mut Self,
        _: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        global_name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(out) = state
            .outputs
            .iter_mut()
            .find(|o| o.global_name == *global_name)
        else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                out.xdg_x = Some(x);
                out.xdg_y = Some(y);
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                out.xdg_w = Some(width);
                out.xdg_h = Some(height);
            }
            zxdg_output_v1::Event::Name { name } => out.xdg_name = Some(name),
            zxdg_output_v1::Event::Description { description } if out.description.is_empty() => {
                out.description = description;
            }
            _ => {}
        }
    }
}

/// 枚举当前 Wayland 会话中的所有显示器（所有合成器通用，不触发弹窗）
pub fn outputs() -> Result<Vec<OutputInfo>> {
    let conn = connect()?;
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    let mut state = EnumState::default();
    conn.display().get_registry(&qh, ());
    queue.roundtrip(&mut state)?;
    if let Some(mgr) = &state.xdg_mgr {
        for out in &mut state.outputs {
            if let Some(wl) = &out.wl {
                out.xdg = Some(mgr.get_xdg_output(wl, &qh, out.global_name));
            }
        }
    }
    queue.roundtrip(&mut state)?;
    let list: Vec<OutputInfo> = state
        .outputs
        .iter()
        .filter_map(RawOutput::to_info)
        .collect();
    for out in state.outputs {
        if let Some(xdg) = out.xdg {
            xdg.destroy();
        }
        if let Some(wl) = out.wl
            && wl.version() >= 3
        {
            wl.release();
        }
    }
    if let Some(mgr) = state.xdg_mgr {
        mgr.destroy();
    }
    let _ = conn.flush();
    Ok(finalize_outputs(list))
}

pub fn displays() -> Result<Vec<DisplayInfo>> {
    Ok(outputs()?
        .into_iter()
        .enumerate()
        .map(|(i, o)| DisplayInfo {
            index: i as u8,
            name: o.name,
            x: o.x,
            y: o.y,
            width: o.width,
            height: o.height,
            primary: o.primary,
        })
        .collect())
}

// ───────────────────────────── 屏幕采集（wlr-screencopy） ─────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PixelFmt {
    /// 内存里已经是 `[B, G, R, A/X]`（小端 `ARGB8888` / `XRGB8888`）
    Bgra8 { opaque: bool },
    /// 内存里是 `[R, G, B, A/X]`（小端 `ABGR8888` / `XBGR8888`）
    Rgba8 { opaque: bool },
    /// 小端 32 位 10-bit `(A:2, R:10, G:10, B:10)`（`ARGB2101010` / `XRGB2101010`）
    Rgb10,
    /// 小端 32 位 10-bit `(A:2, B:10, G:10, R:10)`（`ABGR2101010` / `XBGR2101010`）
    Bgr10,
}

impl PixelFmt {
    fn from_wl(fmt: wl_shm::Format) -> Option<(Self, u8)> {
        match fmt {
            wl_shm::Format::Xrgb8888 => Some((Self::Bgra8 { opaque: true }, 0)),
            wl_shm::Format::Argb8888 => Some((Self::Bgra8 { opaque: false }, 1)),
            wl_shm::Format::Xbgr8888 => Some((Self::Rgba8 { opaque: true }, 2)),
            wl_shm::Format::Abgr8888 => Some((Self::Rgba8 { opaque: false }, 3)),
            wl_shm::Format::Xrgb2101010 | wl_shm::Format::Argb2101010 => Some((Self::Rgb10, 4)),
            wl_shm::Format::Xbgr2101010 | wl_shm::Format::Abgr2101010 => Some((Self::Bgr10, 5)),
            _ => None,
        }
    }
}

/// 把合成器写进 `wl_shm` 的像素缓冲（可能带行填充、R/B 互换、10-bit 或 `Y_INVERT` 翻转）转为紧密排列的 BGRA。
fn unpack_to_bgra(
    src: &[u8],
    (w, h): (u32, u32),
    stride: usize,
    fmt: PixelFmt,
    y_invert: bool,
    dst: &mut [u8],
) -> Result<()> {
    let (w, h) = (w as usize, h as usize);
    let row_bytes = w * 4;
    if w == 0
        || h == 0
        || stride < row_bytes
        || src.len() < stride * (h - 1) + row_bytes
        || dst.len() < row_bytes * h
    {
        bail!("unexpected screencopy buffer layout");
    }
    for y in 0..h {
        let sy = if y_invert { h - 1 - y } else { y };
        let srow = &src[sy * stride..sy * stride + row_bytes];
        let drow = &mut dst[y * row_bytes..(y + 1) * row_bytes];
        match fmt {
            PixelFmt::Bgra8 { opaque: false } => drow.copy_from_slice(srow),
            PixelFmt::Bgra8 { opaque: true } => {
                drow.copy_from_slice(srow);
                for px in drow.as_chunks_mut::<4>().0 {
                    px[3] = 255;
                }
            }
            PixelFmt::Rgba8 { opaque } => {
                for (s, d) in srow
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(drow.as_chunks_mut::<4>().0)
                {
                    *d = [s[2], s[1], s[0], if opaque { 255 } else { s[3] }];
                }
            }
            PixelFmt::Rgb10 => {
                for (s, d) in srow
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(drow.as_chunks_mut::<4>().0)
                {
                    let v = u32::from_le_bytes(*s);
                    let r = ((v >> 22) & 0xff) as u8;
                    let g = ((v >> 12) & 0xff) as u8;
                    let b = ((v >> 2) & 0xff) as u8;
                    *d = [b, g, r, 255];
                }
            }
            PixelFmt::Bgr10 => {
                for (s, d) in srow
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(drow.as_chunks_mut::<4>().0)
                {
                    let v = u32::from_le_bytes(*s);
                    let b = ((v >> 22) & 0xff) as u8;
                    let g = ((v >> 12) & 0xff) as u8;
                    let r = ((v >> 2) & 0xff) as u8;
                    *d = [b, g, r, 255];
                }
            }
        }
    }
    Ok(())
}

/// 创建匿名共享内存文件描述符（Linux 用 `memfd_create`）
fn create_shm_fd(size: usize) -> Result<OwnedFd> {
    #[cfg(target_os = "linux")]
    unsafe {
        let fd = libc::memfd_create(c"airhand-wayland".as_ptr(), libc::MFD_CLOEXEC);
        if fd < 0 {
            bail!("memfd_create: {}", std::io::Error::last_os_error());
        }
        let fd = OwnedFd::from_raw_fd(fd);
        if libc::ftruncate(fd.as_raw_fd(), size as libc::off_t) != 0 {
            bail!("ftruncate: {}", std::io::Error::last_os_error());
        }
        Ok(fd)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = size;
        bail!("Wayland shared memory is only supported on Linux")
    }
}

struct ShmBuffer {
    pool: wl_shm_pool::WlShmPool,
    buffer: wl_buffer::WlBuffer,
    ptr: *mut u8,
    len: usize,
    format: wl_shm::Format,
    pixel_fmt: PixelFmt,
    width: u32,
    height: u32,
    stride: u32,
}

// 共享内存只在单个采集线程（WlrCapturer）内读写
unsafe impl Send for ShmBuffer {}

impl ShmBuffer {
    fn new(
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<CapState>,
        format: wl_shm::Format,
        pixel_fmt: PixelFmt,
        width: u32,
        height: u32,
        stride: u32,
    ) -> Result<Self> {
        let len = (stride as usize)
            .checked_mul(height as usize)
            .filter(|&n| n > 0)
            .ok_or_else(|| anyhow!("invalid screencopy buffer dimensions"))?;
        let fd = create_shm_fd(len)?;
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            bail!("mmap: {}", std::io::Error::last_os_error());
        }
        let pool = shm.create_pool(fd.as_fd(), len as i32, qh, ());
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            stride as i32,
            format,
            qh,
            (),
        );
        Ok(Self {
            pool,
            buffer,
            ptr: ptr.cast(),
            len,
            format,
            pixel_fmt,
            width,
            height,
            stride,
        })
    }

    fn matches(&self, format: wl_shm::Format, width: u32, height: u32, stride: u32) -> bool {
        self.format == format
            && self.width == width
            && self.height == height
            && self.stride == stride
    }

    fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for ShmBuffer {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
        unsafe {
            libc::munmap(self.ptr.cast(), self.len);
        }
    }
}

#[derive(Clone, Copy)]
struct Offer {
    format: wl_shm::Format,
    pixel_fmt: PixelFmt,
    rank: u8,
    width: u32,
    height: u32,
    stride: u32,
}

#[derive(Default)]
enum FramePhase {
    #[default]
    Idle,
    Negotiating {
        offers: Vec<Offer>,
        with_damage: bool,
    },
    Copying {
        y_invert: bool,
    },
    Ready {
        y_invert: bool,
    },
    Failed(String),
}

#[derive(Default)]
struct CapState {
    shm: Option<wl_shm::WlShm>,
    mgr: Option<zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1>,
    outputs: HashMap<u32, wl_output::WlOutput>,
    target_global: u32,
    layout_changed: bool,
    shm_buf: Option<ShmBuffer>,
    phase: FramePhase,
}

impl CapState {
    fn submit_copy(
        &mut self,
        frame: &zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
        qh: &QueueHandle<Self>,
    ) {
        let FramePhase::Negotiating {
            mut offers,
            with_damage,
        } = std::mem::take(&mut self.phase)
        else {
            return;
        };
        offers.sort_by_key(|o| o.rank);
        let Some(best) = offers.first().copied() else {
            self.phase = FramePhase::Failed("no supported wl_shm pixel format offered".into());
            return;
        };
        let Some(shm) = self.shm.as_ref() else {
            self.phase = FramePhase::Failed("wl_shm global missing".into());
            return;
        };
        let reuse = self
            .shm_buf
            .as_ref()
            .is_some_and(|b| b.matches(best.format, best.width, best.height, best.stride));
        if !reuse {
            match ShmBuffer::new(
                shm,
                qh,
                best.format,
                best.pixel_fmt,
                best.width,
                best.height,
                best.stride,
            ) {
                Ok(b) => self.shm_buf = Some(b),
                Err(e) => {
                    self.phase = FramePhase::Failed(e.to_string());
                    return;
                }
            }
        }
        let buf = &self.shm_buf.as_ref().expect("allocated").buffer;
        self.phase = FramePhase::Copying { y_invert: false };
        if with_damage && frame.version() >= 2 {
            frame.copy_with_damage(buf);
        } else {
            frame.copy(buf);
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for CapState {
    fn event(
        state: &mut Self,
        reg: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "wl_shm" => {
                    state.shm = Some(reg.bind(name, version.min(1), qh, ()));
                }
                "zwlr_screencopy_manager_v1" => {
                    state.mgr = Some(reg.bind(name, version.min(3), qh, ()));
                }
                "wl_output" => {
                    let out = reg.bind(name, version.min(4), qh, name);
                    if state.target_global != 0 {
                        // 采集打开后新插入了显示器
                        state.layout_changed = true;
                    }
                    state.outputs.insert(name, out);
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                if state.outputs.remove(&name).is_some() {
                    state.layout_changed = true;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_shm::WlShm, ()> for CapState {
    fn event(
        _: &mut Self,
        _: &wl_shm::WlShm,
        _: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for CapState {
    fn event(
        _: &mut Self,
        _: &wl_shm_pool::WlShmPool,
        _: wl_shm_pool::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for CapState {
    fn event(
        _: &mut Self,
        _: &wl_buffer::WlBuffer,
        _: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_output::WlOutput, u32> for CapState {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        global_name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if state.target_global == *global_name
            && matches!(
                event,
                wl_output::Event::Mode { .. }
                    | wl_output::Event::Geometry { .. }
                    | wl_output::Event::Scale { .. }
            )
        {
            state.layout_changed = true;
        }
    }
}

impl Dispatch<zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1, ()> for CapState {
    fn event(
        _: &mut Self,
        _: &zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
        _: zwlr_screencopy_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1, ()> for CapState {
    fn event(
        state: &mut Self,
        frame: &zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_screencopy_frame_v1::Event::Buffer {
                format: WEnum::Value(fmt),
                width,
                height,
                stride,
            } => {
                if let FramePhase::Negotiating { offers, .. } = &mut state.phase
                    && let Some((pixel_fmt, rank)) = PixelFmt::from_wl(fmt)
                {
                    offers.push(Offer {
                        format: fmt,
                        pixel_fmt,
                        rank,
                        width,
                        height,
                        stride,
                    });
                }
                if frame.version() < 3 {
                    state.submit_copy(frame, qh);
                }
            }
            zwlr_screencopy_frame_v1::Event::BufferDone => {
                state.submit_copy(frame, qh);
            }
            zwlr_screencopy_frame_v1::Event::Flags {
                flags: WEnum::Value(flags),
            } => {
                if let FramePhase::Copying { y_invert } = &mut state.phase {
                    *y_invert = flags.contains(zwlr_screencopy_frame_v1::Flags::YInvert);
                }
            }
            zwlr_screencopy_frame_v1::Event::Ready { .. } => {
                let y_invert = match state.phase {
                    FramePhase::Copying { y_invert } => y_invert,
                    _ => false,
                };
                state.phase = FramePhase::Ready { y_invert };
            }
            zwlr_screencopy_frame_v1::Event::Failed => {
                state.phase = FramePhase::Failed("compositor screencopy failed".into());
            }
            _ => {}
        }
    }
}

pub struct WlrCapturer {
    conn: Connection,
    queue: EventQueue<CapState>,
    state: CapState,
    index: u8,
    expected: OutputInfo,
    shows_cursor: bool,
    pending: Option<zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1>,
    first: bool,
    last_hash: u64,
    layout_checked: Instant,
}

const LAYOUT_CHECK: Duration = Duration::from_secs(2);

impl WlrCapturer {
    pub fn open(index: u8, shows_cursor: bool) -> Result<Self> {
        let all = outputs()?;
        let expected = all
            .get(index as usize)
            .cloned()
            .ok_or_else(|| anyhow!("display {index} doesn't exist"))?;

        let conn = connect()?;
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        let mut state = CapState::default();
        conn.display().get_registry(&qh, ());
        queue.roundtrip(&mut state)?;
        // 消化绑定 wl_output 时收到的初始 Mode / Geometry 事件，不误判成布局变化
        queue.roundtrip(&mut state)?;
        state.target_global = expected.global_name;
        state.layout_changed = false;

        if state.shm.is_none() {
            bail!("the Wayland compositor doesn't expose wl_shm");
        }
        if state.mgr.is_none() {
            bail!("the Wayland compositor doesn't support zwlr_screencopy_manager_v1");
        }
        if !state.outputs.contains_key(&expected.global_name) {
            bail!("Wayland output {} disappeared", expected.name);
        }

        tracing::info!(
            screen = index,
            output = %expected.name,
            w = expected.width,
            h = expected.height,
            shows_cursor,
            "Wayland wlr-screencopy capture opened"
        );
        Ok(Self {
            conn,
            queue,
            state,
            index,
            expected,
            shows_cursor,
            pending: None,
            first: true,
            last_hash: 0,
            layout_checked: Instant::now(),
        })
    }

    fn start_frame(&mut self, with_damage: bool) -> Result<()> {
        let mgr = self
            .state
            .mgr
            .as_ref()
            .ok_or_else(|| anyhow!("screencopy manager missing"))?;
        let out = self
            .state
            .outputs
            .get(&self.expected.global_name)
            .ok_or_else(|| anyhow!("target wl_output missing"))?;
        let qh = self.queue.handle();
        self.state.phase = FramePhase::Negotiating {
            offers: Vec::new(),
            with_damage,
        };
        let overlay = i32::from(self.shows_cursor);
        self.pending = Some(mgr.capture_output(overlay, out, &qh, ()));
        self.conn.flush().context("lost connection to Wayland")?;
        Ok(())
    }

    fn wait_events(&mut self, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            self.conn.flush().context("lost connection to Wayland")?;
            self.queue
                .dispatch_pending(&mut self.state)
                .context("Wayland dispatch failed")?;
            if matches!(
                self.state.phase,
                FramePhase::Ready { .. } | FramePhase::Failed(_)
            ) || self.state.layout_changed
            {
                return Ok(());
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(());
            }
            let remain = deadline - now;
            if let Some(guard) = self.queue.prepare_read() {
                let fd = guard.connection_fd().as_raw_fd();
                if poll_readable(fd, remain) {
                    if let Err(wayland_client::backend::WaylandError::Io(e)) = guard.read()
                        && e.kind() != std::io::ErrorKind::WouldBlock
                    {
                        bail!("lost connection to Wayland: {e}");
                    }
                }
            }
            self.queue
                .dispatch_pending(&mut self.state)
                .context("Wayland dispatch failed")?;
            if matches!(
                self.state.phase,
                FramePhase::Ready { .. } | FramePhase::Failed(_)
            ) || self.state.layout_changed
            {
                return Ok(());
            }
        }
    }
}

impl Drop for WlrCapturer {
    fn drop(&mut self) {
        if let Some(f) = self.pending.take() {
            f.destroy();
        }
        self.state.shm_buf = None;
        if let Some(mgr) = self.state.mgr.take() {
            mgr.destroy();
        }
        for (_, out) in self.state.outputs.drain() {
            if out.version() >= 3 {
                out.release();
            }
        }
        let _ = self.conn.flush();
    }
}

impl Capturer for WlrCapturer {
    fn next(
        &mut self,
        timeout: Duration,
        pool: &mut FramePool,
        _draw: bool,
    ) -> Result<CaptureUpdate> {
        if self.state.layout_changed || self.layout_checked.elapsed() > LAYOUT_CHECK {
            self.layout_checked = Instant::now();
            if self.state.layout_changed
                || outputs()
                    .ok()
                    .and_then(|l| l.into_iter().nth(self.index as usize))
                    .as_ref()
                    != Some(&self.expected)
            {
                bail!("the display layout or resolution changed");
            }
        }

        let with_damage = !self.first && self.state.mgr.as_ref().is_some_and(|m| m.version() >= 2);
        if self.pending.is_none() {
            self.start_frame(with_damage)?;
        }
        self.wait_events(timeout)?;

        let mut update = CaptureUpdate::default();
        if self.first {
            update.cursor_visibility = Some(CursorVisibility::Shown);
        }

        match std::mem::replace(&mut self.state.phase, FramePhase::Idle) {
            FramePhase::Ready { y_invert } => {
                if let Some(f) = self.pending.take() {
                    f.destroy();
                }
                let captured = Instant::now();
                let sb = self
                    .state
                    .shm_buf
                    .as_ref()
                    .ok_or_else(|| anyhow!("missing screencopy buffer"))?;
                let (w, h) = (sb.width, sb.height);
                let mut frame = pool.checkout(w, h);
                let fm = std::sync::Arc::get_mut(&mut frame).expect("unique frame");
                fm.captured = captured;
                unpack_to_bgra(
                    sb.as_slice(),
                    (w, h),
                    sb.stride as usize,
                    sb.pixel_fmt,
                    y_invert,
                    fm.pixels_mut(),
                )?;
                let changed = if with_damage || self.first {
                    true
                } else {
                    let mut hasher = std::collections::hash_map::DefaultHasher::new();
                    fm.pixels()?.hash(&mut hasher);
                    let hash = hasher.finish();
                    let diff = hash != self.last_hash;
                    self.last_hash = hash;
                    diff
                };
                self.first = false;
                if changed {
                    pool.keep(&frame);
                    if self.shows_cursor {
                        update.drawn = Some(frame.clone());
                    }
                    update.frame = Some(frame);
                }
                // 立即排队下一次带损坏检测的请求：在这帧编码期间发生的画面变化也不会漏掉
                let next_damage = self.state.mgr.as_ref().is_some_and(|m| m.version() >= 2);
                if next_damage {
                    let _ = self.start_frame(true);
                }
            }
            FramePhase::Failed(why) => {
                if let Some(f) = self.pending.take() {
                    f.destroy();
                }
                bail!("Wayland screencopy failed: {why}");
            }
            other => {
                // 仍在等待合成器发现画面变化（超时正常返回空更新）
                self.state.phase = other;
            }
        }
        Ok(update)
    }
}

fn poll_readable(fd: i32, timeout: Duration) -> bool {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
    let r = unsafe { libc::poll(&mut pfd, 1, ms) };
    r > 0 && (pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0
}

// ───────────────────────────── 虚拟键鼠注入（wlr-virtual-pointer + virtual-keyboard） ─────────────────────────────

#[derive(Default)]
struct InputState {
    seat: Option<wl_seat::WlSeat>,
    seat_kb: Option<wl_keyboard::WlKeyboard>,
    ptr_mgr: Option<zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1>,
    kb_mgr: Option<zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1>,
    xdg_mgr: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    outputs: Vec<RawOutput>,
    /// 从当前座位收到的活动 XKB 键表文本（含末尾 NUL 之前的字节）
    seat_keymap: Option<Vec<u8>>,
    seat_locked_mods: u32,
    seat_group: u32,
}

impl Dispatch<wl_registry::WlRegistry, ()> for InputState {
    fn event(
        state: &mut Self,
        reg: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(reg.bind(name, version.min(7), qh, ()));
                }
                "zwlr_virtual_pointer_manager_v1" => {
                    state.ptr_mgr = Some(reg.bind(name, version.min(2), qh, ()));
                }
                "zwp_virtual_keyboard_manager_v1" => {
                    state.kb_mgr = Some(reg.bind(name, version.min(1), qh, ()));
                }
                "zxdg_output_manager_v1" => {
                    state.xdg_mgr = Some(reg.bind(name, version.min(3), qh, ()));
                }
                "wl_output" => {
                    let wl = reg.bind(name, version.min(4), qh, name);
                    let mut out = RawOutput {
                        global_name: name,
                        wl: Some(wl),
                        scale: 1,
                        ..Default::default()
                    };
                    if let Some(mgr) = &state.xdg_mgr
                        && let Some(wl_ref) = &out.wl
                    {
                        out.xdg = Some(mgr.get_xdg_output(wl_ref, qh, name));
                    }
                    state.outputs.push(out);
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(pos) = state.outputs.iter().position(|o| o.global_name == name) {
                    let old = state.outputs.swap_remove(pos);
                    if let Some(xdg) = old.xdg {
                        xdg.destroy();
                    }
                    if let Some(wl) = old.wl
                        && wl.version() >= 3
                    {
                        wl.release();
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for InputState {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
            && caps.contains(wl_seat::Capability::Keyboard)
            && state.seat_kb.is_none()
        {
            state.seat_kb = Some(seat.get_keyboard(qh, ()));
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for InputState {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Keymap {
                format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1),
                fd,
                size,
            } => {
                if let Ok(bytes) = read_keymap_fd(fd.as_fd(), size as usize) {
                    state.seat_keymap = Some(bytes);
                }
            }
            wl_keyboard::Event::Modifiers {
                mods_locked, group, ..
            } => {
                state.seat_locked_mods = mods_locked;
                state.seat_group = group;
            }
            _ => {}
        }
    }
}

impl Dispatch<zxdg_output_manager_v1::ZxdgOutputManagerV1, ()> for InputState {
    fn event(
        _: &mut Self,
        _: &zxdg_output_manager_v1::ZxdgOutputManagerV1,
        _: zxdg_output_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_output::WlOutput, u32> for InputState {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        global_name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(out) = state
            .outputs
            .iter_mut()
            .find(|o| o.global_name == *global_name)
        else {
            return;
        };
        match event {
            wl_output::Event::Geometry {
                x, y, transform, ..
            } => {
                out.geom_x = x;
                out.geom_y = y;
                if let WEnum::Value(t) = transform {
                    out.transform = Some(t);
                }
            }
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                ..
            } => {
                if flags.contains(wl_output::Mode::Current) || (out.mode_w == 0 && out.mode_h == 0)
                {
                    out.mode_w = width;
                    out.mode_h = height;
                }
            }
            wl_output::Event::Scale { factor } => out.scale = factor.max(1),
            wl_output::Event::Name { name } => out.name = name,
            wl_output::Event::Description { description } => out.description = description,
            _ => {}
        }
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, u32> for InputState {
    fn event(
        state: &mut Self,
        _: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        global_name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(out) = state
            .outputs
            .iter_mut()
            .find(|o| o.global_name == *global_name)
        else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                out.xdg_x = Some(x);
                out.xdg_y = Some(y);
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                out.xdg_w = Some(width);
                out.xdg_h = Some(height);
            }
            zxdg_output_v1::Event::Name { name } => out.xdg_name = Some(name),
            _ => {}
        }
    }
}

impl Dispatch<zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1, ()> for InputState {
    fn event(
        _: &mut Self,
        _: &zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
        _: zwlr_virtual_pointer_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1, ()> for InputState {
    fn event(
        _: &mut Self,
        _: &zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
        _: zwlr_virtual_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1, ()> for InputState {
    fn event(
        _: &mut Self,
        _: &zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
        _: zwp_virtual_keyboard_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1, ()> for InputState {
    fn event(
        _: &mut Self,
        _: &zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
        _: zwp_virtual_keyboard_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

fn read_keymap_fd(fd: BorrowedFd<'_>, size: usize) -> Result<Vec<u8>> {
    if size == 0 || size > 4 * 1024 * 1024 {
        bail!("invalid XKB keymap size {size}");
    }
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            size,
            libc::PROT_READ,
            libc::MAP_PRIVATE,
            fd.as_raw_fd(),
            0,
        )
    };
    if ptr == libc::MAP_FAILED {
        bail!("mmap keymap: {}", std::io::Error::last_os_error());
    }
    let slice = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), size) };
    let trimmed_len = slice.iter().position(|&b| b == 0).unwrap_or(size);
    let mut out = Vec::with_capacity(trimmed_len + 1);
    out.extend_from_slice(&slice[..trimmed_len]);
    out.push(0);
    unsafe {
        libc::munmap(ptr, size);
    }
    Ok(out)
}

fn write_keymap_fd(bytes_with_nul: &[u8]) -> Result<(OwnedFd, u32)> {
    let fd = create_shm_fd(bytes_with_nul.len())?;
    let mut file = unsafe { std::fs::File::from_raw_fd(fd.as_raw_fd()) };
    let write_res = file.write_all(bytes_with_nul);
    // 防止 File::drop 关闭仍然归 OwnedFd 持有的描述符
    std::mem::forget(file);
    write_res?;
    Ok((fd, bytes_with_nul.len() as u32))
}

/// evdev 键码对应的 XKB 修饰键掩码：`(按下期间按住的修饰键, 点击切换的锁定修饰键)`
fn evdev_modifier_bits(evdev_code: u16) -> (u32, u32) {
    match evdev_code {
        42 | 54 => (XKB_MOD_SHIFT, 0),           // ShiftLeft / ShiftRight
        29 | 97 => (XKB_MOD_CTRL, 0),            // ControlLeft / ControlRight
        56 => (XKB_MOD_ALT, 0),                  // AltLeft
        100 => (XKB_MOD_ALT | XKB_MOD_ALTGR, 0), // AltRight / AltGr（部分布局映射为 Mod1 或 Mod5，具体以按下物理键为准；只置 Mod1 最稳妥）
        125 | 126 => (XKB_MOD_SUPER, 0),         // MetaLeft / MetaRight
        58 => (0, XKB_MOD_CAPS),                 // CapsLock
        69 => (0, XKB_MOD_NUM),                  // NumLock
        _ => (0, 0),
    }
}

/// 生成一段输入任意 Unicode 文本用的最小 XKB 键表（仿 `wtype`：每个不重复字符分配一个键码 `9..=255`）
fn build_text_keymap(chars: &[char]) -> (Vec<u8>, HashMap<char, u32>) {
    let mut mapping = HashMap::new();
    let mut unique = Vec::new();
    for &ch in chars {
        if let Some(sym) = xkb_keysym_name(ch)
            && !mapping.contains_key(&ch)
            && unique.len() < 240
        {
            let xkb_kc = 9 + unique.len() as u32;
            let evdev_kc = xkb_kc - 8;
            mapping.insert(ch, evdev_kc);
            unique.push((xkb_kc, sym));
        }
    }
    let mut s = String::from(
        "xkb_keymap {\nxkb_keycodes \"airhand\" {\n    minimum = 8;\n    maximum = 255;\n",
    );
    for &(kc, _) in &unique {
        s.push_str(&format!("    <K{kc}> = {kc};\n"));
    }
    s.push_str(
        "};\nxkb_types \"minimal\" {\n    type \"ONE_LEVEL\" { modifiers= none; level_name[Level1]= \"Any\"; };\n};\n\
         xkb_compatibility \"minimal\" {\n    interpret Any+AnyOf(all) { action= NoAction(); };\n};\n\
         xkb_symbols \"airhand\" {\n",
    );
    for (kc, sym) in &unique {
        s.push_str(&format!("    key <K{kc}> {{ [ {sym} ] }};\n"));
    }
    s.push_str("};\n};\n\0");
    (s.into_bytes(), mapping)
}

fn xkb_keysym_name(c: char) -> Option<String> {
    match c {
        '\r' | '\n' => Some("Return".into()),
        '\t' => Some("Tab".into()),
        '\u{8}' => Some("BackSpace".into()),
        c if c.is_control() => None,
        c => Some(format!("U{:04X}", c as u32)),
    }
}

pub fn mouse_button_code(b: MouseButton) -> Option<u32> {
    match b {
        MouseButton::Left => Some(BTN_LEFT),
        MouseButton::Right => Some(BTN_RIGHT),
        MouseButton::Middle => Some(BTN_MIDDLE),
        MouseButton::Back => Some(BTN_SIDE),
        MouseButton::Forward => Some(BTN_EXTRA),
        MouseButton::Unknown(_) => None,
    }
}

pub struct WlrInput {
    conn: Connection,
    queue: EventQueue<InputState>,
    state: InputState,
    started: Instant,
    /// 不绑定具体输出的通用虚拟指针（用于相对移动、点击、滚轮，以及 v1 全局绝对移动）
    pointer: zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
    /// v2 按 `wl_output` global_name 缓存的绝对定位虚拟指针
    output_pointers: HashMap<u32, zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1>,
    keyboard: zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
    depressed_mods: u32,
    locked_mods: u32,
}

impl WlrInput {
    pub fn open() -> Result<Self> {
        let conn = connect()?;
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        let mut state = InputState::default();
        conn.display().get_registry(&qh, ());
        queue.roundtrip(&mut state)?;
        if let Some(mgr) = &state.xdg_mgr {
            for out in &mut state.outputs {
                if out.xdg.is_none()
                    && let Some(wl) = &out.wl
                {
                    out.xdg = Some(mgr.get_xdg_output(wl, &qh, out.global_name));
                }
            }
        }
        // 第二轮收取座位能力与输出信息，第三轮收取 wl_keyboard.keymap
        queue.roundtrip(&mut state)?;
        queue.roundtrip(&mut state)?;

        let ptr_mgr = state
            .ptr_mgr
            .as_ref()
            .ok_or_else(|| anyhow!("compositor doesn't support zwlr_virtual_pointer_manager_v1"))?;
        let kb_mgr = state
            .kb_mgr
            .as_ref()
            .ok_or_else(|| anyhow!("compositor doesn't support zwp_virtual_keyboard_manager_v1"))?;
        let seat = state
            .seat
            .as_ref()
            .ok_or_else(|| anyhow!("Wayland compositor has no wl_seat"))?;

        let pointer = ptr_mgr.create_virtual_pointer(Some(seat), &qh, ());
        let keyboard = kb_mgr.create_virtual_keyboard(seat, &qh, ());

        let keymap_bytes = state.seat_keymap.clone().unwrap_or_else(|| {
            let mut v = FALLBACK_US_KEYMAP.as_bytes().to_vec();
            v.push(0);
            v
        });
        let (fd, size) = write_keymap_fd(&keymap_bytes)?;
        keyboard.keymap(wl_keyboard::KeymapFormat::XkbV1.into(), fd.as_fd(), size);
        let locked_mods = state.seat_locked_mods;
        keyboard.modifiers(0, 0, locked_mods, state.seat_group);
        conn.flush()?;

        Ok(Self {
            conn,
            queue,
            state,
            started: Instant::now(),
            pointer,
            output_pointers: HashMap::new(),
            keyboard,
            depressed_mods: 0,
            locked_mods,
        })
    }

    fn now_ms(&self) -> u32 {
        self.started.elapsed().as_millis() as u32
    }

    pub fn pump(&mut self) -> Result<()> {
        self.conn.flush().context("Wayland connection lost")?;
        if let Some(guard) = self.queue.prepare_read() {
            let fd = guard.connection_fd().as_raw_fd();
            if poll_readable(fd, Duration::ZERO) {
                let _ = guard.read();
            }
        }
        self.queue
            .dispatch_pending(&mut self.state)
            .context("Wayland input dispatch failed")?;
        // 清理已拔掉的显示器对应的虚拟指针
        self.output_pointers.retain(|global, ptr| {
            let alive = self.state.outputs.iter().any(|o| o.global_name == *global);
            if !alive {
                ptr.destroy();
            }
            alive
        });
        Ok(())
    }

    pub fn move_abs(&mut self, display: &DisplayInfo, x: f32, y: f32) -> Result<()> {
        let nx = x.clamp(0.0, 1.0) as f64;
        let ny = y.clamp(0.0, 1.0) as f64;
        let t = self.now_ms();
        let ptr_mgr_ver = self.state.ptr_mgr.as_ref().map_or(1, Proxy::version);

        // v2：直接绑定到目标 wl_output，归一化坐标 [0..65535] 与分数缩放无关
        if ptr_mgr_ver >= 2
            && let Some(target_global) = self.match_output(display)
        {
            if !self.output_pointers.contains_key(&target_global)
                && let (Some(mgr), Some(out)) = (
                    self.state.ptr_mgr.as_ref(),
                    self.state
                        .outputs
                        .iter()
                        .find(|o| o.global_name == target_global)
                        .and_then(|o| o.wl.as_ref()),
                )
            {
                let qh = self.queue.handle();
                let vp = mgr.create_virtual_pointer_with_output(
                    self.state.seat.as_ref(),
                    Some(out),
                    &qh,
                    (),
                );
                self.output_pointers.insert(target_global, vp);
            }
            if let Some(vp) = self.output_pointers.get(&target_global) {
                const EXTENT: u32 = 65_535;
                let px = (nx * EXTENT as f64).round() as u32;
                let py = (ny * EXTENT as f64).round() as u32;
                vp.motion_absolute(t, px.min(EXTENT), py.min(EXTENT), EXTENT, EXTENT);
                vp.frame();
                return Ok(());
            }
        }

        // v1 回退：按所有输出的全局逻辑桌面外接矩形换算
        let infos: Vec<OutputInfo> = self
            .state
            .outputs
            .iter()
            .filter_map(RawOutput::to_info)
            .collect();
        let (min_x, min_y, max_x, max_y, dw, dh, dx, dy) = if !infos.is_empty() {
            let min_x = infos.iter().map(|o| o.x).min().unwrap_or(0);
            let min_y = infos.iter().map(|o| o.y).min().unwrap_or(0);
            let max_x = infos
                .iter()
                .map(|o| o.x + o.logical_width as i32)
                .max()
                .unwrap_or(display.width.max(1) as i32);
            let max_y = infos
                .iter()
                .map(|o| o.y + o.logical_height as i32)
                .max()
                .unwrap_or(display.height.max(1) as i32);
            let matched = infos
                .iter()
                .find(|o| o.name == display.name)
                .or_else(|| infos.get(display.index as usize));
            let (dx, dy, dw, dh) = matched.map_or(
                (
                    display.x,
                    display.y,
                    display.width.max(1),
                    display.height.max(1),
                ),
                |o| (o.x, o.y, o.logical_width.max(1), o.logical_height.max(1)),
            );
            (min_x, min_y, max_x, max_y, dw, dh, dx, dy)
        } else {
            (
                0,
                0,
                (display.x + display.width as i32).max(1),
                (display.y + display.height as i32).max(1),
                display.width.max(1),
                display.height.max(1),
                display.x,
                display.y,
            )
        };
        let ext_w = (max_x - min_x).max(1) as u32;
        let ext_h = (max_y - min_y).max(1) as u32;
        let gx = ((dx - min_x) as f64 + nx * (dw - 1) as f64)
            .round()
            .clamp(0.0, (ext_w - 1) as f64) as u32;
        let gy = ((dy - min_y) as f64 + ny * (dh - 1) as f64)
            .round()
            .clamp(0.0, (ext_h - 1) as f64) as u32;
        self.pointer.motion_absolute(t, gx, gy, ext_w, ext_h);
        self.pointer.frame();
        Ok(())
    }

    fn match_output(&self, display: &DisplayInfo) -> Option<u32> {
        let infos = finalize_outputs(
            self.state
                .outputs
                .iter()
                .filter_map(RawOutput::to_info)
                .collect(),
        );
        infos
            .iter()
            .find(|o| !display.name.is_empty() && o.name == display.name)
            .or_else(|| infos.get(display.index as usize))
            .map(|o| o.global_name)
    }

    pub fn move_rel(&self, dx: i32, dy: i32) {
        self.pointer.motion(self.now_ms(), dx as f64, dy as f64);
        self.pointer.frame();
    }

    pub fn button(&self, button: MouseButton, down: bool) {
        let Some(code) = mouse_button_code(button) else {
            return;
        };
        let st = if down {
            wl_pointer::ButtonState::Pressed
        } else {
            wl_pointer::ButtonState::Released
        };
        self.pointer.button(self.now_ms(), code, st);
        self.pointer.frame();
    }

    /// 注入离散滚轮格数：`vertical_steps > 0` 为向上滚（Wayland 垂直轴负值为向上），`horizontal_steps > 0` 为向右滚
    pub fn scroll_steps(&self, horizontal_steps: i32, vertical_steps: i32) {
        if horizontal_steps == 0 && vertical_steps == 0 {
            return;
        }
        let t = self.now_ms();
        self.pointer.axis_source(wl_pointer::AxisSource::Wheel);
        if vertical_steps != 0 {
            let wl_steps = -vertical_steps;
            self.pointer.axis_discrete(
                t,
                wl_pointer::Axis::VerticalScroll,
                wl_steps as f64 * 15.0,
                wl_steps,
            );
        }
        if horizontal_steps != 0 {
            self.pointer.axis_discrete(
                t,
                wl_pointer::Axis::HorizontalScroll,
                horizontal_steps as f64 * 15.0,
                horizontal_steps,
            );
        }
        self.pointer.frame();
    }

    pub fn key(&mut self, evdev_code: u16, down: bool) {
        let st = if down {
            wl_keyboard::KeyState::Pressed
        } else {
            wl_keyboard::KeyState::Released
        };
        self.keyboard
            .key(self.now_ms(), evdev_code as u32, st.into());
        let (dep_bit, lock_bit) = match evdev_code {
            // AltRight 只按常规 Mod1 同步（若用户布局把它映射成 ISO_Level3_Shift，物理 key 事件已交由合成器处理）
            100 => (XKB_MOD_ALT, 0),
            other => evdev_modifier_bits(other),
        };
        let mut changed = false;
        if dep_bit != 0 {
            let next = if down {
                self.depressed_mods | dep_bit
            } else {
                self.depressed_mods & !dep_bit
            };
            if next != self.depressed_mods {
                self.depressed_mods = next;
                changed = true;
            }
        }
        if lock_bit != 0 && down {
            self.locked_mods ^= lock_bit;
            changed = true;
        }
        if changed {
            self.keyboard.modifiers(
                self.depressed_mods,
                0,
                self.locked_mods,
                self.state.seat_group,
            );
        }
    }

    pub fn type_text(&mut self, text: &str) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        let Some(kb_mgr) = self.state.kb_mgr.clone() else {
            return Ok(());
        };
        let Some(seat) = self.state.seat.clone() else {
            return Ok(());
        };
        let chars: Vec<char> = text.chars().collect();
        // 每批最多 240 个不重复字符
        for chunk in chunk_by_unique_chars(&chars, 240) {
            let (keymap_bytes, map) = build_text_keymap(chunk);
            if map.is_empty() {
                continue;
            }
            let qh = self.queue.handle();
            let vkb = kb_mgr.create_virtual_keyboard(&seat, &qh, ());
            let (fd, size) = write_keymap_fd(&keymap_bytes)?;
            vkb.keymap(wl_keyboard::KeymapFormat::XkbV1.into(), fd.as_fd(), size);
            vkb.modifiers(0, 0, 0, 0);
            for ch in chunk {
                if let Some(&evdev_kc) = map.get(ch) {
                    let t = self.now_ms();
                    vkb.key(t, evdev_kc, wl_keyboard::KeyState::Pressed.into());
                    vkb.key(t, evdev_kc, wl_keyboard::KeyState::Released.into());
                }
            }
            // 等合成器处理完这批按键后再销毁临时虚拟键盘，防止事件在键表释放前尚未被客户端消费
            let _ = self.queue.roundtrip(&mut self.state);
            vkb.destroy();
            self.conn.flush()?;
        }
        Ok(())
    }

    pub fn flush(&self) -> Result<()> {
        self.conn.flush().context("Wayland flush failed")
    }
}

impl Drop for WlrInput {
    fn drop(&mut self) {
        for (_, vp) in self.output_pointers.drain() {
            vp.destroy();
        }
        self.pointer.destroy();
        self.keyboard.destroy();
        if let Some(kb) = self.state.seat_kb.take()
            && kb.version() >= 3
        {
            kb.release();
        }
        for out in self.state.outputs.drain(..) {
            if let Some(xdg) = out.xdg {
                xdg.destroy();
            }
            if let Some(wl) = out.wl
                && wl.version() >= 3
            {
                wl.release();
            }
        }
        if let Some(mgr) = self.state.xdg_mgr.take() {
            mgr.destroy();
        }
        if let Some(mgr) = self.state.ptr_mgr.take() {
            mgr.destroy();
        }
        let _ = self.state.kb_mgr.take();
        let _ = self.conn.flush();
    }
}

fn chunk_by_unique_chars(chars: &[char], max_unique: usize) -> Vec<&[char]> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut seen = HashSet::new();
    for (i, &ch) in chars.iter().enumerate() {
        if !seen.contains(&ch) && seen.len() >= max_unique {
            out.push(&chars[start..i]);
            seen.clear();
            start = i;
        }
        seen.insert(ch);
    }
    if start < chars.len() {
        out.push(&chars[start..]);
    }
    out
}

pub const fn wheel_step() -> i32 {
    WHEEL_STEP
}

// ───────────────────── 原生剪贴板变化监听（ext-data-control / wlr-data-control） ─────────────────────

#[derive(Clone, PartialEq, Eq)]
enum DataOfferHandle {
    Ext(ext_data_control_offer_v1::ExtDataControlOfferV1),
    Wlr(zwlr_data_control_offer_v1::ZwlrDataControlOfferV1),
}

impl DataOfferHandle {
    fn destroy(&self) {
        match self {
            Self::Ext(o) => o.destroy(),
            Self::Wlr(o) => o.destroy(),
        }
    }
}

struct ClipWatchState {
    seq: &'static AtomicU32,
    seat: Option<wl_seat::WlSeat>,
    ext_mgr: Option<ext_data_control_manager_v1::ExtDataControlManagerV1>,
    wlr_mgr: Option<zwlr_data_control_manager_v1::ZwlrDataControlManagerV1>,
    /// `data_offer` 刚创建、尚未被紧随其后的 `selection` / `primary_selection` 认领的 offer。
    /// 按协议规范不能在 `data_offer` 当场销毁，须等下一次 `selection` / `primary_selection` 替换旧项时销毁。
    pending_offers: Vec<DataOfferHandle>,
    selection_offer: Option<DataOfferHandle>,
    primary_offer: Option<DataOfferHandle>,
    finished: bool,
}

impl ClipWatchState {
    fn new(seq: &'static AtomicU32) -> Self {
        Self {
            seq,
            seat: None,
            ext_mgr: None,
            wlr_mgr: None,
            pending_offers: Vec::new(),
            selection_offer: None,
            primary_offer: None,
            finished: false,
        }
    }

    fn on_data_offer(&mut self, offer: DataOfferHandle) {
        if self.pending_offers.len() >= 16 {
            let stale = self.pending_offers.remove(0);
            stale.destroy();
        }
        self.pending_offers.push(offer);
    }

    fn on_selection(&mut self, offer: Option<DataOfferHandle>, primary: bool) {
        if let Some(ref incoming) = offer {
            self.pending_offers.retain(|o| o != incoming);
        }
        let slot = if primary {
            &mut self.primary_offer
        } else {
            &mut self.selection_offer
        };
        if let Some(prev) = std::mem::replace(slot, offer) {
            prev.destroy();
        }
        if !primary {
            self.seq.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn cleanup(&mut self) {
        if let Some(o) = self.selection_offer.take() {
            o.destroy();
        }
        if let Some(o) = self.primary_offer.take() {
            o.destroy();
        }
        for o in self.pending_offers.drain(..) {
            o.destroy();
        }
    }
}

impl Drop for ClipWatchState {
    fn drop(&mut self) {
        self.cleanup();
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for ClipWatchState {
    fn event(
        state: &mut Self,
        reg: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(reg.bind(name, version.min(2), qh, ()));
                }
                "ext_data_control_manager_v1" if state.ext_mgr.is_none() => {
                    state.ext_mgr = Some(reg.bind(name, version.min(1), qh, ()));
                }
                "zwlr_data_control_manager_v1" if state.wlr_mgr.is_none() => {
                    state.wlr_mgr = Some(reg.bind(name, version.min(2), qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for ClipWatchState {
    fn event(
        _: &mut Self,
        _: &wl_seat::WlSeat,
        _: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ext_data_control_manager_v1::ExtDataControlManagerV1, ()> for ClipWatchState {
    fn event(
        _: &mut Self,
        _: &ext_data_control_manager_v1::ExtDataControlManagerV1,
        _: ext_data_control_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ext_data_control_device_v1::ExtDataControlDeviceV1, ()> for ClipWatchState {
    fn event(
        state: &mut Self,
        _: &ext_data_control_device_v1::ExtDataControlDeviceV1,
        event: ext_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_device_v1::Event::DataOffer { id } => {
                state.on_data_offer(DataOfferHandle::Ext(id));
            }
            ext_data_control_device_v1::Event::Selection { id } => {
                state.on_selection(id.map(DataOfferHandle::Ext), false);
            }
            ext_data_control_device_v1::Event::PrimarySelection { id } => {
                state.on_selection(id.map(DataOfferHandle::Ext), true);
            }
            ext_data_control_device_v1::Event::Finished => {
                state.finished = true;
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(
        ClipWatchState,
        ext_data_control_device_v1::ExtDataControlDeviceV1,
        [
            ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (
                ext_data_control_offer_v1::ExtDataControlOfferV1,
                ()
            ),
        ]
    );
}

impl Dispatch<ext_data_control_offer_v1::ExtDataControlOfferV1, ()> for ClipWatchState {
    fn event(
        _: &mut Self,
        _: &ext_data_control_offer_v1::ExtDataControlOfferV1,
        _: ext_data_control_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_data_control_manager_v1::ZwlrDataControlManagerV1, ()> for ClipWatchState {
    fn event(
        _: &mut Self,
        _: &zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
        _: zwlr_data_control_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_data_control_device_v1::ZwlrDataControlDeviceV1, ()> for ClipWatchState {
    fn event(
        state: &mut Self,
        _: &zwlr_data_control_device_v1::ZwlrDataControlDeviceV1,
        event: zwlr_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_device_v1::Event::DataOffer { id } => {
                state.on_data_offer(DataOfferHandle::Wlr(id));
            }
            zwlr_data_control_device_v1::Event::Selection { id } => {
                state.on_selection(id.map(DataOfferHandle::Wlr), false);
            }
            zwlr_data_control_device_v1::Event::PrimarySelection { id } => {
                state.on_selection(id.map(DataOfferHandle::Wlr), true);
            }
            zwlr_data_control_device_v1::Event::Finished => {
                state.finished = true;
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(
        ClipWatchState,
        zwlr_data_control_device_v1::ZwlrDataControlDeviceV1,
        [
            zwlr_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (
                zwlr_data_control_offer_v1::ZwlrDataControlOfferV1,
                ()
            ),
        ]
    );
}

impl Dispatch<zwlr_data_control_offer_v1::ZwlrDataControlOfferV1, ()> for ClipWatchState {
    fn event(
        _: &mut Self,
        _: &zwlr_data_control_offer_v1::ZwlrDataControlOfferV1,
        _: zwlr_data_control_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

enum DataDeviceHandle {
    Ext(ext_data_control_device_v1::ExtDataControlDeviceV1),
    Wlr(zwlr_data_control_device_v1::ZwlrDataControlDeviceV1),
}

impl Drop for DataDeviceHandle {
    fn drop(&mut self) {
        match self {
            Self::Ext(d) => d.destroy(),
            Self::Wlr(d) => d.destroy(),
        }
    }
}

struct ActiveFlagGuard<'a>(&'a AtomicBool);

impl Drop for ActiveFlagGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn watch_clipboard_on_connection(
    conn: Connection,
    seq: &'static AtomicU32,
    active: Option<&AtomicBool>,
) -> Result<bool> {
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    let mut state = ClipWatchState::new(seq);
    conn.display().get_registry(&qh, ());
    queue.roundtrip(&mut state)?;
    let Some(seat) = state.seat.clone() else {
        return Ok(false);
    };
    let _dev = if state.ext_mgr.is_some() {
        // 只用其一，释放另一个未使用的全局代理
        if let Some(unused) = state.wlr_mgr.take() {
            unused.destroy();
        }
        let mgr = state.ext_mgr.as_ref().expect("checked");
        DataDeviceHandle::Ext(mgr.get_data_device(&seat, &qh, ()))
    } else if let Some(mgr) = state.wlr_mgr.as_ref() {
        DataDeviceHandle::Wlr(mgr.get_data_device(&seat, &qh, ()))
    } else {
        return Ok(false);
    };
    let _guard = active.map(|flag| {
        flag.store(true, Ordering::Release);
        ActiveFlagGuard(flag)
    });
    while !state.finished {
        queue
            .blocking_dispatch(&mut state)
            .context("Wayland data-control connection lost")?;
    }
    state.cleanup();
    drop(_dev);
    let _ = conn.flush();
    Ok(true)
}

/// 阻塞监听 Wayland 原生剪贴板选择变化（`ext_data_control_manager_v1` / `zwlr_data_control_manager_v1`）。
/// 合成器不支持该协议时返回 `Ok(false)`。
pub fn watch_clipboard(seq: &'static AtomicU32, active: &'static AtomicBool) -> Result<bool> {
    let conn = connect()?;
    watch_clipboard_on_connection(conn, seq, Some(active))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpacks_rgba_padded_and_y_inverted() {
        // 2x2 RGBA8，行 stride = 16（末尾填充），y_invert = true
        // 第 0 行（屏幕底行）：红(255,0,0,255)、绿(0,255,0,128)
        // 第 1 行（屏幕顶行）：蓝(0,0,255,255)、白(255,255,255,0)
        let mut src = vec![0xEEu8; 32];
        src[0..8].copy_from_slice(&[255, 0, 0, 255, 0, 255, 0, 128]);
        src[16..24].copy_from_slice(&[0, 0, 255, 255, 255, 255, 255, 0]);
        let mut dst = vec![0u8; 16];
        unpack_to_bgra(
            &src,
            (2, 2),
            16,
            PixelFmt::Rgba8 { opaque: true },
            true,
            &mut dst,
        )
        .unwrap();
        // 翻转后顶行先输出，R/B 互换，且 opaque=true 置 A=255
        assert_eq!(&dst[0..4], &[255, 0, 0, 255]); // 蓝 -> BGRA
        assert_eq!(&dst[4..8], &[255, 255, 255, 255]); // 白 -> A=255
        assert_eq!(&dst[8..12], &[0, 0, 255, 255]); // 红 -> BGRA
        assert_eq!(&dst[12..16], &[0, 255, 0, 255]); // 绿 -> BGRA
    }

    #[test]
    fn unpacks_10bit_xrgb2101010() {
        // XRGB2101010: R=1023 (bits 29..20), G=512 (bits 19..10), B=0 (bits 9..0)
        let px: u32 = (1023 << 20) | (512 << 10);
        let src = px.to_le_bytes();
        let mut dst = [0u8; 4];
        unpack_to_bgra(&src, (1, 1), 4, PixelFmt::Rgb10, false, &mut dst).unwrap();
        assert_eq!(dst, [0, 128, 255, 255]);
    }

    #[test]
    fn rotated_output_swaps_physical_dimensions() {
        let raw = RawOutput {
            global_name: 7,
            mode_w: 3840,
            mode_h: 2160,
            scale: 2,
            transform: Some(wl_output::Transform::_90),
            xdg_x: Some(1920),
            xdg_y: Some(0),
            xdg_w: Some(1080),
            xdg_h: Some(1920),
            xdg_name: Some("DP-2".into()),
            ..Default::default()
        };
        let info = raw.to_info().unwrap();
        assert_eq!((info.width, info.height), (2160, 3840));
        assert_eq!((info.logical_width, info.logical_height), (1080, 1920));
        assert_eq!(info.name, "DP-2");
    }

    #[test]
    fn text_keymap_assigns_unicode_keysyms() {
        let chars: Vec<char> = "Hi世界\n".chars().collect();
        let (km, map) = build_text_keymap(&chars);
        let text = std::str::from_utf8(&km[..km.len() - 1]).unwrap();
        assert!(text.contains("U4E16"));
        assert!(text.contains("U754C"));
        assert!(text.contains("Return"));
        assert_eq!(map.len(), 5);
    }

    /// 模拟 Wayland 服务端下发 `data_offer`（opcode 0，创建子对象）+ `offer` + `selection` + `primary_selection` + `finished`，
    /// 验证 `zwlr_data_control_device_v1` 与 `ext_data_control_device_v1` 的 `event_created_child!` 均不会 panic，
    /// 且正确递增 `seq` 并在替换时销毁旧 offer。
    #[test]
    fn data_control_clipboard_watch_handles_child_offer_events() {
        use std::io::Read as _;
        use std::os::unix::net::UnixStream;

        fn wl_str(s: &str) -> Vec<u8> {
            let len = (s.len() + 1) as u32;
            let mut out = Vec::from(len.to_ne_bytes());
            out.extend_from_slice(s.as_bytes());
            out.push(0);
            while !out.len().is_multiple_of(4) {
                out.push(0);
            }
            out
        }

        fn wl_msg(sender: u32, opcode: u16, payload: &[u8]) -> Vec<u8> {
            let size = (8 + payload.len()) as u16;
            let word1 = (opcode as u32) | ((size as u32) << 16);
            let mut out = Vec::with_capacity(8 + payload.len());
            out.extend_from_slice(&sender.to_ne_bytes());
            out.extend_from_slice(&word1.to_ne_bytes());
            out.extend_from_slice(payload);
            out
        }

        fn read_wl_msg(sock: &mut UnixStream) -> Option<(u32, u16, Vec<u8>)> {
            let mut hdr = [0u8; 8];
            sock.read_exact(&mut hdr).ok()?;
            let sender = u32::from_ne_bytes(hdr[0..4].try_into().unwrap());
            let word1 = u32::from_ne_bytes(hdr[4..8].try_into().unwrap());
            let opcode = (word1 & 0xFFFF) as u16;
            let size = (word1 >> 16) as usize;
            let mut body = vec![0u8; size.saturating_sub(8)];
            sock.read_exact(&mut body).ok()?;
            Some((sender, opcode, body))
        }

        for mgr_iface in ["zwlr_data_control_manager_v1", "ext_data_control_manager_v1"] {
            let (client_sock, mut server_sock) = UnixStream::pair().unwrap();
            let server = std::thread::spawn(move || {
                // 1. 客户端发 wl_display.get_registry(new_id=2) + wl_display.sync(new_id=3)
                let (obj, op, body) = read_wl_msg(&mut server_sock).unwrap();
                assert_eq!((obj, op), (1, 1)); // get_registry
                let reg_id = u32::from_ne_bytes(body[0..4].try_into().unwrap());

                let (obj, op, body) = read_wl_msg(&mut server_sock).unwrap();
                assert_eq!((obj, op), (1, 0)); // sync
                let cb_id = u32::from_ne_bytes(body[0..4].try_into().unwrap());

                // 广播 wl_seat (name=1, v2) 与 data_control_manager (name=2, v2/v1)
                let mut globals = Vec::new();
                let mut p1 = Vec::from(1u32.to_ne_bytes());
                p1.extend_from_slice(&wl_str("wl_seat"));
                p1.extend_from_slice(&2u32.to_ne_bytes());
                globals.extend_from_slice(&wl_msg(reg_id, 0, &p1));

                let mut p2 = Vec::from(2u32.to_ne_bytes());
                p2.extend_from_slice(&wl_str(mgr_iface));
                let ver: u32 = if mgr_iface.starts_with("ext_") { 1 } else { 2 };
                p2.extend_from_slice(&ver.to_ne_bytes());
                globals.extend_from_slice(&wl_msg(reg_id, 0, &p2));

                // wl_callback.done + wl_display.delete_id
                globals.extend_from_slice(&wl_msg(cb_id, 0, &0u32.to_ne_bytes()));
                globals.extend_from_slice(&wl_msg(1, 1, &cb_id.to_ne_bytes()));
                server_sock.write_all(&globals).unwrap();

                // 2. 读取 bind(wl_seat), bind(mgr), mgr.get_data_device(new_id=dev_id, seat)
                let mut mgr_id = 0u32;
                let mut dev_id = 0u32;
                while dev_id == 0 {
                    let (obj, op, body) = read_wl_msg(&mut server_sock).unwrap();
                    if obj == reg_id && op == 0 {
                        let name = u32::from_ne_bytes(body[0..4].try_into().unwrap());
                        let new_id = u32::from_ne_bytes(body[body.len() - 4..].try_into().unwrap());
                        if name == 2 {
                            mgr_id = new_id;
                        }
                    } else if obj == mgr_id && op == 1 {
                        dev_id = u32::from_ne_bytes(body[0..4].try_into().unwrap());
                    }
                }

                // 3. 服务端分配服务端对象 ID（从 0xFF00_0000 顺序递增）：
                //    offer1 (selection #1) -> offer2 (primary_selection) -> offer3 (selection #2，触发销毁 offer1) -> finished
                let offer1: u32 = 0xFF00_0000;
                let offer2: u32 = 0xFF00_0001;
                let offer3: u32 = 0xFF00_0002;
                let mut ev = Vec::new();
                // data_offer(offer1) + offer1.offer("text/plain") + selection(offer1)
                ev.extend_from_slice(&wl_msg(dev_id, 0, &offer1.to_ne_bytes()));
                ev.extend_from_slice(&wl_msg(offer1, 0, &wl_str("text/plain")));
                ev.extend_from_slice(&wl_msg(dev_id, 1, &offer1.to_ne_bytes()));
                // data_offer(offer2) + primary_selection(offer2)（不应增加剪贴板 seq）
                ev.extend_from_slice(&wl_msg(dev_id, 0, &offer2.to_ne_bytes()));
                ev.extend_from_slice(&wl_msg(dev_id, 3, &offer2.to_ne_bytes()));
                // data_offer(offer3) + selection(offer3)（应销毁 offer1 并再次增加 seq）
                ev.extend_from_slice(&wl_msg(dev_id, 0, &offer3.to_ne_bytes()));
                ev.extend_from_slice(&wl_msg(dev_id, 1, &offer3.to_ne_bytes()));
                // finished (opcode 2)
                ev.extend_from_slice(&wl_msg(dev_id, 2, &[]));
                server_sock.write_all(&ev).unwrap();

                // 验证客户端在第二次 selection 到达时发出了 offer1.destroy (opcode 1)
                let mut saw_offer1_destroy = false;
                while let Some((obj, op, _)) = read_wl_msg(&mut server_sock) {
                    if obj == offer1 && op == 1 {
                        saw_offer1_destroy = true;
                        break;
                    }
                }
                assert!(saw_offer1_destroy, "expected offer1 destroy for {mgr_iface}");
            });

            let conn = Connection::from_socket(client_sock).unwrap();
            let seq: &'static AtomicU32 = Box::leak(Box::new(AtomicU32::new(0)));
            let active = AtomicBool::new(false);
            let supported = watch_clipboard_on_connection(conn, seq, Some(&active)).unwrap();
            assert!(supported);
            assert!(!active.load(Ordering::Acquire));
            assert_eq!(seq.load(Ordering::Acquire), 2);
            server.join().unwrap();
        }
    }

    /// 若当前环境存在真实 Wayland 合成器，连接并绑定 `data_control_device` 执行完整 roundtrip，
    /// 验证合成器首次推送的 `data_offer` / `selection` / `primary_selection` 事件在真实协议下正常分发。
    #[test]
    fn live_compositor_data_control_roundtrip_does_not_panic() {
        static LIVE_SEQ: AtomicU32 = AtomicU32::new(0);
        let Ok(conn) = connect() else {
            return;
        };
        LIVE_SEQ.store(0, Ordering::Release);
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        let mut state = ClipWatchState::new(&LIVE_SEQ);
        conn.display().get_registry(&qh, ());
        queue.roundtrip(&mut state).unwrap();
        let Some(seat) = state.seat.clone() else {
            return;
        };
        let _dev = if let Some(mgr) = state.ext_mgr.as_ref() {
            DataDeviceHandle::Ext(mgr.get_data_device(&seat, &qh, ()))
        } else if let Some(mgr) = state.wlr_mgr.as_ref() {
            DataDeviceHandle::Wlr(mgr.get_data_device(&seat, &qh, ()))
        } else {
            return;
        };
        queue.roundtrip(&mut state).unwrap();
        // 首次绑定 data_control_device 必定收到至少一次初始 selection 事件（可能为 Some(offer) 或 None）
        assert!(LIVE_SEQ.load(Ordering::Acquire) >= 1);
    }
}
