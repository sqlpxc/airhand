//! A window shares one transport, not one PTY. Every tab has its own parser,
//! scrollback, input modes and replay cursor. Painting never sends commands.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use crate::ui::tr;
use airhand_link::controller::{
    AvailableTerminal, Command, MAX_TERMINAL_INPUT, SessionEvent, TerminalResume,
};
use airhand_proto::terminal::{MAX_TERMINALS, TermError, TermSize};
use airhand_terminal::frame::{BG, CursorShape};
use airhand_terminal::input::{ALT, CTRL, SHIFT};
use airhand_terminal::{Action, Screen, Scroll};
use gpui_kit::{
    AnyElement, App, BorderStyle, Bounds, ClipboardItem, HitboxBehavior, Keystroke, Modifiers,
    Pixels, Size, StrikethroughStyle, TextAlign, TextRun, UnderlineStyle, Window, base::Theme,
    canvas, div, fill, font, outline, point, prelude::*, px, rgb, rgba, size,
};

mod controls;
mod pointer;
mod view;
pub(crate) use controls::{Control, INPUT_CONTEXT, Op, input_bindings};
pub(crate) use view::Session;

const FIRST_TERM: u32 = 1;
const DEFAULT_FONT: u8 = 15;

enum Phase {
    Opening(Instant),
    Open,
    Stopped,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Panel {
    Resume(usize),
    End,
    Safety,
    Rename,
}

pub struct Terminal {
    sid: Option<u32>,
    tabs: Vec<Tab>,
    active: usize,
    next_id: u32,
    font_size: u8,
    initial_size: TermSize,
    waiting: Option<Instant>,
    available: Vec<AvailableTerminal>,
    panel: Option<Panel>,
}

struct Tab {
    // The id addresses link events. Only the host's number is shown to users.
    term: u32,
    number: Option<u32>,
    name: String,
    phase: Phase,
    resume: Option<TerminalResume>,
    replay: u64,
    size: TermSize,
    viewport: Rc<Viewport>,
    notice: Option<String>,
    unread: bool,
}

impl Default for Terminal {
    fn default() -> Self {
        Self::new()
    }
}

impl Terminal {
    pub fn new() -> Self {
        Self {
            sid: None,
            tabs: Vec::new(),
            active: 0,
            next_id: FIRST_TERM,
            font_size: DEFAULT_FONT,
            initial_size: TermSize::default(),
            waiting: None,
            available: vec![],
            panel: None,
        }
    }

    fn current(&self) -> Option<&Tab> {
        self.tabs.get(self.active)
    }

    pub(crate) fn active_id(&self) -> Option<u32> {
        self.current().map(|t| t.term)
    }

    pub fn start(&mut self, sid: u32) -> Vec<Command> {
        if self.sid == Some(sid) {
            return vec![];
        }
        self.sid = Some(sid);
        self.panel = None;
        self.available.clear();
        self.waiting = Some(Instant::now());
        // A known token can be resumed even if the host still sees the old
        // transport. Never send another creation for an unacknowledged Open.
        self.tabs
            .iter_mut()
            .filter_map(|tab| {
                tab.viewport.pointer.borrow_mut().bind(None);
                tab.resume.is_some().then(|| tab.open(sid))
            })
            .collect()
    }

    fn add(&mut self, sid: u32, choice: Option<AvailableTerminal>) -> Option<Command> {
        if self.tabs.len() >= MAX_TERMINALS {
            return None;
        }
        let term = self.next_id;
        self.next_id = term.checked_add(1)?;
        let size = self
            .current()
            .map(|t| t.viewport.measured.get())
            .unwrap_or(self.initial_size);
        let mut tab = Tab {
            term,
            number: choice.as_ref().map(|c| c.number),
            name: String::new(),
            phase: Phase::Opening(Instant::now()),
            resume: choice.map(|c| TerminalResume {
                token: c.token,
                offset: 0,
            }),
            replay: 0,
            size,
            viewport: Rc::new(Viewport::new(size)),
            notice: None,
            unread: false,
        };
        let command = tab.open(sid);
        self.tabs.push(tab);
        Some(command)
    }

