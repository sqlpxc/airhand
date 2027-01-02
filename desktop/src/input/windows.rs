//! A single foreground desktop view owns the physical keyboard stream.
//! The UI-thread filter only queues edges while this HWND has native focus.
//! It never converts text, injects input, or contacts the session.
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use gpui_kit::{Context, Modifiers, Task, Window};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, GetKeyState, MAPVK_VK_TO_VSC_EX, MapVirtualKeyW, VIRTUAL_KEY, VK_CANCEL, VK_NUMLOCK,
    VK_PAUSE, VK_RSHIFT, VK_SNAPSHOT,
};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GWLP_HINSTANCE, GetForegroundWindow, GetWindowLongPtrW, HC_ACTION, HHOOK,
    IsIconic, IsWindowVisible, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, LLKHF_INJECTED,
    LLKHF_LOWER_IL_INJECTED, SetWindowsHookExW, UnhookWindowsHookEx, WA_INACTIVE, WH_KEYBOARD_LL,
    WM_ACTIVATE, WM_ACTIVATEAPP, WM_CANCELMODE, WM_DESTROY, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS,
    WM_NCDESTROY, WM_SHOWWINDOW, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

use super::{InputEvent, KeyOptions, Keyboard, shortcuts::Forwarding, swap_code};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Edge {
    pub code: &'static str,
    pub down: bool,
}

fn physical(vk: VIRTUAL_KEY, scan: u32, extended: bool) -> Option<&'static str> {
    // Pause shares 45 with NumLock; SysRq and Break can change scans
    // depending on Alt/Ctrl. Some drivers mark right Shift as extended.
    match vk {
        VK_PAUSE | VK_CANCEL => return Some("Pause"),
        VK_NUMLOCK => return Some("NumLock"),
        VK_SNAPSHOT => return Some("PrintScreen"),
        VK_RSHIFT => return Some("ShiftRight"),
        _ => {}
    }
    if scan != 0
        && let Some(code) = airhand_host::runtime::windows_key_code(scan as u8, extended)
    {
        return Some(code);
    }
    // Some HID consumer controls arrive without a scan code.
    let scan = unsafe { MapVirtualKeyW(vk.0.into(), MAPVK_VK_TO_VSC_EX) };
    airhand_host::runtime::windows_key_code(scan as u8, scan >> 8 == 0xe0)
}

fn focused(hwnd: HWND) -> bool {
    // GetFocus is local to the installing UI thread's input queue.
    unsafe {
        !hwnd.is_invalid()
            && GetForegroundWindow() == hwnd
            && GetFocus() == hwnd
            && IsWindowVisible(hwnd).as_bool()
            && !IsIconic(hwnd).as_bool()
    }
}

thread_local! {
    static ACTIVE: RefCell<Weak<Capture>> = const { RefCell::new(Weak::new()) };
}

fn current() -> Option<Rc<Capture>> {
    ACTIVE.with_borrow(Weak::upgrade)
}

struct Capture {
    hwnd: HWND,
    hook: Cell<Option<HHOOK>>,
    failed: Cell<bool>,
    held: RefCell<Vec<&'static str>>,
    pending: RefCell<Vec<Edge>>,
    wake: async_channel::Sender<()>,
}

pub(super) struct Lock {
    capture: Rc<Capture>,
    _listener: Task<()>,
}

