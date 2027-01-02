//! A mode is not a capture grant. Only an accepted press in the live picture
//! enables Auto; the host cannot capture a pointer just by hiding its cursor.
use super::*;
use crate::gaming::MouseLock;
use airhand_profile::MouseMode;
use std::time::Instant;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Mode {
    #[default]
    Auto,
    Desktop,
    // A saved Game preference is not a grant. Only a fresh press on an
    // interactive tile can transition it to the live Game mode.
    GameOnClick,
    Game,
}

impl Mode {
    fn draw_cursor(self, platform_default: bool, captured: bool) -> bool {
        match self {
            Self::Auto | Self::GameOnClick => platform_default,
            Self::Desktop => false,
            Self::Game => captured || platform_default,
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::Auto => tr(
                "点击画面后按需锁定。长按 Ctrl+Alt+Shift 释放。",
                "Click to allow auto-lock. Hold Ctrl+Alt+Shift to release.",
            ),
            Self::Desktop => tr(
                "始终使用本地指针，不锁定鼠标。",
                "Always use the local pointer. Never lock.",
            ),
            Self::GameOnClick => tr(
                "点击画面锁定鼠标。长按 Ctrl+Alt+Shift 释放。",
                "Click to lock the mouse. Hold Ctrl+Alt+Shift to release.",
            ),
            Self::Game => tr(
                "锁定鼠标，使用远端光标。长按 Ctrl+Alt+Shift 释放。",
                "Use the remote cursor. Hold Ctrl+Alt+Shift to release.",
            ),
        }
    }
}

// A button drag needs an immediate lock. Without buttons, wait for continuous
// motion: typing and video playback can briefly hide a perfectly normal cursor.
const HIDDEN_MOTION: Duration = Duration::from_millis(300);
const MOTION_GAP: Duration = Duration::from_millis(150);

#[derive(Default)]
enum Gesture {
    #[default]
    Idle,
    // Unlike an initial GameOnClick, a resume click is entirely local.
    Paused,
    Clicked,
    Moving {
        start: Instant,
        last: Instant,
    },
}

#[derive(Default)]
pub(super) struct Mouse {
    mode: Mode,
    gesture: Gesture,
    pub(super) buttons: input::MouseButtons,
    pub(super) lock: Option<MouseLock>,
}

impl Mouse {
    pub(super) fn new(preference: MouseMode) -> Self {
        Self {
            mode: match preference {
                MouseMode::Auto => Mode::Auto,
                MouseMode::Desktop => Mode::Desktop,
                MouseMode::Game => Mode::GameOnClick,
            },
            ..Default::default()
        }
    }

    pub(super) fn game(&self) -> bool {
        self.mode == Mode::Game
    }

    pub(super) fn local_only(&self) -> bool {
        self.mode == Mode::Desktop
    }

    pub(super) fn capturing(&self) -> bool {
        // Includes a pending Wayland lock and native cancellation awaiting
        // cleanup. Idle Auto must not pin the toolbar or arm the hold timer.
        self.game() || self.lock.is_some()
    }

    pub(super) fn paused(&self) -> bool {
        matches!(self.gesture, Gesture::Paused)
    }

    fn pause(&mut self) -> Vec<InputEvent> {
        self.lock = None;
        if self.game() {
            self.mode = Mode::GameOnClick;
        }
        self.gesture = Gesture::Paused;
        // The physical releases may land in another application after the
        // pointer is freed. Only unwind buttons we actually forwarded.
        MouseButton::all()
            .into_iter()
            .filter_map(|b| self.buttons.edge(b, false))
            .collect()
    }

    fn resume(&mut self) -> bool {
        if !self.paused() {
            return false;
        }
        self.gesture = Gesture::Idle;
        self.activate();
        true
    }

    pub(super) fn stop_motion(&mut self) {
        if matches!(self.gesture, Gesture::Moving { .. }) {
            self.gesture = Gesture::Clicked;
        }
    }

    pub(super) fn disarm(&mut self) {
        self.lock = None;
        if !self.paused() {
            self.gesture = Gesture::Idle;
        }
        if self.game() {
            self.mode = Mode::Desktop;
        }
    }

    fn activate(&mut self) {
        match self.mode {
            Mode::GameOnClick => self.mode = Mode::Game,
            Mode::Auto => self.gesture = Gesture::Clicked,
            Mode::Desktop | Mode::Game => {}
        }
    }

