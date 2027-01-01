//! Commands target stable tab IDs, never positions in a previous frame.

use super::*;
use gpui_kit::{KeyBinding, NoAction};

pub(super) const MIN_FONT: u8 = 8;
pub(super) const MAX_FONT: u8 = 28;
pub(super) const PAGE_SIZE: usize = 8;

pub(crate) const INPUT_CONTEXT: &str = "RemoteTerminalInput";

// GPUI resolves actions before even capture_key_down. Suppress Root's focus
// traversal and copy, and the component menu/inspector shortcuts, only at the
// live terminal. The original key (including repeat) then reaches Remote::key.
pub(crate) fn input_bindings() -> impl Iterator<Item = KeyBinding> {
    let copy = if cfg!(target_os = "macos") {
        "cmd-c"
    } else {
        "ctrl-c"
    };
    ["tab", "shift-tab", copy, "shift-f10", "ctrl-shift-i"]
        .into_iter()
        .map(|key| KeyBinding::new(key, NoAction, Some(INPUT_CONTEXT)))
}

#[cfg(test)]
mod tests;

#[derive(Clone, Copy)]
pub(crate) struct Control {
    pub(super) term: Option<u32>,
    panel: Option<Panel>,
    pub(crate) op: Op,
}

#[derive(Clone, Copy)]
pub(crate) enum Op {
    Smaller,
    Larger,
    Reset,
    Select(u32),
    New,
    Choose,
    Page(usize),
    Resume(u32),
    ResumeAll,
    RequestEnd,
    Confirm,
    Cancel,
    CloseStopped,
    DismissNotice,
    Bottom,
    Safety,
    Rename,
    SaveName,
    // The session window owns these platform actions.
    Copy,
    Paste,
    Fullscreen,
    Disconnect,
}

impl Terminal {
    pub(crate) fn action(&self, op: Op) -> Control {
        Control {
            term: self.active_id(),
            panel: self.panel,
            op,
        }
    }

    pub(crate) fn current_action(&self, sid: u32, control: Control) -> bool {
        self.sid == Some(sid) && self.active_id() == control.term && self.panel == control.panel
    }

    pub(crate) fn cancel_confirmation(&mut self) {
        self.panel = (self.tabs.is_empty() && self.waiting.is_none()).then_some(Panel::Resume(0));
        self.bind_pointer();
    }

    pub(crate) fn editing_name(&self) -> Option<&str> {
        (self.panel == Some(Panel::Rename)).then(|| self.tabs[self.active].name.as_str())
    }

