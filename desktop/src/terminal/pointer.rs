//! A gesture belongs either to the local selection or to the PTY from
//! mouse-down through release, even if Shift changes or the pointer leaves.

use std::rc::Rc;

use airhand_link::controller::Command;
use airhand_terminal::input::{Mouse, MouseButton as Button, SHIFT};
use airhand_terminal::{Screen, Scroll, Side};
use gpui_kit::{
    App, CursorStyle, Hitbox, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    Pixels, Point, ScrollEvent, Window,
};

use super::{Viewport, modifiers};

#[derive(Clone, Copy)]
pub(super) struct Grid {
    pub origin: Point<Pixels>,
    pub width: Pixels,
    pub height: Pixels,
    pub cols: usize,
    pub rows: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Hit {
    x: usize,
    y: usize,
    side: Side,
}

impl Grid {
    fn hit(self, position: Point<Pixels>) -> Hit {
        let delta = position - self.origin;
        let col = delta.x / self.width;
        let x = (col as usize).min(self.cols - 1);
        Hit {
            x,
            y: ((delta.y / self.height) as usize).min(self.rows - 1),
            side: if col - (x as f32) < 0.5 {
                Side::Left
            } else {
                Side::Right
            },
        }
    }
}

fn button(button: MouseButton) -> Option<Button> {
    Some(match button {
        MouseButton::Left => Button::Left,
        MouseButton::Middle => Button::Middle,
        MouseButton::Right => Button::Right,
        MouseButton::Navigate(_) => return None,
    })
}

#[derive(Clone, Copy)]
enum Event {
    Down(Button, usize),
    Move,
    Up(Button),
    Wheel(f32),
}

#[derive(Clone, Copy)]
enum Drag {
    Select,
    Report(Button),
}

impl Drag {
    fn button(self) -> Button {
        match self {
            Self::Select => Button::Left,
            Self::Report(button) => button,
        }
    }
}

#[derive(Default)]
pub(super) struct Pointer {
    live: Option<(u32, u32)>,
    drag: Option<Drag>,
    last: Option<Hit>,
    remainder: f32,
}

impl Pointer {
    pub(super) fn bind(&mut self, live: Option<(u32, u32)>) {
        if live != self.live {
            *self = Self {
                live,
                ..Self::default()
            };
        }
    }

    pub(super) fn release(&mut self, sid: u32, screen: &mut Screen) -> Option<Command> {
        self.remainder = 0.;
        self.handle(sid, screen, Event::Up(self.drag?.button()), self.last?, 0)
    }