    fn bind_pointer(&self) {
        if let Some(tab) = self.current() {
            let live = self.sid.filter(|&sid| self.accepts_input(sid));
            tab.viewport
                .pointer
                .borrow_mut()
                .bind(live.map(|sid| (sid, tab.term)));
        }
    }

    pub fn event(&mut self, sid: u32, event: &SessionEvent) -> Vec<Command> {
        let mut commands = vec![];
        if self.sid != Some(sid) {
            return commands;
        }
        match event {
            SessionEvent::TerminalAvailable { terminals } if self.waiting.take().is_some() => {
                // The reconnect offer may still contain the tokens we just
                // reclaimed. Never allow two tabs to attach to the same PTY.
                for choice in terminals
                    .iter()
                    .take(airhand_link::host::terminal::MAX_HOST_TERMINALS)
                {
                    if !self
                        .tabs
                        .iter()
                        .any(|t| t.resume.as_ref().is_some_and(|r| r.token == choice.token))
                        && !self
                            .available
                            .iter()
                            .any(|t| t.token == choice.token || t.number == choice.number)
                    {
                        self.available.push(choice.clone());
                    }
                }
                if self.next_id == FIRST_TERM && self.available.len() <= 1 {
                    let choice = self.available.pop();
                    commands.extend(self.add(sid, choice));
                } else if self.tabs.is_empty() {
                    self.panel = Some(Panel::Resume(0));
                }
            }
            SessionEvent::Closed { recovery, .. } => {
                self.sid = None;
                self.panel = None;
                self.available.clear();
                for tab in &self.tabs {
                    tab.viewport.pointer.borrow_mut().bind(None);
                }
                // Never silently redirect typing to another PTY if the
                // foreground creation was interrupted mid-handshake.
                let active = self.active_id();
                if self.tabs.len() > 1
                    && self.tabs[self.active].resume.is_none()
                    && matches!(self.tabs[self.active].phase, Phase::Opening(_))
                {
                    self.tabs[self.active].stop(
                        tr(
                            "连接中断，无法确认是否已创建终端。请检查「接回」列表。",
                            "Connection lost before the terminal opened. Check the Resume list.",
                        )
                        .into(),
                    );
                }
                self.tabs.retain(|tab| {
                    matches!(tab.phase, Phase::Stopped)
                        || (tab.resume.is_some()
                            && !matches!(recovery, airhand_link::controller::policy::Retry::Stop))
                });
                self.active = self
                    .tabs
                    .iter()
                    .position(|t| Some(t.term) == active)
                    .unwrap_or_else(|| self.tabs.len().saturating_sub(1));
                return commands;
            }
            SessionEvent::TerminalOpened { term, .. }
            | SessionEvent::TerminalOutput { term, .. }
            | SessionEvent::TerminalExited { term, .. }
            | SessionEvent::TerminalFailed { term, .. } => {
                if let Some(index) = self.tabs.iter().position(|t| t.term == *term) {
                    let tab = &mut self.tabs[index];
                    tab.event(sid, event, index == self.active, &mut commands);
                    if index == self.active && !tab.ready() && self.panel == Some(Panel::End) {
                        self.panel = None;
                    }
                }
            }
            _ => (),
        }
        self.bind_pointer();
        // Only the visible canvas has a fresh measurement. Hidden PTYs keep
        // their own geometry until selected, but drain and ACK output above.
        if let Some(tab) = self.tabs.get_mut(self.active)
            && !matches!(tab.phase, Phase::Opening(_))
            && tab.resize()
            && matches!(tab.phase, Phase::Open)
        {
            commands.push(Command::TerminalResize {
                sid,
                term: tab.term,
                size: tab.size,
            });
        }
        commands
    }

    pub(crate) fn accepts_input(&self, sid: u32) -> bool {
        self.sid == Some(sid) && self.panel.is_none() && self.current().is_some_and(Tab::ready)
    }

