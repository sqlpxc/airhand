//! Linux Wayland 输入注入：统一调度 `wlr` 原生虚拟键鼠、`xdg-desktop-portal`（`RemoteDesktop`）与 `/dev/uinput`，
//! 在上述方式均不可用时回退到 XWayland 的 `XTEST`。

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use airhand_proto::session::{DisplayInfo, InputEvent, MouseButton};
use anyhow::Result;
use tracing::warn;

use super::{evdev, uinput, x11};
use crate::host::wayland::portal::{self, PortalSession};
use crate::host::wayland::wlr::{self, OutputInfo, WlrInput};
use crate::host::wayland::{self, InputBackend};

enum ActiveBackend {
    Wlr(WlrInput),
    Portal(Arc<PortalSession>),
    Uinput {
        dev: uinput::UinputInjector,
        outputs: Vec<OutputInfo>,
        refreshed: Instant,
    },
}

#[derive(Default)]
pub struct WaylandInjector {
    backend: Option<ActiveBackend>,
    fallback_x11: Option<x11::X11Injector>,
    retry_at: Option<Instant>,
    /// 当前按住的 evdev 物理键码
    keys: HashSet<u16>,
    buttons: HashSet<MouseButton>,
    /// 尚未满一格（120）的滚轮余量 `(水平, 垂直)`
    wheel: (i32, i32),
}

impl WaylandInjector {
    pub fn handle(&mut self, events: &[InputEvent], display: &DisplayInfo) {
        if !self.ensure() {
            if let Some(x) = &mut self.fallback_x11 {
                x.handle(events, display);
            }
            return;
        }
        if let Err(e) = self.apply(events, display) {
            warn!("Wayland input injection failed, will reconnect: {e:#}");
            self.backend = None;
            self.keys.clear();
            self.buttons.clear();
            self.wheel = (0, 0);
        }
    }

    pub fn release_all(&mut self) {
        if let Some(x) = &mut self.fallback_x11 {
            x.release_all();
        }
        let keys: Vec<u16> = self.keys.drain().collect();
        let buttons: Vec<MouseButton> = self.buttons.drain().collect();
        self.wheel = (0, 0);
        let Some(b) = &mut self.backend else { return };
        let res = (|| -> Result<()> {
            for kc in keys {
                send_key(b, kc, false)?;
            }
            for btn in buttons {
                send_button(b, btn, false)?;
            }
            flush_backend(b)
        })();
        if let Err(e) = res {
            warn!("releasing Wayland keys failed: {e:#}");
            self.backend = None;
        }
    }

    fn ensure(&mut self) -> bool {
        if let Some(ActiveBackend::Portal(sess)) = &self.backend
            && portal::current_session().is_none_or(|cur| cur.generation != sess.generation)
        {
            self.backend = None;
        }
        if self.backend.is_some() {
            return true;
        }
        // Portal 会话可能正在等待本机用户在弹窗里点"共享"：每次随时看一眼是否已就绪，不受 3 秒退避限制
        if wayland::detect().input == InputBackend::Portal {
            if let Some(sess) = portal::current_session() {
                if sess.has_pointer || sess.has_keyboard {
                    self.backend = Some(ActiveBackend::Portal(sess));
                    self.retry_at = None;
                    return true;
                }
            } else {
                let _ = portal::get_or_request(true);
                return false;
            }
        }
        if self.retry_at.is_some_and(|t| Instant::now() < t) {
            return false;
        }
        match open_backend() {
            Ok(Some(b)) => {
                self.backend = Some(b);
                self.fallback_x11 = None;
                self.retry_at = None;
                true
            }
            Ok(None) => {
                // 没有任何原生 Wayland 输入渠道可用：回退到 XWayland XTEST（至少可操作 XWayland 窗口）
                if self.fallback_x11.is_none() {
                    self.fallback_x11 = Some(x11::X11Injector::default());
                }
                self.retry_at = Some(Instant::now() + Duration::from_secs(5));
                false
            }
            Err(e) => {
                if !crate::host::missing_permission(&e) {
                    warn!("can't open Wayland input backend: {e:#}");
                }
                self.retry_at = Some(Instant::now() + Duration::from_secs(2));
                false
            }
        }
    }