    fn handle(
        &mut self,
        sid: u32,
        screen: &mut Screen,
        event: Event,
        at: Hit,
        mods: u8,
    ) -> Option<Command> {
        let term = match self.live {
            Some((bound, term)) if bound == sid => Some(term),
            Some(_) => return None,
            None => None,
        };
        let live = term.is_some();
        let local = !live || mods & SHIFT != 0;
        let Hit { x, y, side } = at;
        let data = match event {
            Event::Down(button, clicks) => {
                if self.drag.is_some() {
                    return None;
                }
                self.last = Some(at);
                if !local && screen.mouse_reporting() {
                    self.drag = Some(Drag::Report(button));
                    screen.clear_selection();
                    screen.mouse(Mouse::Press(button), x, y, mods)?
                } else {
                    if button == Button::Left {
                        self.drag = Some(Drag::Select);
                        screen.start_selection(x, y, side, clicks);
                    }
                    return None;
                }
            }
            Event::Move => {
                let previous = self.last.replace(at);
                let held = match self.drag {
                    Some(Drag::Select) => {
                        screen.update_selection(x, y, side);
                        return None;
                    }
                    Some(Drag::Report(button)) => Some(button),
                    None if local => return None,
                    None => None,
                };
                // The PTY sees cells, not pixels or half-cell selection edges.
                if !live || previous.is_some_and(|p| p.x == x && p.y == y) {
                    return None;
                }
                screen.mouse(Mouse::Move(held), x, y, mods)?
            }
            Event::Up(button) => {
                if self.drag?.button() != button {
                    return None;
                }
                self.last = None;
                match self.drag.take()? {
                    Drag::Select => {
                        screen.update_selection(x, y, side);
                        return None;
                    }
                    Drag::Report(_) if !live => return None,
                    Drag::Report(_) => screen.mouse(Mouse::Release(button), x, y, mods)?,
                }
            }
            Event::Wheel(delta) => {
                let lines = delta + self.remainder;
                self.remainder = lines.fract();
                let lines = lines as i32;
                if lines == 0 {
                    return None;
                }
                let selecting = matches!(self.drag, Some(Drag::Select));
                if local || selecting {
                    screen.scroll_history(Scroll::Delta(lines));
                    if selecting {
                        self.last = Some(at);
                        screen.update_selection(x, y, side);
                    }
                    return None;
                }
                screen.scroll(lines, x, y, mods)
            }
        };
        (!data.is_empty()).then_some(Command::TerminalInput {
            sid,
            term: term?,
            data,
        })
    }
}

pub(super) fn listen(
    viewport: Rc<Viewport>,
    grid: Grid,
    hitbox: Hitbox,
    sid: u32,
    send: impl Fn(Command) + 'static,
    window: &mut Window,
) {
    let reporting = viewport
        .pointer
        .borrow()
        .live
        .is_some_and(|(s, _)| s == sid)
        && viewport.screen.borrow().mouse_reporting();
    window.set_cursor_style(
        if reporting {
            CursorStyle::Arrow
        } else {
            CursorStyle::IBeam
        },
        &hitbox,
    );
    let id = hitbox.id;
    let dispatch = Rc::new({
        let viewport = viewport.clone();
        move |event: Event, position, mods: Modifiers, window: &mut Window, cx: &mut App| {
            if !window.is_window_active() && !matches!(event, Event::Up(_)) {
                return;
            }
            let command = viewport.pointer.borrow_mut().handle(
                sid,
                &mut viewport.screen.borrow_mut(),
                event,
                grid.hit(position),
                modifiers(mods),
            );
            if let Some(command) = command {
                send(command);
            }
            let drag = viewport.pointer.borrow().drag;
            if !matches!(event, Event::Move) || matches!(drag, Some(Drag::Select)) {
                window.refresh();
            }
            // Mouse-down must bubble to Remote's track_focus handler so the
            // next keystroke targets the terminal rather than the toolbar.
            if matches!(event, Event::Up(_) | Event::Wheel(_))
                || matches!(event, Event::Move) && drag.is_some()
            {
                cx.stop_propagation();
            }
        }
    });
    let down = dispatch.clone();
    window.on_mouse_event(move |e: &MouseDownEvent, phase, window, cx| {
        if phase.bubble()
            && id.is_hovered(window)
            && let Some(button) = button(e.button)
        {
            down(
                Event::Down(button, e.click_count),
                e.position,
                e.modifiers,
                window,
                cx,
            );
        }
    });
    // Only an existing drag may bypass the hitbox. Capture its release even
    // when the pointer is over the toolbar, outside the clipped canvas, etc.
    let motion = dispatch.clone();
    let dragging = viewport.clone();
    window.on_mouse_event(move |e: &MouseMoveEvent, phase, window, cx| {
        let held = dragging.pointer.borrow().drag;
        if phase.capture()
            && let Some(drag) = held
        {
            // Some window managers don't deliver the up event outside the window.
            let event = if e.pressed_button.is_none() {
                Event::Up(drag.button())
            } else {
                Event::Move
            };
            motion(event, e.position, e.modifiers, window, cx);
        } else if phase.bubble()
            && reporting
            && held.is_none()
            && e.pressed_button.is_none()
            && id.is_hovered(window)
        {
            motion(Event::Move, e.position, e.modifiers, window, cx);
        }
    });
    let up = dispatch.clone();
    window.on_mouse_event(move |e: &MouseUpEvent, phase, window, cx| {
        let held = viewport.pointer.borrow().drag.map(Drag::button);
        if phase.capture()
            && let Some(button) = button(e.button)
            && held == Some(button)
        {
            up(Event::Up(button), e.position, e.modifiers, window, cx);
        }
    });
    window.on_mouse_event(move |e: &ScrollEvent, phase, window, cx| {
        if phase.bubble() && id.should_handle_scroll(window) {
            let delta = e.delta.pixel_delta(grid.height).y / grid.height;
            dispatch(Event::Wheel(delta), e.position, e.modifiers, window, cx);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::{
        FIRST_TERM as TERM, SessionEvent, Terminal,
        tests::{open, output, primary},
    };
    use airhand_terminal::input::{ALT, CTRL};
    use gpui_kit::{Keystroke, point, px};

    const FIRST: Hit = Hit {
        x: 0,
        y: 0,
        side: Side::Left,
    };
    const SECOND: Hit = Hit {
        x: 2,
        y: 0,
        side: Side::Right,
    };
    const DOWN: Event = Event::Down(Button::Left, 1);
    const UP: Event = Event::Up(Button::Left);
    const TRACK: &str = "\x1b[?1002h\x1b[?1006h";

    fn input(data: &str) -> Option<Command> {
        Some(Command::TerminalInput {
            sid: 7,
            term: TERM,
            data: data.into(),
        })
    }

    fn handle(term: &Terminal, event: Event, at: Hit, mods: u8) -> Option<Command> {
        let viewport = &term.current().unwrap().viewport;
        viewport
            .pointer
            .borrow_mut()
            .handle(7, &mut viewport.screen.borrow_mut(), event, at, mods)
    }

    #[test]
    fn hit_testing_uses_painted_origin_fractional_width_and_clamps_drag_endpoints() {
        let grid = Grid {
            origin: point(px(72.), px(108.)),
            width: px(8.5),
            height: px(20.),
            cols: 10,
            rows: 3,
        };
        assert_eq!(grid.hit(point(px(-12.), px(-4.))), FIRST);
        assert_eq!(grid.hit(point(px(93.5), px(127.))), SECOND);
        let zoomed = Grid {
            height: px(32.),
            ..grid
        };
        assert_eq!(zoomed.hit(point(px(93.5), px(139.))), SECOND);
        assert_eq!(zoomed.hit(point(px(93.5), px(140.))).y, 1);
        assert_eq!(
            grid.hit(point(px(89.), px(128.))),
            Hit {
                x: 2,
                y: 1,
                side: Side::Left
            }
        );
        assert_eq!(
            grid.hit(point(px(800.), px(900.))),
            Hit {
                x: 9,
                y: 2,
                side: Side::Right
            }
        );
    }

    #[test]
    fn local_drag_and_shift_override_select_text_without_stealing_ctrl_c() {
        let mut term = Terminal::new();
        open(&mut term, 0, 0);
        term.event(7, &output("A中B", 5));
        for mods in [0, SHIFT] {
            assert_eq!(handle(&term, DOWN, FIRST, mods), None);
            assert_eq!(handle(&term, Event::Move, SECOND, mods), None);
            assert_eq!(handle(&term, UP, SECOND, 0), None);
            assert_eq!(
                term.tabs[0]
                    .viewport
                    .screen
                    .borrow()
                    .selection_text()
                    .as_deref(),
                Some("A中")
            );
            assert_eq!(
                term.key(7, &Keystroke::parse("ctrl-c").unwrap()),
                input("\x03").as_slice()
            );
            assert_eq!(term.tabs[0].viewport.screen.borrow().selection_text(), None);
            term.event(7, &output(TRACK, 16));
        }
    }

    #[test]
    fn live_tracking_sends_cell_changes_and_one_release_even_on_blur() {
        let mut term = Terminal::new();
        open(&mut term, 0, 0);
        term.event(7, &output(TRACK, 16));
        assert_eq!(handle(&term, DOWN, FIRST, 0), input("\x1b[<0;1;1M"));
        assert_eq!(handle(&term, Event::Move, FIRST, 0), None);
        assert_eq!(
            handle(&term, Event::Move, SECOND, CTRL),
            input("\x1b[<48;3;1M")
        );
        assert_eq!(handle(&term, Event::Up(Button::Right), SECOND, 0), None);
        assert_eq!(term.release_pointer(8), None);
        assert_eq!(term.release_pointer(7), input("\x1b[<0;3;1m"));
        assert_eq!(handle(&term, UP, SECOND, 0), None);
        assert_eq!(handle(&term, DOWN, FIRST, 0), input("\x1b[<0;1;1M"));
        assert_eq!(handle(&term, UP, SECOND, SHIFT), input("\x1b[<4;3;1m"));
        assert_eq!(handle(&term, Event::Move, FIRST, 0), None);
    }

    #[test]
    fn creating_a_tab_releases_the_old_pty_and_fences_background_listeners() {
        let mut t = Terminal::new();
        open(&mut t, 0, 0);
        t.event(7, &output(TRACK, 16));
        assert_eq!(handle(&t, DOWN, FIRST, 0), input("\x1b[<0;1;1M"));
        assert!(matches!(t.key(7, &primary("shift-t")).as_slice(), [
            Command::TerminalInput { term: 1, data, .. },
            Command::TerminalOpen { term: 2, .. }
        ] if data == "\x1b[<0;1;1m"));
        t.event(7, &output("more", 4));
        assert!(t.tabs[0].viewport.pointer.borrow().live.is_none());
        t.key(7, &Keystroke::parse("ctrl-tab").unwrap());
        assert_eq!(handle(&t, DOWN, FIRST, 0), input("\x1b[<0;1;1M"));
        t.key(7, &Keystroke::parse("ctrl-tab").unwrap());
        assert!(t.tabs[0].viewport.pointer.borrow().live.is_none());
    }

    #[test]
    fn confirmation_releases_drag_and_reopen_routes_pointer_to_the_new_shell() {
        let mut term = Terminal::new();
        open(&mut term, 0, 0);
        term.event(7, &output(TRACK, 16));
        assert_eq!(handle(&term, DOWN, FIRST, 0), input("\x1b[<0;1;1M"));
        assert_eq!(
            term.key(7, &primary("shift-e")),
            input("\x1b[<0;1;1m").as_slice()
        );
        assert!(handle(&term, Event::Wheel(1.), FIRST, 0).is_none());
        let old = term.tabs[0].viewport.clone();
        term.key(7, &primary("shift-enter"));
        term.key(7, &primary("shift-n"));
        term.event(
            7,
            &SessionEvent::TerminalOpened {
                term: 2,
                token: "cd".repeat(16),
                offset: 0,
                number: 5,
                replay: 0,
            },
        );
        term.event(
            7,
            &SessionEvent::TerminalOutput {
                term: 2,
                data: TRACK.into(),
                bytes: 16,
            },
        );
        assert!(old.pointer.borrow().live.is_none());
        assert_eq!(
            handle(&term, DOWN, FIRST, 0),
            Some(Command::TerminalInput {
                sid: 7,
                term: 2,
                data: "\x1b[<0;1;1M".into(),
            })
        );
    }

    #[test]
    fn scrollback_never_sends_mouse_input_except_an_outstanding_release() {
        let mut term = Terminal::new();
        open(&mut term, 0, 0);
        term.event(7, &output(&"row\r\n".repeat(30), 150));
        let up = Event::Wheel(1.);
        assert_eq!(handle(&term, up, FIRST, 0), None);
        assert_eq!(term.tabs[0].viewport.screen.borrow().history_offset(), 1);
        assert_eq!(handle(&term, Event::Wheel(-1.), FIRST, 0), None);
        term.event(7, &output(TRACK, 16));
        assert_eq!(handle(&term, DOWN, FIRST, 0), input("\x1b[<0;1;1M"));
        assert_eq!(handle(&term, up, FIRST, SHIFT), None);
        assert_eq!(handle(&term, UP, SECOND, 0), input("\x1b[<0;3;1m"));
        assert_eq!(handle(&term, DOWN, FIRST, 0), None);
        assert_eq!(handle(&term, UP, SECOND, 0), None);
        assert_eq!(
            term.tabs[0]
                .viewport
                .screen
                .borrow()
                .selection_text()
                .as_deref(),
            Some("row")
        );
    }

    #[test]
    fn disconnected_frame_cannot_send_after_a_new_session_is_bound() {
        let mut term = Terminal::new();
        open(&mut term, 0, 0);
        term.event(7, &output(TRACK, 16));
        assert_eq!(handle(&term, DOWN, FIRST, 0), input("\x1b[<0;1;1M"));
        term.event(
            7,
            &SessionEvent::closed(airhand_link::Problem::SessionEnded),
        );
        assert_eq!(handle(&term, UP, FIRST, 0), None);
        term.start(8);
        term.event(
            8,
            &SessionEvent::TerminalOpened {
                term: TERM,
                token: "ab".repeat(16),
                offset: 16,
                number: 4,
                replay: 16,
            },
        );
        assert!(term.accepts_input(8));
        assert_eq!(handle(&term, DOWN, FIRST, 0), None);
        assert_eq!(handle(&term, Event::Wheel(1.), FIRST, 0), None);
        assert_eq!(term.release_pointer(8), None);
    }

    #[test]
    fn wheel_and_click_respect_replay_exit_and_connection_lifetime() {
        let mut term = Terminal::new();
        open(&mut term, 0, 18);
        term.event(7, &output(TRACK, 16));
        let wheel = Event::Wheel(-1.);
        assert_eq!(handle(&term, DOWN, FIRST, 0), None);
        assert_eq!(handle(&term, wheel, FIRST, 0), None);
        term.event(7, &output("ok", 2));
        assert_eq!(handle(&term, UP, SECOND, 0), None);
        assert_eq!(handle(&term, Event::Wheel(-0.25), SECOND, ALT), None);
        assert_eq!(
            handle(&term, Event::Wheel(-0.75), SECOND, ALT),
            input("\x1b[<73;3;1M")
        );
        assert_eq!(handle(&term, wheel, SECOND, SHIFT), None);
        assert_eq!(handle(&term, DOWN, FIRST, 0), input("\x1b[<0;1;1M"));
        term.event(
            7,
            &SessionEvent::TerminalExited {
                term: TERM,
                code: Some(0),
            },
        );
        assert_eq!(handle(&term, UP, SECOND, 0), None);
        assert_eq!(handle(&term, wheel, FIRST, 0), None);
        assert_eq!(handle(&term, DOWN, FIRST, 0), None);
        assert_eq!(handle(&term, UP, SECOND, 0), None);
        assert_eq!(
            term.tabs[0]
                .viewport
                .screen
                .borrow()
                .selection_text()
                .as_deref(),
            Some("ok")
        );
    }
}