    pub fn key(&mut self, sid: u32, key: &Keystroke) -> Vec<Command> {
        if self.sid != Some(sid) {
            return vec![];
        }
        if let Some(control) = self.shortcut(key) {
            return self.control(sid, control);
        }
        if key.modifiers.platform || self.panel.is_some() {
            return vec![];
        }
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return vec![];
        };
        if !matches!(tab.phase, Phase::Opening(_))
            && modifiers(key.modifiers) == SHIFT
            && let Some(scroll) = match key.key.as_str() {
                "pageup" => Some(Scroll::PageUp),
                "pagedown" => Some(Scroll::PageDown),
                "home" => Some(Scroll::Top),
                "end" => Some(Scroll::Bottom),
                _ => None,
            }
            && !tab.viewport.screen.borrow().alternate_screen()
        {
            tab.viewport.screen.borrow_mut().scroll_history(scroll);
            return vec![];
        }
        if tab.ready()
            && let Some(action) = key_action(key)
        {
            return tab.input(sid, action).into_iter().collect();
        }
        vec![]
    }

    pub fn paste(&mut self, sid: u32, text: &str) -> Option<Command> {
        if !self.accepts_input(sid) || text.is_empty() {
            return None;
        }
        let tab = self.tabs.get_mut(self.active)?;
        if text.len() > MAX_TERMINAL_INPUT {
            tab.paste_too_long();
            return None;
        }
        tab.input(
            sid,
            Action::Paste {
                text: text.into(),
                enter: false,
            },
        )
    }

    pub fn copy_selection(&self, cx: &mut App) -> bool {
        if self.panel.is_none()
            && let Some(tab) = self.current()
            && let Some(text) = tab.viewport.screen.borrow().selection_text()
        {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            return true;
        }
        false
    }

    pub fn release_pointer(&self, sid: u32) -> Option<Command> {
        if self.sid != Some(sid) {
            return None;
        }
        let viewport = &self.current()?.viewport;
        viewport
            .pointer
            .borrow_mut()
            .release(sid, &mut viewport.screen.borrow_mut())
    }
}

impl Tab {
    fn ready(&self) -> bool {
        matches!(self.phase, Phase::Open)
            && self
                .resume
                .as_ref()
                .is_some_and(|r| r.offset >= self.replay)
    }

    fn open(&mut self, sid: u32) -> Command {
        self.notice = None;
        self.phase = Phase::Opening(Instant::now());
        self.resize();
        Command::TerminalOpen {
            sid,
            term: self.term,
            size: self.size,
            resume: self.resume.clone(),
        }
    }

    fn stop(&mut self, notice: String) {
        self.phase = Phase::Stopped;
        self.viewport.pointer.borrow_mut().bind(None);
        self.resume = None;
        self.replay = 0;
        self.notice = Some(notice);
    }

    fn resize(&mut self) -> bool {
        let size = self.viewport.measured.get();
        if self.size == size {
            return false;
        }
        self.size = size;
        self.viewport.screen.borrow_mut().action(Action::Resize {
            cols: size.cols.into(),
            rows: size.rows.into(),
        });
        true
    }