    fn wants_lock(&mut self, hidden: bool, locked: bool, motion: Option<Instant>) -> bool {
        if self.mode != Mode::Auto {
            return self.game();
        }
        if locked || !hidden {
            self.stop_motion();
            // Never switch to absolute coordinates mid-drag, even if the
            // host briefly reports a visible or in-frame cursor.
            return locked && (hidden || !self.buttons.is_empty());
        }
        if matches!(self.gesture, Gesture::Idle | Gesture::Paused) {
            return false;
        }
        if !self.buttons.is_empty() {
            return true;
        }
        let Some(now) = motion else { return false };
        let start = match self.gesture {
            Gesture::Moving { start, last } if now.duration_since(last) <= MOTION_GAP => start,
            _ => now,
        };
        self.gesture = Gesture::Moving { start, last: now };
        now.duration_since(start) >= HIDDEN_MOTION
    }
}

impl Remote {
    pub(super) fn locked(&self) -> bool {
        self.mouse.lock.as_ref().is_some_and(MouseLock::is_active)
    }

    pub(super) fn cursor_in_video(&self) -> bool {
        self.mouse
            .mode
            .draw_cursor(self.settings.draw_cursor, self.mouse.lock.is_some())
    }

    fn sync_cursor_setting(&self, before: bool) {
        if before != self.cursor_in_video()
            && let Some(sid) = self.sid()
        {
            self.send_settings(sid);
        }
    }

    pub(super) fn release_mouse(&mut self) {
        let before = self.cursor_in_video();
        self.mouse.disarm();
        self.mouse.buttons = Default::default();
        self.sync_cursor_setting(before);
    }

    pub(super) fn pause_mouse(&mut self) -> Vec<InputEvent> {
        if !self.mouse.capturing() {
            return Vec::new();
        }
        let before = self.cursor_in_video();
        self.pan.stop();
        self.cursor.cancel();
        let buttons = self.mouse.pause();
        self.sync_cursor_setting(before);
        buttons
    }

    /// Only a fresh left press on a controllable tile can restore a paused
    /// lease. Never feed that press through the normal drag/click path.
    pub(super) fn resume_capture(&mut self, w: &Window, cx: &mut Context<Self>) -> bool {
        if self.blocking_panel() || !self.can_lock(w) {
            return self.keyboard.shortcuts_paused() || self.mouse.paused();
        }
        let keyboard = self.keyboard.resume_shortcuts();
        self.check_keyboard(w, cx);
        let before = self.cursor_in_video();
        let mouse = self.mouse.resume();
        if mouse && (self.mouse.game() || self.cursor.hidden()) {
            self.start_input(w, tools::GameInput::Mouse, cx);
            self.sync_cursor_setting(before);
        }
        keyboard || mouse
    }

    pub(super) fn mouse_labels(&self) -> (&'static str, &'static str) {
        if self.mouse.paused() {
            return (
                tr("点击画面恢复鼠标", "Click video to resume the mouse"),
                tr("已暂停", "Paused"),
            );
        }
        if self.locked() {
            return (
                tr(
                    "鼠标已锁定 · 长按 Ctrl+Alt+Shift 释放",
                    "Mouse locked · Hold Ctrl+Alt+Shift to release",
                ),
                tr("已锁定", "Locked"),
            );
        }
        let title = match self.mouse.mode {
            Mode::Auto => tr("鼠标 · 自动", "Mouse · Auto"),
            Mode::Desktop => tr("鼠标 · 桌面", "Mouse · Desktop"),
            Mode::GameOnClick => tr("游戏 · 点击画面锁定", "Game · Click the picture to lock"),
            Mode::Game => tr(
                "移入画面锁定 · 长按 Ctrl+Alt+Shift 取消",
                "Move onto video to lock · Hold Ctrl+Alt+Shift to cancel",
            ),
        };
        (title, tr("鼠标", "Mouse"))
    }

    pub(super) fn mouse_panel(&self, sid: u32, cx: &mut Context<Self>) -> Div {
        let current = self.mouse.mode;
        let mut choices = tools::grid(3);
        for (mode, label) in [
            (Mode::Auto, tr("自动", "Auto")),
            (Mode::Desktop, tr("桌面", "Desktop")),
            (Mode::Game, tr("游戏", "Game")),
        ] {
            let selected = current == mode || (current == Mode::GameOnClick && mode == Mode::Game);
            let choice = tools::toggle(cx, ("mouse-mode", mode as usize), label, selected)
                .w_full()
                .min_w_0()
                .accessibility_label(label)
                .on_click(cx.listener(move |this, _, w, cx| {
                    if this.sid() != Some(sid)
                        || this.dock.panel != Some(Panel::Mouse)
                        || this.mouse.mode != current
                        || !w.is_window_active()
                        || !this.mouse.buttons.is_empty()
                    {
                        return;
                    }
                    w.focus(&this.focus, cx);
                    if !this.can_lock(w) || this.mouse.lock.is_some() {
                        return;
                    }
                    let before = this.cursor_in_video();
                    this.mouse.gesture = Gesture::Idle;
                    this.mouse.mode = mode;
                    if mode == Mode::Game {
                        this.switch_panel(w);
                        this.lock_for_game(w, cx);
                    }
                    this.sync_cursor_setting(before);
                    cx.notify();
                }));
            choices = choices.child(tools::help(choice, mode.description(), cx));
        }
        // Preview the effect before Game takes the pointer. Keep both lines
        // reserved so a bottom-docked panel doesn't move under the mouse.
        let description = self.dock.help.unwrap_or_else(|| current.description());
        column()
            .w_full()
            .gap_2()
            .child(choices)
            .child(tools::caption(description).px_1().h(px(36.)))
    }