impl Keyboard {
    pub(super) fn native_keys(&mut self, edges: Vec<Edge>, options: KeyOptions) -> Vec<InputEvent> {
        let mut events = Vec::with_capacity(edges.len());
        for Edge { code, down } in edges {
            if self.held.is_empty() {
                self.swap_for_chord = options.swap;
            }
            let index = self.held.iter().position(|&(k, _)| k == code);
            match (index, down) {
                (None, true) => self.held.push((code, None)),
                (Some(i), false) => {
                    self.held.remove(i);
                }
                (None, false) => continue,
                (Some(_), true) => {}
            }
            // Use actual physical keys, not swapped/remapped output. Observe
            // every edge: a fourth key may go down and up in a single batch.
            let mut mods = Modifiers::none();
            for &(key, _) in &self.held {
                match key {
                    "ControlLeft" | "ControlRight" => mods.control = true,
                    "AltLeft" | "AltRight" => mods.alt = true,
                    "ShiftLeft" | "ShiftRight" => mods.shift = true,
                    _ => {}
                }
            }
            self.hold
                .update(mods, self.held.len() != 3, std::time::Instant::now());
            // A captured CapsLock doesn't toggle the local desktop. Send real
            // physical edges (not a sync tap) and retain the session's state.
            if code == "CapsLock" && down && index.is_none() {
                self.caps_lock = self.caps_lock.map(|on| !on);
            }
            let caps_lock = if down && code != "CapsLock" {
                self.caps_lock
            } else {
                None
            };
            let key = InputEvent::Key {
                code: swap_code(code, self.swap_for_chord).into(),
                down,
                caps_lock,
            };
            // A modifier can be pressed and released between two UI wakes.
            // Translate each physical edge, not just the final modifier mask.
            events.extend(self.translate(
                vec![key],
                KeyOptions {
                    caps_lock,
                    ..options
                },
            ));
        }
        events
    }

    pub fn lock_active(&self) -> bool {
        matches!(&self.forwarding, Forwarding::Active(lock) if lock.capture.active())
    }

    /// The caller has checked the session, picture and GPUI focus. Check
    /// native focus too, and never take over the middle of an Alt+Tab.
    pub(super) fn acquire<T: 'static>(
        &mut self,
        window: &Window,
        cx: &Context<T>,
        deliver: fn(&mut T, &mut Window, &mut Context<T>),
    ) {
        let Ok(handle) = HasWindowHandle::window_handle(window) else {
            return;
        };
        let RawWindowHandle::Win32(handle) = handle.as_raw() else {
            return;
        };
        let hwnd = HWND(handle.hwnd.get() as _);
        if !focused(hwnd) || current().is_some_and(|c| c.hook.get().is_some()) {
            return;
        }
        let (wake, rx) = async_channel::bounded(1);
        let capture = Rc::new(Capture {
            hwnd,
            hook: Cell::new(None),
            failed: Cell::new(false),
            held: RefCell::new(Vec::with_capacity(16)),
            pending: RefCell::new(Vec::with_capacity(16)),
            wake,
        });
        // WH_KEYBOARD_LL is delivered to this thread's message loop, not
        // injected into other processes. No background thread or polling.
        let module = HINSTANCE(unsafe { GetWindowLongPtrW(hwnd, GWLP_HINSTANCE) } as _);
        let Ok(hook) =
            (unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(filter), Some(module), 0) })
        else {
            self.forwarding = Forwarding::Unavailable;
            return;
        };
        capture.hook.set(Some(hook));
        ACTIVE.with_borrow_mut(|slot| *slot = Rc::downgrade(&capture));
        if !unsafe { SetWindowSubclass(hwnd, Some(window_proc), 0, 0) }.as_bool() {
            capture.stop();
            self.forwarding = Forwarding::Unavailable;
            return;
        }
        if !capture.active() {
            capture.stop();
            return;
        }
        self.forwarding = Forwarding::Active(Lock {
            capture,
            _listener: cx.spawn_in(window, async move |view, cx| {
                while rx.recv().await.is_ok() {
                    if view.update_in(cx, deliver).is_err() {
                        break;
                    }
                }
            }),
        });
    }
}

impl Lock {
    pub(super) fn failed(&self) -> bool {
        self.capture.failed.get()
    }

    pub(super) fn take(&self) -> Vec<Edge> {
        if self.capture.active() {
            self.capture.pending.take()
        } else {
            Vec::new()
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        self.capture.stop();
    }
}

impl Capture {
    fn active(&self) -> bool {
        self.hook.get().is_some() && focused(self.hwnd)
    }