    fn event(&mut self, sid: u32, event: &SessionEvent, active: bool, commands: &mut Vec<Command>) {
        match event {
            SessionEvent::TerminalOpened {
                token,
                offset,
                replay,
                number,
                ..
            } if matches!(self.phase, Phase::Opening(_)) => {
                self.number = Some(*number);
                let expected = self.resume.as_ref().map_or(0, |r| r.offset);
                // A gap can lose the end of an escape sequence or the command
                // disabling mouse reporting. Don't carry stale modes across it.
                self.notice = if *offset != expected {
                    self.viewport = Rc::new(Viewport::new(self.size));
                    Some(
                        tr(
                            "部分较早的终端输出已丢失。",
                            "Some earlier terminal output was lost.",
                        )
                        .into(),
                    )
                } else {
                    None
                };
                self.resume = Some(TerminalResume {
                    token: token.clone(),
                    offset: *offset,
                });
                self.replay = *replay;
                self.phase = Phase::Open;
            }
            SessionEvent::TerminalOutput { data, bytes, .. }
                if matches!(self.phase, Phase::Open) =>
            {
                let update = self.viewport.screen.borrow_mut().update(data);
                // Only parsed output is acknowledged. Lossy UTF-8 decoding may
                // change data.len(), so always use the link's wire-byte count.
                let resume = self.resume.as_mut().expect("opened terminal has a token");
                resume.offset = resume.offset.saturating_add(u64::from(*bytes));
                commands.push(Command::TerminalAck {
                    sid,
                    term: self.term,
                    offset: resume.offset,
                });
                if resume.offset > self.replay {
                    self.unread |= !active && !data.is_empty();
                    if update.bell {
                        self.viewport.bell.set(Some(Instant::now()));
                    }
                    if !update.reply.is_empty() {
                        commands.push(Command::TerminalInput {
                            sid,
                            term: self.term,
                            data: update.reply,
                        });
                    }
                }
            }
            SessionEvent::TerminalExited { code, .. } if matches!(self.phase, Phase::Open) => {
                self.stop(match code {
                    Some(code) => format!(
                        "{} {code}",
                        tr("终端已退出，退出码：", "Terminal exited with code")
                    ),
                    None => tr("终端已退出。", "Terminal exited.").into(),
                });
            }
            SessionEvent::TerminalFailed { error, detail, .. }
                if matches!(self.phase, Phase::Opening(_)) =>
            {
                let message = match error {
                    TermError::NoUser => tr(
                        "对方设备上没有已登录的用户，无法打开终端。",
                        "No user is signed in on the remote device.",
                    ),
                    TermError::TooMany => tr(
                        "终端数量已达到上限，请先结束不再使用的终端。",
                        "Terminal limit reached. End an unused shell first.",
                    ),
                    TermError::Expired => tr(
                        "原终端已结束，无法接回。",
                        "The previous terminal has ended and cannot be resumed.",
                    ),
                    TermError::SpawnFailed => tr(
                        "对方设备无法启动命令行程序。",
                        "The remote device could not start a shell.",
                    ),
                    _ => tr(
                        "对方未开启远程终端，或此设备不支持终端。",
                        "Remote terminal is disabled or unsupported on this device.",
                    ),
                };
                self.stop(match detail {
                    Some(d) if !d.is_empty() => {
                        let detail: String = d.chars().take(240).filter(|c| !c.is_control()
                            && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')).collect();
                        format!("{message} {detail}")
                    }
                    _ => message.into(),
                });
            }
            _ => (),
        }
    }

    fn paste_too_long(&mut self) {
        self.notice = Some(
            tr(
                "粘贴内容过长，请分段粘贴。",
                "Paste is too long. Paste smaller sections.",
            )
            .into(),
        );
    }

    fn input(&mut self, sid: u32, action: Action) -> Option<Command> {
        let data = self.viewport.screen.borrow_mut().action(action);
        // Bracketed paste adds delimiters to the user's text.
        if data.len() > MAX_TERMINAL_INPUT {
            self.paste_too_long();
            return None;
        }
        self.notice = None;
        (!data.is_empty()).then_some(Command::TerminalInput {
            sid,
            term: self.term,
            data,
        })
    }
}

fn modifiers(m: Modifiers) -> u8 {
    (u8::from(m.shift) * SHIFT) | (u8::from(m.alt) * ALT) | (u8::from(m.control) * CTRL)
}

fn key_action(key: &Keystroke) -> Option<Action> {
    let m = key.modifiers;
    let mods = modifiers(m);
    let name = match key.key.as_str() {
        "up" => "ArrowUp",
        "down" => "ArrowDown",
        "left" => "ArrowLeft",
        "right" => "ArrowRight",
        "home" => "Home",
        "end" => "End",
        "pageup" => "PageUp",
        "pagedown" => "PageDown",
        "insert" => "Insert",
        "delete" => "Delete",
        "escape" | "esc" => "Escape",
        "enter" | "return" | "numpadenter" => "Enter",
        "tab" => "Tab",
        "backspace" => "Backspace",
        "space" | " " => "Space",
        key @ ("f1" | "f2" | "f3" | "f4" | "f5" | "f6" | "f7" | "f8" | "f9" | "f10" | "f11"
        | "f12") => {
            return Some(Action::Key {
                name: key.to_ascii_uppercase(),
                mods,
            });
        }
        _ => {
            let (text, mods) = match key.key_char.as_deref() {
                // The produced character may be in a different script. Ctrl+C
                // and other control chords use GPUI's key label, not that text.
                _ if m.control && !m.alt && key.key.len() == 1 => (key.key.clone(), mods),
                // AltGr/Option can generate a printable character distinct from
                // the physical key; don't prefix that character with Escape.
                Some(s)
                    if m.alt
                        && (m.control || cfg!(target_os = "macos"))
                        && !s.eq_ignore_ascii_case(&key.key) =>
                {
                    (s.into(), 0)
                }
                Some(s) => (s.into(), mods),
                None if key.key.chars().count() == 1 => {
                    let mut text = key.key.clone();
                    if m.shift {
                        text.make_ascii_uppercase();
                    }
                    (text, mods)
                }
                None => return None,
            };
            return Some(Action::Text { text, mods });
        }
    };
    Some(Action::Key {
        name: name.into(),
        mods,
    })
}

struct Viewport {
    screen: RefCell<Screen>,
    measured: Cell<TermSize>,
    pointer: RefCell<pointer::Pointer>,
    bell: Cell<Option<Instant>>,
    blink_pending: Cell<bool>,
    cursor_off: Cell<bool>,
}

impl Viewport {
    fn new(size: TermSize) -> Self {
        Self {
            screen: RefCell::new(Screen::new(size.cols.into(), size.rows.into())),
            measured: Cell::new(size),
            pointer: RefCell::default(),
            bell: Cell::default(),
            blink_pending: Cell::default(),
            cursor_off: Cell::default(),
        }
    }

