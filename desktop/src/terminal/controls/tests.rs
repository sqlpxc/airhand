use super::*;
use crate::terminal::{
    FIRST_TERM, SessionEvent, line_height,
    tests::{open, output, primary},
};
use airhand_proto::terminal::{TermError, TermSize};
use gpui_kit::{px, size};

fn button(op: Op) -> Control {
    Control {
        term: Some(FIRST_TERM),
        panel: None,
        op,
    }
}

fn closed() -> SessionEvent {
    SessionEvent::closed(airhand_link::Problem::SessionEnded)
}

fn offer(count: u32) -> SessionEvent {
    SessionEvent::TerminalAvailable {
        terminals: (1..=count)
            .map(|number| AvailableTerminal {
                number,
                token: format!("{number:032x}"),
            })
            .collect(),
    }
}

fn opened(term: u32, offset: u64) -> SessionEvent {
    SessionEvent::TerminalOpened {
        term,
        token: format!("{term:032x}"),
        offset,
        number: term,
        replay: offset,
    }
}

#[test]
fn terminal_input_bypasses_root_bindings_without_disabling_navigation_elsewhere() {
    use gpui_kit::{KeyContext, Keymap, base::input};

    // The root's Tab actions are private. Use other actions at the same
    // keymap depth to verify what reaches the raw key handler.
    let copy = if cfg!(target_os = "macos") {
        "cmd-c"
    } else {
        "ctrl-c"
    };
    let mut map = Keymap::new(vec![
        KeyBinding::new("tab", input::IndentInline, Some("Root")),
        KeyBinding::new("shift-tab", input::OutdentInline, Some("Root")),
        KeyBinding::new(copy, input::Copy, Some("Root")),
    ]);
    map.add_bindings(input_bindings());
    let contexts = [
        KeyContext::parse("Root").unwrap(),
        KeyContext::parse(INPUT_CONTEXT).unwrap(),
    ];
    for name in ["tab", "shift-tab", copy] {
        let key = [Keystroke::parse(name).unwrap()];
        assert_eq!(map.bindings_for_input(&key, &contexts[..1]).0.len(), 1);
        let (bindings, pending) = map.bindings_for_input(&key, &contexts);
        assert!(bindings.is_empty() && !pending, "{name}");
    }
}

#[test]
fn only_exact_window_shortcuts_override_shell_keys() {
    let mut t = Terminal::new();
    open(&mut t, 0, 0);
    let shortcut = |key| {
        t.window_shortcut(&Keystroke::parse(key).unwrap())
            .map(|c| c.op)
    };
    assert!(matches!(shortcut("ctrl-shift-c"), Some(Op::Copy)));
    assert!(matches!(shortcut("ctrl-shift-v"), Some(Op::Paste)));
    assert!(matches!(shortcut("f11"), Some(Op::Fullscreen)));
    if cfg!(target_os = "macos") {
        assert!(matches!(shortcut("cmd-c"), Some(Op::Copy)));
        assert!(matches!(shortcut("cmd-v"), Some(Op::Paste)));
        assert!(shortcut("cmd-alt-v").is_none());
    }

    for (name, data) in [
        ("tab", "\t"),
        ("shift-tab", "\x1b[Z"),
        ("ctrl-i", "\t"),
        ("ctrl-c", "\x03"),
        ("ctrl-r", "\x12"),
        ("ctrl-v", "\x16"),
        ("ctrl-w", "\x17"),
        ("ctrl-alt-shift-v", "\x1b\x16"),
        ("ctrl-alt-shift-c->Č", "Č"),
        ("shift-f10", "\x1b[21;2~"),
        ("ctrl-f11", "\x1b[23;5~"),
    ] {
        let key = Keystroke::parse(name).unwrap();
        assert!(t.window_shortcut(&key).is_none(), "{name}");
        assert_eq!(
            t.key(7, &key),
            [Command::TerminalInput {
                sid: 7,
                term: FIRST_TERM,
                data: data.into()
            }],
            "{name}"
        );
    }
}