    pub(crate) fn save_name(&mut self, text: &str) {
        if self.panel == Some(Panel::Rename) {
            self.tabs[self.active].name = text
                .trim()
                .chars()
                .filter(|c| {
                    !c.is_control()
                        && !matches!(*c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
                })
                .take(32)
                .collect();
            self.cancel_confirmation();
        }
    }

    pub(super) fn can_add(&self) -> bool {
        self.tabs.len() < MAX_TERMINALS && (self.waiting.is_none() || !self.tabs.is_empty())
    }

    fn leave_tab(&self, sid: u32, commands: &mut Vec<Command>) {
        commands.extend(self.release_pointer(sid));
        if let Some(tab) = self.current() {
            // GPUI's last paint listeners may still be alive after a shortcut.
            tab.viewport.pointer.borrow_mut().bind(None);
        }
    }

    pub(crate) fn control(&mut self, sid: u32, control: Control) -> Vec<Command> {
        let mut commands = Vec::new();
        if !self.current_action(sid, control) {
            return commands;
        }
        let choosing = matches!(self.panel, Some(Panel::Resume(_)));
        match control.op {
            Op::Cancel => self.cancel_confirmation(),
            Op::Confirm if self.panel == Some(Panel::End) => {
                let tab = &mut self.tabs[self.active];
                // Close has no acknowledgement. Never reattach on a retry or
                // claim the host received it. Leave the final output readable.
                commands.push(Command::TerminalClose {
                    sid,
                    term: tab.term,
                });
                tab.stop(tr("已请求结束远程终端。", "Shell termination requested.").into());
                self.panel = None;
            }
            Op::Page(start) if choosing && start < self.available.len() => {
                self.panel = Some(Panel::Resume(start));
            }
            Op::New if self.can_add() && (choosing || self.panel.is_none()) => {
                self.leave_tab(sid, &mut commands);
                if let Some(open) = self.add(sid, None) {
                    commands.push(open);
                    self.active = self.tabs.len() - 1;
                    self.panel = None;
                }
            }
            Op::Resume(number) if choosing && self.can_add() => {
                if let Some(i) = self.available.iter().position(|t| t.number == number) {
                    let choice = self.available.remove(i);
                    if let Some(open) = self.add(sid, Some(choice)) {
                        commands.push(open);
                        self.active = self.tabs.len() - 1;
                        self.panel = None;
                    }
                }
            }
            Op::ResumeAll
                if choosing
                    && !self.available.is_empty()
                    && self.tabs.len() + self.available.len() <= MAX_TERMINALS =>
            {
                let first = self.tabs.len();
                for choice in std::mem::take(&mut self.available) {
                    commands.extend(self.add(sid, Some(choice)));
                }
                if self.tabs.len() > first {
                    self.active = first;
                    self.panel = None;
                }
            }
            Op::Safety if self.panel.is_none() || (choosing && self.tabs.is_empty()) => {
                // The identity must also be verifiable before accepting an offer.
                self.leave_tab(sid, &mut commands);
                self.panel = Some(Panel::Safety);
            }
            _ if self.panel.is_some() => return commands,
            Op::Smaller => self.font_size = (self.font_size - 1).max(MIN_FONT),
            Op::Larger => self.font_size = (self.font_size + 1).min(MAX_FONT),
            Op::Reset => self.font_size = DEFAULT_FONT,
            Op::Select(id) => {
                if let Some(i) = self.tabs.iter().position(|t| t.term == id)
                    && i != self.active
                {
                    self.leave_tab(sid, &mut commands);
                    self.active = i;
                    self.tabs[i].unread = false;
                }
            }
            Op::CloseStopped
                if self
                    .current()
                    .is_some_and(|t| matches!(t.phase, Phase::Stopped)) =>
            {
                self.tabs.remove(self.active);
                self.active = self.active.min(self.tabs.len().saturating_sub(1));
                if let Some(tab) = self.tabs.get_mut(self.active) {
                    tab.unread = false;
                } else if self.waiting.is_none() {
                    self.panel = Some(Panel::Resume(0));
                }
            }
            Op::RequestEnd if self.accepts_input(sid) => {
                self.leave_tab(sid, &mut commands);
                self.panel = Some(Panel::End);
            }
            Op::Choose if !self.available.is_empty() && self.can_add() => {
                self.leave_tab(sid, &mut commands);
                self.panel = Some(Panel::Resume(0));
            }
            Op::Rename if self.current().is_some() => {
                self.leave_tab(sid, &mut commands);
                self.panel = Some(Panel::Rename);
            }
            Op::DismissNotice => {
                if let Some(tab) = self.tabs.get_mut(self.active) {
                    tab.notice = None;
                }
            }
            Op::Bottom => {
                if let Some(tab) = self.current() {
                    tab.viewport
                        .screen
                        .borrow_mut()
                        .scroll_history(Scroll::Bottom);
                }
            }
            _ => (),
        }
        self.bind_pointer();
        commands
    }

    pub(crate) fn window_shortcut(&self, key: &Keystroke) -> Option<Control> {
        let m = key.modifiers;
        // Extra modifiers (including AltGr) must never trigger a clipboard read.
        let clipboard = m == Modifiers::control_shift()
            || (cfg!(target_os = "macos") && m == Modifiers::command());
        let op = match key.key.as_str() {
            "c" | "C" if clipboard => Op::Copy,
            "v" | "V" if clipboard => Op::Paste,
            "f11" | "F11" if !m.modified() => Op::Fullscreen,
            _ => return None,
        };
        Some(self.action(op))
    }

    pub(super) fn shortcut(&self, key: &Keystroke) -> Option<Control> {
        let m = key.modifiers;
        let primary = !m.alt
            && !m.function
            && if cfg!(target_os = "macos") {
                m.platform && !m.control
            } else {
                m.control && !m.platform
            };
        let op = match key.key.as_str() {
            "escape" | "esc" if self.panel.is_some() => Op::Cancel,
            "enter" | "return" | "numpadenter"
                if primary && m.shift && self.panel == Some(Panel::End) =>
            {
                Op::Confirm
            }
            _ if matches!(self.panel, Some(Panel::End | Panel::Safety | Panel::Rename)) => {
                return None;
            }
            "t" | "T" | "n" | "N" if primary && m.shift => Op::New,
            key if let Some(Panel::Resume(start)) = self.panel
                && !m.modified() =>
            {
                match key {
                    "n" => Op::New,
                    "a" => Op::ResumeAll,
                    "pageup" => Op::Page(start.saturating_sub(PAGE_SIZE)),
                    "pagedown" => Op::Page(start + PAGE_SIZE),
                    _ => {
                        let index = key.parse::<usize>().ok()?.checked_sub(1)?;
                        if index >= PAGE_SIZE {
                            return None;
                        }
                        Op::Resume(self.available.get(start + index)?.number)
                    }
                }
            }
            _ if self.panel.is_some() => return None,
            "tab" if m.control && !m.alt && !m.platform && !m.function && !self.tabs.is_empty() => {
                let count = self.tabs.len();
                let delta = if m.shift { count - 1 } else { 1 };
                Op::Select(self.tabs[(self.active + delta) % count].term)
            }
            "+" | "=" | "numpadadd" if primary => Op::Larger,
            "-" | "numpadsubtract" if primary && !m.shift => Op::Smaller,
            "0" | "numpad0" if primary && !m.shift => Op::Reset,
            "r" | "R" if primary && m.shift => Op::Rename,
            "o" | "O" if primary && m.shift && !self.available.is_empty() => Op::Choose,
            "e" | "E" if primary && m.shift => Op::RequestEnd,
            "w" | "W" if primary && m.shift => {
                if self
                    .current()
                    .is_some_and(|t| matches!(t.phase, Phase::Stopped))
                {
                    Op::CloseStopped
                } else {
                    Op::RequestEnd
                }
            }
            _ => return None,
        };
        Some(self.action(op))
    }
}