    fn grid_size(area: Size<Pixels>, width: Pixels, height: Pixels) -> Option<TermSize> {
        (area.width >= width * 2. && area.height >= height).then(|| TermSize {
            cols: ((area.width / width) as u16).clamp(2, 500),
            rows: ((area.height / height) as u16).clamp(1, 300),
        })
    }

    fn cell_width(mono: &gpui_kit::Font, font_size: Pixels, cx: &App) -> Pixels {
        let text = cx.text_system();
        text.ch_advance(text.resolve_font(mono), font_size)
            .unwrap_or(font_size * 0.6)
            .max(px(1.))
    }

    fn paint(
        self: &Rc<Self>,
        bounds: Bounds<Pixels>,
        open: bool,
        font_size: u8,
        window: &mut Window,
        cx: &mut App,
    ) -> pointer::Grid {
        let mono = font(Theme::global(cx).tokens.typography.mono);
        let h = line_height(font_size);
        let font_size = px(f32::from(font_size));
        let w = Self::cell_width(&mono, font_size, cx);
        if let Some(size) = Self::grid_size(bounds.size, w, h) {
            self.measured.set(size);
        }
        let mut screen = self.screen.borrow_mut();
        let frame = screen.display(true);
        let grid = pointer::Grid {
            origin: bounds.origin,
            width: w,
            height: h,
            cols: frame.cols,
            rows: frame.rows,
        };
        if frame.syncing {
            window.request_animation_frame();
        }
        let at = |x: usize, y: usize| bounds.origin + point(w * x, h * y);
        for &y in &frame.lines {
            frame.runs(y, |run| {
                let origin = at(run.column, y);
                if run.bg != BG {
                    let rect = Bounds::new(origin, size(w * run.width, h));
                    window.paint_quad(fill(rect, rgb(run.bg)));
                }
                if run.text.is_empty() {
                    return;
                }
                let mut face = mono.clone();
                if run.bold {
                    face = face.bold();
                }
                if run.italic {
                    face = face.italic();
                }
                let style = TextRun {
                    len: run.text.len(),
                    font: face,
                    color: rgb(run.fg).into(),
                    underline: run.underline.then_some(UnderlineStyle {
                        thickness: px(1.),
                        ..Default::default()
                    }),
                    strikethrough: run.strikeout.then_some(StrikethroughStyle {
                        thickness: px(1.),
                        ..Default::default()
                    }),
                    ..Default::default()
                };
                let line = window.text_system().shape_line(
                    run.text.to_owned().into(),
                    font_size,
                    &[style],
                    Some(w),
                );
                let _ = line.paint(origin, h, TextAlign::Left, None, window, cx);
            });
            if let Some(selected) = frame.selection(y) {
                let rect = Bounds::new(at(selected.start, y), size(w * selected.len(), h));
                window.paint_quad(fill(rect, rgba(0x769cff70)));
            }
        }

        if self
            .bell
            .get()
            .is_some_and(|t| t.elapsed() < Duration::from_millis(140))
        {
            window.paint_quad(outline(bounds, rgb(0xf5b84a), BorderStyle::Solid));
            window.request_animation_frame();
        }
        if !open || frame.cursor == CursorShape::Hidden {
            return grid;
        }
        if frame.blinking {
            if !self.blink_pending.replace(true) {
                let viewport = Rc::downgrade(self);
                window
                    .spawn(cx, async move |cx| {
                        cx.background_executor()
                            .timer(Duration::from_millis(550))
                            .await;
                        if let Some(viewport) = viewport.upgrade() {
                            viewport.blink_pending.set(false);
                            viewport.cursor_off.set(!viewport.cursor_off.get());
                            let _ = cx.update(|window, _| window.refresh());
                        }
                    })
                    .detach();
            }
            if self.cursor_off.get() {
                return grid;
            }
        }
        let origin = at(frame.cursor_x, frame.cursor_y);
        let cursor = match frame.cursor {
            CursorShape::Beam => Bounds::new(origin, size(px(2.), h)),
            CursorShape::Underline => {
                Bounds::new(origin + point(px(0.), h - px(2.)), size(w, px(2.)))
            }
            _ => Bounds::new(origin, size(w, h)),
        };
        window.paint_quad(if frame.cursor == CursorShape::HollowBlock {
            outline(cursor, rgb(0xaab8ff), BorderStyle::Solid)
        } else {
            fill(cursor, rgba(0xaab8ffb0))
        });
        grid
    }
}

fn line_height(font_size: u8) -> Pixels {
    px((f32::from(font_size) * 4. / 3.).round())
}

#[cfg(test)]
mod tests {
    use super::FIRST_TERM as TERM;
    use super::*;