    fn apply(&mut self, events: &[InputEvent], d: &DisplayInfo) -> Result<()> {
        let b = self.backend.as_mut().expect("connected");
        if let ActiveBackend::Wlr(w) = b {
            w.pump()?;
        } else if let ActiveBackend::Uinput {
            outputs, refreshed, ..
        } = b
            && refreshed.elapsed() > Duration::from_secs(2)
        {
            *outputs = wlr::outputs().unwrap_or_default();
            *refreshed = Instant::now();
        }

        let step = wlr::wheel_step();
        for ev in events {
            match ev {
                InputEvent::MouseMove { x, y, .. } => {
                    send_move_abs(b, d, *x, *y)?;
                }
                InputEvent::MouseDelta { dx, dy } => {
                    send_move_rel(b, *dx, *dy)?;
                }
                InputEvent::MouseButton { button, down } => {
                    if !button.is_known() {
                        continue;
                    }
                    if *down {
                        self.buttons.insert(*button);
                    } else if !self.buttons.remove(button) {
                        continue;
                    }
                    send_button(b, *button, *down)?;
                }
                InputEvent::Wheel { dx, dy } => {
                    self.wheel.1 = accumulate(self.wheel.1, *dy as i32);
                    let mut v_steps = 0;
                    while self.wheel.1.abs() >= step {
                        v_steps += self.wheel.1.signum();
                        self.wheel.1 -= step * self.wheel.1.signum();
                    }
                    self.wheel.0 = accumulate(self.wheel.0, *dx as i32);
                    let mut h_steps = 0;
                    while self.wheel.0.abs() >= step {
                        h_steps += self.wheel.0.signum();
                        self.wheel.0 -= step * self.wheel.0.signum();
                    }
                    if h_steps != 0 || v_steps != 0 {
                        send_scroll(b, h_steps, v_steps)?;
                    }
                }
                InputEvent::Key { code, down } => {
                    let Some(kc) = evdev::lookup(code) else {
                        continue;
                    };
                    if *down {
                        if !self.keys.insert(kc) {
                            // 自动重复由合成器负责
                            continue;
                        }
                    } else if !self.keys.remove(&kc) {
                        continue;
                    }
                    send_key(b, kc, *down)?;
                }
                InputEvent::Text { text } => {
                    send_text(b, text)?;
                }
                InputEvent::ReleaseAll => {
                    for kc in self.keys.drain() {
                        send_key(b, kc, false)?;
                    }
                    for btn in self.buttons.drain() {
                        send_button(b, btn, false)?;
                    }
                    self.wheel = (0, 0);
                }
                InputEvent::Touch { .. }
                | InputEvent::System { .. }
                | InputEvent::Gamepad { .. }
                | InputEvent::GamepadRemoved { .. } => {}
            }
        }
        flush_backend(b)
    }
}

fn open_backend() -> Result<Option<ActiveBackend>> {
    match wayland::detect().input {
        InputBackend::Wlr => Ok(Some(ActiveBackend::Wlr(WlrInput::open()?))),
        InputBackend::Portal => {
            let sess = portal::get_or_request(true)?;
            if sess.has_pointer || sess.has_keyboard {
                Ok(Some(ActiveBackend::Portal(sess)))
            } else if uinput::available() {
                Ok(Some(ActiveBackend::Uinput {
                    dev: uinput::UinputInjector::open()?,
                    outputs: wlr::outputs().unwrap_or_default(),
                    refreshed: Instant::now(),
                }))
            } else {
                Ok(None)
            }
        }
        InputBackend::Uinput => Ok(Some(ActiveBackend::Uinput {
            dev: uinput::UinputInjector::open()?,
            outputs: wlr::outputs().unwrap_or_default(),
            refreshed: Instant::now(),
        })),
        InputBackend::None => Ok(None),
    }
}

fn send_move_abs(b: &mut ActiveBackend, d: &DisplayInfo, x: f32, y: f32) -> Result<()> {
    match b {
        ActiveBackend::Wlr(w) => w.move_abs(d, x, y),
        ActiveBackend::Portal(s) => s.move_abs(d, x, y),
        ActiveBackend::Uinput { dev, outputs, .. } => {
            let bounds = (!outputs.is_empty()).then(|| {
                let min_x = outputs.iter().map(|o| o.x).min().unwrap_or(0);
                let min_y = outputs.iter().map(|o| o.y).min().unwrap_or(0);
                let max_x = outputs
                    .iter()
                    .map(|o| o.x + o.logical_width as i32)
                    .max()
                    .unwrap_or(1);
                let max_y = outputs
                    .iter()
                    .map(|o| o.y + o.logical_height as i32)
                    .max()
                    .unwrap_or(1);
                (
                    min_x,
                    min_y,
                    (max_x - min_x).max(1) as u32,
                    (max_y - min_y).max(1) as u32,
                )
            });
            let disp_rect = outputs
                .iter()
                .find(|o| !d.name.is_empty() && o.name == d.name)
                .or_else(|| outputs.get(d.index as usize))
                .map_or((d.x, d.y, d.width.max(1), d.height.max(1)), |o| {
                    (o.x, o.y, o.logical_width.max(1), o.logical_height.max(1))
                });
            dev.move_abs(d, bounds, disp_rect, x, y)
        }
    }
}

fn send_move_rel(b: &mut ActiveBackend, dx: i32, dy: i32) -> Result<()> {
    match b {
        ActiveBackend::Wlr(w) => {
            w.move_rel(dx, dy);
            Ok(())
        }
        ActiveBackend::Portal(s) => s.move_rel(dx, dy),
        ActiveBackend::Uinput { dev, .. } => dev.move_rel(dx, dy),
    }
}

fn send_button(b: &mut ActiveBackend, button: MouseButton, down: bool) -> Result<()> {
    match b {
        ActiveBackend::Wlr(w) => {
            w.button(button, down);
            Ok(())
        }
        ActiveBackend::Portal(s) => s.button(button, down),
        ActiveBackend::Uinput { dev, .. } => dev.button(button, down),
    }
}