#[test]
fn inactive_output_is_acked_and_answered_without_stealing_input_or_scrollback() {
    let mut t = Terminal::new();
    open(&mut t, 0, 0);
    t.event(7, &output(&"line\r\n".repeat(60), 360));
    t.key(7, &Keystroke::parse("shift-pageup").unwrap());
    let offset = t.tabs[0].viewport.screen.borrow().history_offset();
    let stale = t.action(Op::RequestEnd);
    assert!(matches!(
        t.key(7, &primary("shift-t")).as_slice(),
        [Command::TerminalOpen {
            sid: 7,
            term: 2,
            resume: None,
            ..
        }]
    ));
    assert!(!t.accepts_input(7));
    assert!(t.paste(7, "too early").is_none());
    t.event(7, &opened(2, 0));
    assert!(t.control(7, stale).is_empty());
    assert!(t.panel.is_none());
    assert!(matches!(
        t.event(7, &output("\x1b[6n", 4)).as_slice(),
        [
            Command::TerminalAck {
                term: 1,
                offset: 364,
                ..
            },
            Command::TerminalInput { term: 1, .. }
        ]
    ));
    assert!(t.tabs[0].unread);
    assert!(matches!(
        t.paste(7, "go"),
        Some(Command::TerminalInput { term: 2, .. })
    ));
    assert!(matches!(
        t.key(7, &Keystroke::parse("tab").unwrap()).as_slice(),
        [Command::TerminalInput { term: 2, data, .. }] if data == "\t"
    ));
    assert!(t.key(7, &Keystroke::parse("ctrl-tab").unwrap()).is_empty());
    assert_eq!(t.active_id(), Some(1));
    assert!(!t.tabs[0].unread);
    assert_eq!(t.tabs[0].viewport.screen.borrow().history_offset(), offset);
    assert!(t.control(7, t.action(Op::Bottom)).is_empty());
    assert_eq!(t.tabs[0].viewport.screen.borrow().history_offset(), 0);
    assert!(
        t.key(7, &Keystroke::parse("ctrl-shift-tab").unwrap())
            .is_empty()
    );
    assert_eq!(t.active_id(), Some(2));
    t.event(
        7,
        &SessionEvent::TerminalExited {
            term: 1,
            code: Some(0),
        },
    );
    assert_eq!(t.active_id(), Some(2));
    assert!(t.accepts_input(7));
}

#[test]
fn resume_one_then_the_rest_and_reconnect_each_tab_at_its_own_offset() {
    let mut t = Terminal::new();
    t.start(7);
    t.event(7, &offer(3));
    t.control(7, t.action(Op::Safety));
    assert!(matches!(t.panel, Some(Panel::Safety)));
    assert!(t.key(7, &Keystroke::parse("a").unwrap()).is_empty());
    t.key(7, &Keystroke::parse("escape").unwrap());
    assert!(matches!(t.panel, Some(Panel::Resume(0))));
    let stale = t.action(Op::ResumeAll);
    assert!(matches!(t.control(7, t.action(Op::Resume(1))).as_slice(),
        [Command::TerminalOpen { term: 1, resume: Some(r), .. }] if r.token == format!("{:032x}",1)));
    t.event(7, &opened(1, 0));
    t.event(7, &output("hello", 5));
    assert_eq!(t.available.len(), 2);
    assert!(t.control(7, stale).is_empty());
    t.control(7, t.action(Op::Choose));
    assert!(t.paste(7, "not during resume").is_none());
    assert!(matches!(
        t.control(7, t.action(Op::ResumeAll)).as_slice(),
        [
            Command::TerminalOpen { term: 2, .. },
            Command::TerminalOpen { term: 3, .. }
        ]
    ));
    t.event(7, &opened(3, 0));
    t.event(7, &opened(2, 0));
    t.event(
        7,
        &SessionEvent::TerminalOutput {
            term: 2,
            data: "中".into(),
            bytes: 3,
        },
    );
    assert_eq!(t.active_id(), Some(2));
    let screen = t.tabs[1].viewport.clone();
    t.event(7, &closed());
    assert!(matches!(t.start(8).as_slice(), [
        Command::TerminalOpen { term: 1, resume: Some(a), .. },
        Command::TerminalOpen { term: 2, resume: Some(b), .. },
        Command::TerminalOpen { term: 3, resume: Some(c), .. }
    ] if a.offset == 5 && b.offset == 3 && c.offset == 0 && a.token != b.token));
    assert!(t.event(8, &offer(4)).is_empty());
    assert_eq!(t.available.len(), 1);
    assert_eq!(t.available[0].number, 4);
    assert!(t.event(7, &opened(2, 0)).is_empty());
    assert!(!t.accepts_input(8));
    t.event(8, &opened(2, 3));
    t.event(
        8,
        &SessionEvent::TerminalFailed {
            term: 1,
            error: TermError::Expired,
            detail: None,
        },
    );
    assert!(t.accepts_input(8));
    assert_eq!(t.active_id(), Some(2));
    assert!(Rc::ptr_eq(&screen, &t.tabs[1].viewport));
}