    pub(super) fn primary(key: &'static str) -> Keystroke {
        let mut key = Keystroke::parse(key).unwrap();
        key.modifiers.platform = cfg!(target_os = "macos");
        key.modifiers.control = !key.modifiers.platform;
        key
    }

    pub(super) fn open(term: &mut Terminal, offset: u64, replay: u64) {
        term.start(7);
        let offer = SessionEvent::TerminalAvailable { terminals: vec![] };
        assert!(matches!(
            term.event(7, &offer).as_slice(),
            [Command::TerminalOpen { resume: None, .. }]
        ));
        assert!(term.event(7, &offer).is_empty());
        term.event(
            7,
            &SessionEvent::TerminalOpened {
                term: TERM,
                token: "ab".repeat(16),
                offset,
                number: 4,
                replay,
            },
        );
    }

    pub(super) fn output(data: &str, bytes: u32) -> SessionEvent {
        SessionEvent::TerminalOutput {
            term: TERM,
            data: data.into(),
            bytes,
        }
    }

    #[test]
    fn ack_uses_wire_bytes_and_only_live_queries_get_replies() {
        let mut term = Terminal::new();
        let offset = 1_u64 << 42;
        open(&mut term, offset, offset + 5);
        assert!(term.paste(7, "not yet").is_none());
        let data = output("\u{fffd}\x1b[6n", 5);
        assert!(term.event(8, &data).is_empty());
        assert_eq!(
            term.event(7, &data),
            [Command::TerminalAck {
                sid: 7,
                term: TERM,
                offset: offset + 5,
            }]
        );
        assert_eq!(
            term.event(7, &output("\x1b[6n", 4)),
            [
                Command::TerminalAck {
                    sid: 7,
                    term: TERM,
                    offset: offset + 9,
                },
                Command::TerminalInput {
                    sid: 7,
                    term: TERM,
                    data: "\x1b[1;2R".into(),
                }
            ]
        );
        term.event(
            7,
            &SessionEvent::closed(airhand_link::Problem::SessionEnded),
        );
        assert!(matches!(
            term.start(8).as_slice(),
            [Command::TerminalOpen { resume: Some(r), .. }]
                if r.offset == offset + 9 && r.token == "ab".repeat(16)
        ));
    }