    fn lock_for_game(&mut self, w: &Window, cx: &mut Context<Self>) {
        // Wayland cannot warp from the toolbar into the picture. Wait for
        // the pointer to enter a live tile before requesting the constraint.
        #[cfg(target_os = "linux")]
        if raw_window_handle::HasWindowHandle::window_handle(w)
            .is_ok_and(|h| crate::gaming::wayland(&h))
        {
            return;
        }
        self.start_input(w, tools::GameInput::Mouse, cx);
    }

    pub(super) fn sync_mouse(&mut self, moved: bool, w: &Window, cx: &mut Context<Self>) {
        if self.mouse.capturing() {
            self.check_mouse(w);
        } else if matches!(self.mouse.gesture, Gesture::Idle | Gesture::Paused) {
            return;
        }
        let locked = self.locked();
        let hidden = self.cursor.hidden();
        if !locked
            && (hidden || self.mouse.game())
            && (self.blocking_panel()
                || !w.is_window_hovered()
                || self.pointer_at(w.mouse_position(), w).is_none())
        {
            self.mouse.stop_motion();
            return;
        }
        let motion = (moved && hidden && !locked).then(Instant::now);
        let want = self.mouse.wants_lock(hidden, locked, motion);
        if want == locked {
            return;
        }
        if want {
            let before = self.cursor_in_video();
            self.start_input(w, tools::GameInput::Mouse, cx);
            self.sync_cursor_setting(before);
            if !self.locked() {
                return;
            }
        } else {
            // Auto releases without changing the video subscription or
            // revoking the click. The last up has already been forwarded.
            self.mouse.lock = None;
            if !self.keyboard.locked() {
                self.keyboard.interrupt_hold();
            }
        }
        cx.notify();
    }

    pub(super) fn pointer_at(&self, position: Point<Pixels>, w: &Window) -> Option<InputEvent> {
        if self.locked() || self.dock.blocks(position) || !self.viewport(w).contains(position) {
            return None;
        }
        hit_test(&self.tiles, position)
    }

    pub(super) fn mouse_button(
        &mut self,
        key: MouseButton,
        position: Point<Pixels>,
        down: bool,
        w: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.mouse.paused() || (!down && self.mouse.buttons.is_empty()) {
            return;
        }
        if self.mouse.lock.is_some() && !self.locked() {
            // Native cancellation can precede GPUI focus/keyboard delivery.
            // Do not turn a stale up into an absolute move or a new grant.
            self.release();
            cx.notify();
            return;
        }
        let at = self.pointer_at(position, w);
        if down
            && (!w.is_window_active() || !self.interactive() || (at.is_none() && !self.locked()))
        {
            return;
        }
        let Some(edge) = self.mouse.buttons.edge(key, down) else {
            return;
        };
        if down {
            self.keyboard.interrupt_hold();
        }
        let at = if !down && at.is_none() && controls::focused(&self.focus, w) {
            self.drag_position(self.drag_client, position, w, cx)
        } else {
            at
        };
        if down && at.is_some() && !self.blocking_panel() && self.can_lock(w) {
            self.mouse.activate();
            self.sync_mouse(false, w, cx);
        }
        self.input(button_batch(at, edge, self.locked()));
        if !down {
            self.sync_mouse(false, w, cx);
            self.refresh_cursor(w, cx);
        }
    }
}

// Deciding to lock on the press itself must also suppress its absolute
// position. Conversely an up outside the picture still completes a drag.
fn button_batch(at: Option<InputEvent>, edge: InputEvent, locked: bool) -> Vec<InputEvent> {
    match at {
        Some(position) if !locked => vec![position, edge],
        _ => vec![edge],
    }
}

#[cfg(test)]
mod tests;