#[test]
fn tab_limit_close_and_late_events_do_not_reassign_ids() {
    let mut t = Terminal::new();
    t.start(7);
    t.event(7, &offer(MAX_TERMINALS as u32));
    assert_eq!(t.control(7, t.action(Op::ResumeAll)).len(), MAX_TERMINALS);
    for i in 1..=MAX_TERMINALS as u32 {
        t.event(7, &opened(i, 0));
    }
    assert!(t.key(7, &primary("shift-t")).is_empty());
    assert!(t.control(7, t.action(Op::CloseStopped)).is_empty());
    assert_eq!(t.tabs.len(), MAX_TERMINALS);
    t.key(7, &primary("shift-w"));
    assert!(t.key(7, &Keystroke::parse("ctrl-tab").unwrap()).is_empty());
    assert_eq!(t.active_id(), Some(1));
    assert_eq!(
        t.control(7, t.action(Op::Confirm)),
        [Command::TerminalClose { sid: 7, term: 1 }]
    );
    let close = t.action(Op::CloseStopped);
    assert!(t.control(7, close).is_empty());
    assert_eq!(t.active_id(), Some(2));
    assert_eq!(t.tabs.len(), MAX_TERMINALS - 1);
    assert!(matches!(
        t.key(7, &primary("shift-t")).as_slice(),
        [Command::TerminalOpen { term: 9, .. }]
    ));
    t.event(7, &opened(9, 0));
    assert!(t.control(7, close).is_empty());
    assert!(t.event(7, &output("late", 4)).is_empty());
    assert!(t.paste(7, "active").is_some());
    assert_eq!(t.active_id(), Some(9));
}

#[test]
fn names_are_local_and_do_not_survive_replacement_or_accept_terminal_input() {
    let mut t = Terminal::new();
    open(&mut t, 0, 0);
    assert!(t.key(7, &primary("shift-r")).is_empty());
    assert_eq!(t.editing_name(), Some(""));
    assert!(t.key(7, &Keystroke::parse("enter").unwrap()).is_empty());
    assert!(t.paste(7, "sensitive").is_none());
    t.save_name("  构建\u{202e}\n  ");
    assert_eq!(t.tabs[0].name, "构建");
    assert!(t.accepts_input(7));
    t.key(7, &primary("shift-t"));
    assert!(t.tabs[1].name.is_empty());
    // Losing the foreground creation must not land typing in the build tab.
    t.event(7, &closed());
    assert_eq!(t.start(8).len(), 1);
    t.event(8, &opened(1, 0));
    assert_eq!(t.tabs[0].name, "构建");
    assert!(!t.accepts_input(8));
}

#[test]
fn font_keys_and_buttons_are_local_bounded_and_resize_on_the_next_event() {
    let mut term = Terminal::new();
    open(&mut term, 0, 0);
    let viewport = term.tabs[0].viewport.clone();
    assert_eq!(line_height(DEFAULT_FONT), px(20.));
    assert!(term.key(8, &primary("+")).is_empty());
    assert_eq!(term.font_size, DEFAULT_FONT);
    for key in ["=", "shift-=", "+"] {
        assert!(term.key(7, &primary(key)).is_empty());
    }
    assert_eq!(term.font_size, 18);
    assert_eq!(line_height(term.font_size), px(24.));
    viewport.measured.set(
        Viewport::grid_size(
            size(px(880.), px(600.)),
            px(11.),
            line_height(term.font_size),
        )
        .unwrap(),
    );
    let tick = SessionEvent::TerminalAvailable { terminals: vec![] };
    assert_eq!(
        term.event(7, &tick),
        [Command::TerminalResize {
            sid: 7,
            term: FIRST_TERM,
            size: TermSize { cols: 80, rows: 25 }
        }]
    );
    assert!(term.event(7, &tick).is_empty());
    for _ in 0..40 {
        assert!(term.control(7, button(Op::Larger)).is_empty());
    }
    assert_eq!(term.font_size, MAX_FONT);
    for _ in 0..40 {
        assert!(term.key(7, &primary("-")).is_empty());
    }
    assert_eq!(term.font_size, MIN_FONT);
    assert!(term.key(7, &primary("0")).is_empty());
    assert_eq!(term.font_size, DEFAULT_FONT);
    assert!(Rc::ptr_eq(&term.tabs[0].viewport, &viewport));
    for label in ["+", "=", "-", "0", "ctrl-alt-q->@"] {
        assert!(matches!(
            term.key(7, &Keystroke::parse(label).unwrap()).as_slice(),
            [Command::TerminalInput { .. }]
        ));
    }
}