    #[test]
    fn gpui_input_obeys_modes_and_stops_on_exit() {
        let mut term = Terminal::new();
        open(&mut term, 0, 0);
        term.event(7, &output("\x1b[?1h\x1b[?2004h\x07", 14));
        assert!(term.tabs[0].viewport.bell.get().is_some());
        let input = |data: &str| {
            [Command::TerminalInput {
                sid: 7,
                term: TERM,
                data: data.into(),
            }]
        };
        for (key, expected) in [
            ("up", "\x1bOA"),
            ("ctrl-right", "\x1b[1;5C"),
            ("ctrl-c", "\x03"),
            ("ctrl-c->中", "\x03"),
            ("ctrl-alt-q->@", "@"),
            ("ctrl-space", "\0"),
            ("ctrl-backspace", "\x08"),
            ("delete", "\x1b[3~"),
            ("pagedown", "\x1b[6~"),
            ("numpadenter", "\r"),
            ("shift-tab", "\x1b[Z"),
            ("shift-x", "X"),
            ("alt-f12", "\x1b[24;3~"),
            ("a->好", "好"),
        ] {
            assert_eq!(
                term.key(7, &Keystroke::parse(key).unwrap()),
                input(expected)
            );
        }
        assert_eq!(
            term.paste(7, "a\nb\x1b").as_slice(),
            input("\x1b[200~a\rb\x1b[201~")
        );
        assert!(term.paste(7, &"x".repeat(MAX_TERMINAL_INPUT)).is_none());
        term.event(
            7,
            &SessionEvent::TerminalExited {
                term: TERM,
                code: Some(42),
            },
        );
        assert!(term.tabs[0].notice.as_deref().unwrap().contains("42"));
        assert!(term.key(7, &Keystroke::parse("enter").unwrap()).is_empty());
        assert!(term.paste(7, "text").is_none());
        assert!(term.event(7, &output("late", 4)).is_empty());
        assert!(term.start(8).is_empty());
        assert!(matches!(term.tabs[0].phase, Phase::Stopped));
    }

    #[test]
    fn shift_navigation_browses_history_but_does_not_steal_tui_keys() {
        let mut term = Terminal::new();
        open(&mut term, 0, 0);
        let rows = term.tabs[0].size.rows as usize;
        term.event(7, &output(&"line\r\n".repeat(rows * 3), 432));
        let key = |s| Keystroke::parse(s).unwrap();
        for (name, offset) in [
            ("shift-pageup", rows),
            ("shift-home", rows * 2 + 1),
            ("shift-pagedown", rows + 1),
            ("shift-end", 0),
        ] {
            assert!(term.key(7, &key(name)).is_empty());
            assert_eq!(
                term.tabs[0].viewport.screen.borrow().history_offset(),
                offset
            );
        }
        term.event(7, &output("\x1b[?1049h", 8));
        assert_eq!(
            term.key(7, &key("shift-pageup")),
            [Command::TerminalInput {
                sid: 7,
                term: TERM,
                data: "\x1b[5;2~".into()
            }]
        );
    }

    #[test]
    fn layout_changes_resize_both_ends_once() {
        let mut term = Terminal::new();
        open(&mut term, 0, 0);
        let size = TermSize { cols: 95, rows: 32 };
        term.tabs[0].viewport.measured.set(size);
        let event = SessionEvent::TerminalAvailable { terminals: vec![] };
        assert_eq!(
            term.event(7, &event),
            [Command::TerminalResize {
                sid: 7,
                term: TERM,
                size
            }]
        );
        assert!(term.event(7, &event).is_empty());
        let mut screen = term.tabs[0].viewport.screen.borrow_mut();
        let frame = screen.display(true);
        assert_eq!((frame.cols, frame.rows), (95, 32));
    }