    fn stop(&self) {
        if let Some(hook) = self.hook.take() {
            self.pending.borrow_mut().clear();
            unsafe {
                let _ = UnhookWindowsHookEx(hook);
                let _ = RemoveWindowSubclass(self.hwnd, Some(window_proc), 0);
            }
            let _ = self.wake.try_send(());
        }
    }

    fn intercept(&self, edge: Edge, already_down: bool) -> bool {
        // Swallowed modifiers don't update GetKeyState. Track ownership
        // ourselves; never steal a release or repeat from before capture.
        {
            let mut held = self.held.borrow_mut();
            let index = held.iter().position(|&k| k == edge.code);
            match (index, edge.down) {
                (None, false) => return false,
                (None, true) if already_down => return false,
                (None, true) => {
                    if edge.code == "Delete"
                        && held
                            .iter()
                            .any(|k| matches!(*k, "ControlLeft" | "ControlRight"))
                        && held.iter().any(|k| matches!(*k, "AltLeft" | "AltRight"))
                    {
                        return false; // secure attention belongs to Windows
                    }
                    held.push(edge.code);
                }
                (Some(i), false) => {
                    held.swap_remove(i);
                }
                (Some(_), true) => {} // forward repeat, not a synthetic tap
            }
        }
        if self.pending.borrow().len() >= 128 || self.wake.is_closed() {
            self.failed.set(true);
            self.stop();
            return false;
        }
        self.pending.borrow_mut().push(edge);
        let _ = self.wake.try_send(());
        true
    }
}

unsafe extern "system" fn filter(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32
        && let Some(capture) = current()
    {
        if !capture.active() {
            capture.stop();
        } else if matches!(
            w.0 as u32,
            WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP
        ) {
            // SAFETY: only HC_ACTION keyboard callbacks supply this structure.
            let key = unsafe { &*(l.0 as *const KBDLLHOOKSTRUCT) };
            let down = matches!(w.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
            if key.flags & (LLKHF_INJECTED | LLKHF_LOWER_IL_INJECTED) == Default::default()
                && let Some(code) = physical(
                    VIRTUAL_KEY(key.vkCode as u16),
                    key.scanCode,
                    key.flags.contains(LLKHF_EXTENDED),
                )
                && capture.intercept(
                    Edge { code, down },
                    down && unsafe { GetKeyState(key.vkCode as i32) < 0 },
                )
            {
                return LRESULT(1);
            }
        }
    }
    unsafe { CallNextHookEx(None, code, w, l) }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    w: WPARAM,
    l: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    let stop = match message {
        WM_KILLFOCUS | WM_CANCELMODE | WM_DESTROY | WM_NCDESTROY => true,
        WM_ACTIVATEAPP | WM_SHOWWINDOW => w.0 == 0,
        WM_ACTIVATE => w.0 as u16 == WA_INACTIVE as u16,
        _ => false,
    };
    if stop && let Some(capture) = current().filter(|c| c.hwnd == hwnd) {
        capture.stop();
    }
    unsafe { DefSubclassProc(hwnd, message, w, l) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::{
        edge,
        mapping::{Binding, Chord},
        shortcuts::ReleaseHold,
    };
    use gpui_kit::Keystroke;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        VK_A, VK_CONTROL, VK_MEDIA_PLAY_PAUSE, VK_RETURN, VK_SHIFT, VK_VOLUME_UP,
    };

    #[test]
    fn physical_positions_ignore_layout_and_distinguish_extended_keys() {
        for (vk, scan, ext, expected) in [
            (VK_A, 0x10, false, "KeyQ"),
            (VK_CONTROL, 0x1d, true, "ControlRight"),
            (VK_SHIFT, 0x2a, false, "ShiftLeft"),
            (VK_RSHIFT, 0x36, true, "ShiftRight"),
            (VK_RETURN, 0x1c, true, "NumpadEnter"),
            (VK_RETURN, 0x1c, false, "Enter"),
            (VK_SNAPSHOT, 0x54, false, "PrintScreen"),
            (VK_PAUSE, 0x45, false, "Pause"),
            (VK_NUMLOCK, 0x45, false, "NumLock"),
            (VK_VOLUME_UP, 0x30, true, "AudioVolumeUp"),
            (VK_MEDIA_PLAY_PAUSE, 0x22, true, "MediaPlayPause"),
        ] {
            assert_eq!(physical(vk, scan, ext), Some(expected));
        }
    }

    fn capture(wake: async_channel::Sender<()>) -> Capture {
        Capture {
            hwnd: HWND::default(),
            hook: Cell::new(None),
            failed: Cell::new(false),
            held: RefCell::default(),
            pending: RefCell::new(Vec::new()),
            wake,
        }
    }

    fn captured_keyboard() -> Keyboard {
        let (wake, _rx) = async_channel::bounded(1);
        Keyboard {
            forwarding: Forwarding::Active(Lock {
                capture: Rc::new(capture(wake)),
                _listener: Task::ready(()),
            }),
            ..Default::default()
        }
    }

    fn press(code: &'static str) -> Edge {
        Edge { code, down: true }
    }

    fn lift(code: &'static str) -> Edge {
        Edge { code, down: false }
    }

    #[test]
    fn captured_keys_are_immediate_and_never_synthesized_as_taps() {
        let mut keyboard = captured_keyboard();
        let options = KeyOptions::default();
        let f11 = Keystroke::parse("f11").unwrap();
        assert!(!keyboard.fullscreen_shortcut(&f11, false));
        for code in [
            "Escape",
            "F11",
            "MetaLeft",
            "Numpad1",
            "PrintScreen",
            "MediaPlayPause",
        ] {
            let down = keyboard.native_keys(vec![press(code)], options);
            assert_eq!(down, [edge(code, true)]);
            assert_eq!(keyboard.native_keys(vec![press(code)], options), down);
            assert!(keyboard.pressed());
            assert_eq!(
                keyboard.native_keys(vec![lift(code)], options),
                [edge(code, false)]
            );
        }
        assert!(!keyboard.pressed());
        keyboard.stop_lock();
        assert!(keyboard.fullscreen_shortcut(&f11, false));
    }

    #[test]
    fn hold_uses_physical_sides_and_releases_only_the_swapped_keyboard() {
        let mut keyboard = captured_keyboard();
        let options = KeyOptions {
            swap: true,
            ..Default::default()
        };
        let down = keyboard.native_keys(
            vec![press("ShiftRight"), press("ControlRight"), press("AltLeft")],
            options,
        );
        assert_eq!(
            down,
            [
                edge("ShiftRight", true),
                edge("MetaRight", true),
                edge("AltLeft", true)
            ]
        );
        assert!(matches!(keyboard.hold, ReleaseHold::Holding { .. }));
        assert_eq!(
            keyboard.pause_shortcuts(),
            [
                edge("AltLeft", false),
                edge("MetaRight", false),
                edge("ShiftRight", false),
            ]
        );
        assert!(keyboard.shortcuts_paused() && !keyboard.pressed());
        assert!(matches!(keyboard.hold, ReleaseHold::Idle));
    }

    #[test]
    fn a_game_key_before_or_during_the_trio_cancels_even_in_a_single_batch() {
        let opts = KeyOptions::default();
        let trio = [press("AltRight"), press("ShiftLeft"), press("ControlLeft")];
        for first in [true, false] {
            let mut keyboard = captured_keyboard();
            let mut keys = trio.to_vec();
            keys.insert(if first { 0 } else { 3 }, press("KeyW"));
            keys.push(lift("KeyW"));
            assert_eq!(keyboard.native_keys(keys, opts).len(), 5);
            assert!(matches!(keyboard.hold, ReleaseHold::Blocked));
            keyboard.native_keys(vec![lift("ShiftLeft"), press("ShiftLeft")], opts);
            assert!(matches!(keyboard.hold, ReleaseHold::Holding { .. }));
            keyboard.release();
            assert!(matches!(keyboard.hold, ReleaseHold::Idle));
        }
    }

    #[test]
    fn mappings_match_both_sides_and_preserve_unrelated_physical_keys() {
        let bindings = [Binding {
            name: String::new(),
            source: Chord::parse("Ctrl+J"),
            target: Chord::parse("F8").unwrap(),
            enabled: true,
            pinned: false,
        }];
        let options = KeyOptions {
            bindings: &bindings,
            ..Default::default()
        };
        let mut keyboard = captured_keyboard();
        assert_eq!(
            keyboard.native_keys(
                vec![
                    press("AltRight"),
                    lift("AltRight"),
                    press("ControlRight"),
                    press("KeyJ"),
                    lift("KeyJ"),
                    press("ControlLeft"),
                    lift("ControlRight"),
                    lift("ControlLeft"),
                ],
                options
            ),
            [
                edge("AltRight", true),
                edge("AltRight", false),
                edge("ControlRight", true),
                edge("ControlRight", false),
                edge("F8", true),
                edge("F8", false),
                edge("ControlRight", true),
                edge("ControlLeft", true),
                edge("ControlRight", false),
                edge("ControlLeft", false),
            ]
        );
    }

    #[test]
    fn native_focus_loss_before_gpui_blur_allows_the_next_capture() {
        let mut keyboard = captured_keyboard();
        assert!(keyboard.locked() && !keyboard.lock_active());
        keyboard.lost_shortcuts();
        keyboard.release();
        keyboard.resume_shortcuts();
        assert!(keyboard.ready_for_shortcuts());
    }

    #[test]
    fn delivery_failure_does_not_retry_on_focus() {
        let (wake, rx) = async_channel::bounded(1);
        let capture = Rc::new(capture(wake));
        drop(rx);
        assert!(!capture.intercept(
            Edge {
                code: "KeyR",
                down: true
            },
            false
        ));
        let mut keyboard = Keyboard {
            forwarding: Forwarding::Active(Lock {
                capture,
                _listener: Task::ready(()),
            }),
            ..Default::default()
        };
        keyboard.lost_shortcuts();
        keyboard.release();
        keyboard.resume_shortcuts();
        assert!(keyboard.shortcuts_unavailable());
    }

    #[test]
    fn captured_edges_keep_order_and_repeat_even_when_modifiers_are_released_first() {
        let (wake, _rx) = async_channel::bounded(1);
        let capture = capture(wake);
        let edges = [
            ("MetaRight", true),
            ("KeyG", true),
            ("KeyG", true),
            ("Escape", true),
            ("MetaRight", false),
            ("F11", true),
            ("Escape", false),
            ("KeyG", false),
            ("F11", false),
        ]
        .map(|(code, down)| Edge { code, down });
        for edge in edges {
            assert!(capture.intercept(edge, false));
        }
        assert_eq!(capture.pending.take(), edges);
        assert!(capture.held.borrow().is_empty());
    }

    #[test]
    fn secure_attention_and_unowned_releases_stay_local() {
        let (wake, _rx) = async_channel::bounded(1);
        let capture = capture(wake);
        assert!(!capture.intercept(press("KeyR"), true));
        assert!(!capture.intercept(
            Edge {
                code: "KeyR",
                down: false
            },
            false
        ));
        assert!(capture.intercept(press("ControlRight"), false));
        assert!(capture.intercept(press("AltLeft"), false));
        assert!(!capture.intercept(press("Delete"), false));
        assert_eq!(capture.pending.take().len(), 2);
    }
}