#[test]
fn end_requires_live_input_and_a_separate_confirmation() {
    let mut term = Terminal::new();
    open(&mut term, 0, 2);
    assert!(term.control(7, button(Op::RequestEnd)).is_empty());
    assert!(term.panel.is_none()); // Still replaying.
    term.event(7, &output("ok", 2));
    assert!(term.control(7, button(Op::Confirm)).is_empty());
    assert!(term.key(7, &primary("shift-e")).is_empty());
    let confirm = term.action(Op::Confirm);
    assert!(!term.accepts_input(7));
    assert!(term.paste(7, "pwd").is_none());
    assert!(term.key(7, &Keystroke::parse("enter").unwrap()).is_empty());
    assert!(matches!(
        term.event(7, &output("more", 4)).as_slice(),
        [Command::TerminalAck { offset: 6, .. }]
    ));
    assert!(term.key(7, &Keystroke::parse("escape").unwrap()).is_empty());
    assert!(term.accepts_input(7));
    assert!(term.control(7, confirm).is_empty());
    assert!(term.control(7, button(Op::RequestEnd)).is_empty());
    assert!(term.control(8, confirm).is_empty());
    assert_eq!(
        term.key(7, &primary("shift-enter")),
        [Command::TerminalClose {
            sid: 7,
            term: FIRST_TERM
        }]
    );
    assert!(matches!(term.tabs[0].phase, Phase::Stopped));
    assert!(term.tabs[0].resume.is_none());
    assert!(term.control(7, confirm).is_empty());
    assert!(term.event(7, &closed()).is_empty());
    assert!(term.start(8).is_empty());
    assert!(term.key(7, &primary("shift-n")).is_empty());
    assert!(matches!(
        term.key(8, &primary("shift-n")).as_slice(),
        [Command::TerminalOpen {
            sid: 8,
            term: 2,
            resume: None,
            ..
        }]
    ));
}

#[test]
fn disconnect_with_confirmation_pending_detaches_and_preserves_resume() {
    let mut term = Terminal::new();
    open(&mut term, 0, 0);
    term.event(7, &output("hello", 5));
    term.control(7, button(Op::RequestEnd));
    term.cancel_confirmation();
    assert!(term.accepts_input(7));
    term.control(7, button(Op::RequestEnd));
    assert!(term.event(7, &closed()).is_empty());
    assert!(matches!(
        term.start(8).as_slice(),
        [Command::TerminalOpen { resume: Some(r), .. }] if r.offset == 5
    ));
    assert!(term.control(8, button(Op::Confirm)).is_empty());
}

#[test]
fn reopen_clears_modes_and_fences_old_controls_output_and_exit() {
    let mut term = Terminal::new();
    open(&mut term, 0, 0);
    term.key(7, &primary("+"));
    term.event(7, &output("\x1b[?1h\x1b[?1002h", 13));
    let old = term.tabs[0].viewport.clone();
    term.control(7, button(Op::RequestEnd));
    let exited = SessionEvent::TerminalExited {
        term: FIRST_TERM,
        code: Some(0),
    };
    term.event(7, &exited);
    assert!(term.control(7, button(Op::Confirm)).is_empty());
    let size = TermSize { cols: 92, rows: 28 };
    term.tabs[0].viewport.measured.set(size);
    assert_eq!(
        term.control(7, button(Op::New)),
        [Command::TerminalOpen {
            sid: 7,
            term: 2,
            resume: None,
            size,
        }]
    );
    assert!(!Rc::ptr_eq(&term.current().unwrap().viewport, &old));
    assert_eq!(term.font_size, DEFAULT_FONT + 1);
    let failed = SessionEvent::TerminalFailed {
        term: 2,
        error: TermError::SpawnFailed,
        detail: None,
    };
    term.event(7, &failed);
    assert!(term.control(7, button(Op::New)).is_empty());
    assert!(matches!(
        term.key(7, &primary("shift-n")).as_slice(),
        [Command::TerminalOpen { term: 3, .. }]
    ));
    assert!(term.event(7, &failed).is_empty());
    term.event(
        7,
        &SessionEvent::TerminalOpened {
            term: 3,
            token: "cd".repeat(16),
            offset: 0,
            number: 42,
            replay: 0,
        },
    );
    assert!(term.event(7, &exited).is_empty());
    assert!(term.event(7, &output("late", 4)).is_empty());
    assert!(term.control(7, button(Op::RequestEnd)).is_empty());
    assert!(term.accepts_input(7));
    assert!(
        !term
            .current()
            .unwrap()
            .viewport
            .screen
            .borrow()
            .mouse_reporting()
    );
    assert_eq!(
        term.key(7, &Keystroke::parse("up").unwrap()),
        [Command::TerminalInput {
            sid: 7,
            term: 3,
            data: "\x1b[A".into()
        }]
    );
}