    #[test]
    fn reconnect_does_not_repeat_an_unconfirmed_creation() {
        let mut term = Terminal::new();
        let empty = SessionEvent::TerminalAvailable { terminals: vec![] };
        term.start(7);
        assert!(matches!(
            term.event(7, &empty).as_slice(),
            [Command::TerminalOpen { resume: None, .. }]
        ));
        term.event(
            7,
            &SessionEvent::closed(airhand_link::Problem::SessionEnded),
        );
        term.start(8);
        assert!(term.event(8, &empty).is_empty());
        assert!(matches!(term.panel, Some(Panel::Resume(0))));
        assert!(matches!(
            term.key(8, &Keystroke::parse("n").unwrap()).as_slice(),
            [Command::TerminalOpen { term: 2, .. }]
        ));
    }

    #[test]
    fn a_late_offer_does_not_spawn_an_extra_shell() {
        let mut term = Terminal::new();
        term.start(7);
        term.waiting = Some(Instant::now() - Duration::from_secs(20));
        let tick = SessionEvent::Stats {
            fps: 0.,
            kbps: 0.,
            rtt_ms: None,
            jitter_ms: None,
            stall_pct: 0.,
            width: 0,
            height: 0,
            frames: 0,
            direct: false,
            route: airhand_link::direct::controller::RouteStats {
                policy: Default::default(),
                state: airhand_proto::session::PathState::Waiting,
                round: 0,
                local_observed: None,
                peer_observed: None,
                family: None,
                relay_ms: None,
                direct_ms: None,
            },
        };
        assert!(term.event(7, &tick).is_empty());
        assert!(term.waiting.is_some());
        assert!(term.key(7, &primary("shift-t")).is_empty());
        let offer = SessionEvent::TerminalAvailable {
            terminals: vec![AvailableTerminal {
                number: 4,
                token: "ab".repeat(16),
            }],
        };
        assert!(matches!(
            term.event(7, &offer).as_slice(),
            [Command::TerminalOpen { resume: Some(r), .. }] if r.token == "ab".repeat(16)
        ));
        assert!(term.waiting.is_none());
    }

    #[test]
    fn detached_shells_beyond_the_first_page_can_be_resumed() {
        let mut term = Terminal::new();
        term.start(7);
        term.event(
            7,
            &SessionEvent::TerminalAvailable {
                terminals: (1..=9)
                    .map(|number| AvailableTerminal {
                        number,
                        token: format!("{number:032x}"),
                    })
                    .collect(),
            },
        );
        term.key(7, &Keystroke::parse("pagedown").unwrap());
        assert!(matches!(
            term.key(7, &Keystroke::parse("1").unwrap()).as_slice(),
            [Command::TerminalOpen { resume: Some(r), .. }] if r.token == format!("{:032x}", 9)
        ));
    }

    #[test]
    fn detached_shell_choice_and_failure_are_explicit() {
        let mut term = Terminal::new();
        let offer = SessionEvent::TerminalAvailable {
            terminals: (1..=2)
                .map(|number| AvailableTerminal {
                    number,
                    token: format!("{number:032x}"),
                })
                .collect(),
        };
        assert!(term.event(7, &offer).is_empty());
        assert!(term.start(7).is_empty());
        assert!(term.event(7, &offer).is_empty());
        assert!(term.key(7, &Keystroke::parse("3").unwrap()).is_empty());
        assert!(matches!(
            term.key(7, &Keystroke::parse("2").unwrap()).as_slice(),
            [Command::TerminalOpen { resume: Some(r), .. }]
                if r.token == format!("{:032x}", 2) && r.offset == 0
        ));
        term.event(
            7,
            &SessionEvent::TerminalFailed {
                term: TERM,
                error: TermError::SpawnFailed,
                detail: Some("missing shell".into()),
            },
        );
        let notice = term.tabs[0].notice.as_deref().unwrap();
        assert!(notice.contains(tr("启动", "start")) && notice.contains("missing shell"));
        assert!(term.paste(7, "text").is_none());
    }
}