fn send_scroll(b: &mut ActiveBackend, h_steps: i32, v_steps: i32) -> Result<()> {
    match b {
        ActiveBackend::Wlr(w) => {
            w.scroll_steps(h_steps, v_steps);
            Ok(())
        }
        ActiveBackend::Portal(s) => s.scroll_steps(h_steps, v_steps),
        ActiveBackend::Uinput { dev, .. } => dev.scroll_steps(h_steps, v_steps),
    }
}

fn send_key(b: &mut ActiveBackend, evdev_code: u16, down: bool) -> Result<()> {
    match b {
        ActiveBackend::Wlr(w) => {
            w.key(evdev_code, down);
            Ok(())
        }
        ActiveBackend::Portal(s) => s.key_evdev(evdev_code, down),
        ActiveBackend::Uinput { dev, .. } => dev.key(evdev_code, down),
    }
}

fn send_text(b: &mut ActiveBackend, text: &str) -> Result<()> {
    match b {
        ActiveBackend::Wlr(w) => w.type_text(text),
        ActiveBackend::Portal(s) => {
            for ch in text.chars() {
                if let Some(ks) = x11::keysym(ch) {
                    s.type_keysym(ks)?;
                }
            }
            Ok(())
        }
        ActiveBackend::Uinput { dev, .. } => {
            for ch in text.chars() {
                if let Some((kc, shift)) = ascii_us_evdev(ch) {
                    if shift {
                        dev.key(42, true)?;
                    }
                    dev.key(kc, true)?;
                    dev.key(kc, false)?;
                    if shift {
                        dev.key(42, false)?;
                    }
                }
            }
            Ok(())
        }
    }
}

fn flush_backend(b: &mut ActiveBackend) -> Result<()> {
    match b {
        ActiveBackend::Wlr(w) => w.flush(),
        ActiveBackend::Portal(_) | ActiveBackend::Uinput { .. } => Ok(()),
    }
}

fn accumulate(acc: i32, d: i32) -> i32 {
    if acc.signum() * d.signum() < 0 {
        d
    } else {
        acc.saturating_add(d)
    }
}

/// `/dev/uinput` 回退模式下把常见美式 ASCII 字符映射为 `(evdev_keycode, need_shift)`
fn ascii_us_evdev(c: char) -> Option<(u16, bool)> {
    Some(match c {
        'a'..='z' => {
            let code = match c {
                'a' => "KeyA",
                'b' => "KeyB",
                'c' => "KeyC",
                'd' => "KeyD",
                'e' => "KeyE",
                'f' => "KeyF",
                'g' => "KeyG",
                'h' => "KeyH",
                'i' => "KeyI",
                'j' => "KeyJ",
                'k' => "KeyK",
                'l' => "KeyL",
                'm' => "KeyM",
                'n' => "KeyN",
                'o' => "KeyO",
                'p' => "KeyP",
                'q' => "KeyQ",
                'r' => "KeyR",
                's' => "KeyS",
                't' => "KeyT",
                'u' => "KeyU",
                'v' => "KeyV",
                'w' => "KeyW",
                'x' => "KeyX",
                'y' => "KeyY",
                _ => "KeyZ",
            };
            (evdev::lookup(code)?, false)
        }
        'A'..='Z' => (ascii_us_evdev(c.to_ascii_lowercase())?.0, true),
        '1'..='9' => (2 + (c as u16 - '1' as u16), false),
        '0' => (11, false),
        ' ' => (57, false),
        '\r' | '\n' => (28, false),
        '\t' => (15, false),
        '\u{8}' => (14, false),
        '-' => (12, false),
        '_' => (12, true),
        '=' => (13, false),
        '+' => (13, true),
        '[' => (26, false),
        '{' => (26, true),
        ']' => (27, false),
        '}' => (27, true),
        '\\' => (43, false),
        '|' => (43, true),
        ';' => (39, false),
        ':' => (39, true),
        '\'' => (40, false),
        '"' => (40, true),
        '`' => (41, false),
        '~' => (41, true),
        ',' => (51, false),
        '<' => (51, true),
        '.' => (52, false),
        '>' => (52, true),
        '/' => (53, false),
        '?' => (53, true),
        '!' => (2, true),
        '@' => (3, true),
        '#' => (4, true),
        '$' => (5, true),
        '%' => (6, true),
        '^' => (7, true),
        '&' => (8, true),
        '*' => (9, true),
        '(' => (10, true),
        ')' => (11, true),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_ascii_to_evdev() {
        assert_eq!(ascii_us_evdev('a'), Some((30, false)));
        assert_eq!(ascii_us_evdev('A'), Some((30, true)));
        assert_eq!(ascii_us_evdev('0'), Some((11, false)));
        assert_eq!(ascii_us_evdev('!'), Some((2, true)));
        assert_eq!(ascii_us_evdev('\n'), Some((28, false)));
    }
}
