//! Windows reserves these chords before delivery to GPUI. Install a filter
//! only for the lifetime of one focused, interactive desktop view. The
//! filter runs on the UI thread; it never reads a key outside that HWND,
//! converts text, injects input, or contacts the session.
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use gpui_kit::{Context, Modifiers, Task, Window};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, GetKeyState, VIRTUAL_KEY, VK_CONTROL, VK_D, VK_DOWN, VK_E, VK_F4, VK_I, VK_LEFT,
    VK_LWIN, VK_MENU, VK_R, VK_RIGHT, VK_RWIN, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP, VK_V,
};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GWLP_HINSTANCE, GetForegroundWindow, GetWindowLongPtrW, HC_ACTION, HHOOK,
    IsIconic, IsWindowVisible, KBDLLHOOKSTRUCT, LLKHF_INJECTED, LLKHF_LOWER_IL_INJECTED,
    SetWindowsHookExW, UnhookWindowsHookEx, WA_INACTIVE, WH_KEYBOARD_LL, WM_ACTIVATE,
    WM_ACTIVATEAPP, WM_CANCELMODE, WM_DESTROY, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS, WM_NCDESTROY,
    WM_SHOWWINDOW, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

use super::Keyboard;

// Never take the modifier itself: in particular the shell still sees Win+L,
// and Ctrl+Alt+Del, Esc and all other unlisted keys are never intercepted.
const KEYS: [(VIRTUAL_KEY, &str); 12] = [
    (VK_D, "KeyD"),
    (VK_E, "KeyE"),
    (VK_R, "KeyR"),
    (VK_TAB, "Tab"),
    (VK_F4, "F4"),
    (VK_SPACE, "Space"),
    (VK_V, "KeyV"),
    (VK_I, "KeyI"),
    (VK_LEFT, "ArrowLeft"),
    (VK_RIGHT, "ArrowRight"),
    (VK_UP, "ArrowUp"),
    (VK_DOWN, "ArrowDown"),
];
const _: () = assert!(KEYS.len() <= u16::BITS as usize);

pub(super) struct Shortcut {
    pub code: &'static str,
    pub mods: Modifiers,
}

fn allowed(vk: VIRTUAL_KEY, mods: Modifiers) -> bool {
    if mods.function {
        return false;
    }
    match (mods.platform, mods.alt, mods.control, mods.shift) {
        (true, false, false, false) => {
            matches!(
                vk,
                VK_D | VK_E
                    | VK_R
                    | VK_I
                    | VK_V
                    | VK_SPACE
                    | VK_TAB
                    | VK_LEFT
                    | VK_RIGHT
                    | VK_UP
                    | VK_DOWN
            )
        }
        // Move window to another monitor / change virtual desktop. Do not
        // intercept vertical arrows with extra modifiers, or Ctrl+Shift.
        (true, false, true, false) | (true, false, false, true) => matches!(vk, VK_LEFT | VK_RIGHT),
        (false, true, false, false) => matches!(vk, VK_TAB | VK_F4 | VK_SPACE),
        (false, true, false, true) => vk == VK_TAB,
        _ => false,
    }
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
    held: Cell<u16>,
    pending: RefCell<Vec<Shortcut>>,
    wake: async_channel::Sender<()>,
}

pub(super) struct Lock {
    capture: Rc<Capture>,
    _listener: Task<()>,
}

#[derive(Default)]
pub(super) enum Forwarding {
    #[default]
    Ready,
    Active(Lock),
    // Neither Esc nor a failed installation should retry on every frame.
    Paused,
    Unavailable,
}

impl Keyboard {
    pub fn stop_lock(&mut self) {
        self.forwarding = Forwarding::Ready;
    }

    pub fn pause_shortcuts(&mut self) {
        self.forwarding = Forwarding::Paused;
    }

    pub fn resume_shortcuts(&mut self) {
        if self.shortcuts_paused() {
            self.forwarding = Forwarding::Ready;
        }
    }

    pub fn shortcuts_paused(&self) -> bool {
        matches!(self.forwarding, Forwarding::Paused)
    }

    pub fn shortcuts_unavailable(&self) -> bool {
        matches!(self.forwarding, Forwarding::Unavailable)
    }

    pub fn lock_active(&self) -> bool {
        matches!(&self.forwarding, Forwarding::Active(lock) if lock.capture.active())
    }

    /// Recheck after the last key-up even if the remote picture is static.
    pub fn ready_for_shortcuts(&self) -> bool {
        matches!(self.forwarding, Forwarding::Ready) && !self.pressed() && self.local.is_empty()
    }

    /// The caller has checked the session, picture and GPUI focus. Check
    /// native focus too, and never take over the middle of an Alt+Tab.
    pub fn ensure_shortcuts<T: 'static>(
        &mut self,
        window: &Window,
        cx: &Context<T>,
        deliver: fn(&mut T, &mut Window, &mut Context<T>),
    ) {
        if !self.ready_for_shortcuts() || window.modifiers().modified() {
            return;
        }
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
            held: Cell::new(0),
            pending: RefCell::new(Vec::new()),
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
        if !unsafe { SetWindowSubclass(hwnd, Some(window_proc), 0, 0) }.as_bool()
            || !capture.active()
        {
            capture.stop();
            self.forwarding = Forwarding::Unavailable;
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
    pub(super) fn take(&self) -> Vec<Shortcut> {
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

    fn intercept(
        &self,
        vk: VIRTUAL_KEY,
        down: bool,
        pressed: impl Fn(VIRTUAL_KEY) -> bool,
    ) -> bool {
        let Some(index) = KEYS.iter().position(|&(key, _)| key == vk) else {
            return false;
        };
        let bit = 1 << index;
        let held = self.held.get();
        if held & bit != 0 {
            // One tap per physical press. Never turn a repeated Alt+F4
            // into more closes, or leak a letter after releasing Win first.
            if !down {
                self.held.set(held & !bit);
            }
            return true;
        }
        if !down || pressed(vk) {
            return false; // key-up or repeat of a press we never owned
        }
        let mods = Modifiers {
            control: pressed(VK_CONTROL),
            shift: pressed(VK_SHIFT),
            alt: pressed(VK_MENU),
            platform: pressed(VK_LWIN) || pressed(VK_RWIN),
            function: false,
        };
        if !allowed(vk, mods) {
            return false;
        }
        if self.pending.borrow().len() >= 8 || self.wake.is_closed() {
            self.stop();
            return false;
        }
        self.held.set(held | bit);
        self.pending.borrow_mut().push(Shortcut {
            code: KEYS[index].1,
            mods,
        });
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
            if key.flags & (LLKHF_INJECTED | LLKHF_LOWER_IL_INJECTED) == Default::default()
                && capture.intercept(
                    VIRTUAL_KEY(key.vkCode as u16),
                    matches!(w.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN),
                    |vk| unsafe { GetKeyState(vk.0.into()) < 0 },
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
    use gpui_kit::Keystroke;
    use windows::Win32::UI::Input::KeyboardAndMouse::{VK_DELETE, VK_ESCAPE, VK_L};

    #[test]
    fn escape_stays_local_until_refocus_or_click_and_does_not_split_a_chord() {
        let mut keyboard = Keyboard::default();
        assert!(keyboard.ready_for_shortcuts());
        let escape = Keystroke::parse("escape").unwrap();
        keyboard.pause_shortcuts();
        keyboard.consume(&escape);
        assert!(keyboard.consumed(&escape, false));
        assert!(!keyboard.ready_for_shortcuts());
        assert!(!keyboard.locked());
        keyboard.release();
        assert!(!keyboard.ready_for_shortcuts());

        keyboard.resume_shortcuts();
        assert!(keyboard.ready_for_shortcuts());
        keyboard.modifiers(Modifiers::alt(), false);
        assert!(!keyboard.ready_for_shortcuts());
        keyboard.modifiers(Modifiers::none(), false);
        assert!(keyboard.ready_for_shortcuts());
        let key = Keystroke::parse("a").unwrap();
        keyboard.key(&key, true, false);
        assert!(!keyboard.ready_for_shortcuts());
        keyboard.release();
        assert!(keyboard.ready_for_shortcuts());
    }

    #[test]
    fn only_allowlisted_nonsecure_chords_are_candidates() {
        let win = Modifiers::command();
        let alt = Modifiers::alt();
        for (key, _) in KEYS {
            assert!(!allowed(key, Modifiers::none()));
            assert!(!allowed(key, alt | win));
            assert!(!allowed(key, alt | Modifiers::control()));
            assert_eq!(allowed(key, win), key != VK_F4);
            let horizontal = matches!(key, VK_LEFT | VK_RIGHT);
            assert_eq!(allowed(key, win | Modifiers::control()), horizontal);
            assert_eq!(allowed(key, win | Modifiers::shift()), horizontal);
            assert!(!allowed(
                key,
                win | Modifiers::shift() | Modifiers::control()
            ));
            assert_eq!(allowed(key, alt), matches!(key, VK_F4 | VK_SPACE | VK_TAB));
            assert_eq!(allowed(key, alt | Modifiers::shift()), key == VK_TAB);
        }
        for key in [VK_ESCAPE, VK_DELETE, VK_L, VK_LWIN, VK_RWIN] {
            for mods in [win, alt, alt | Modifiers::control()] {
                assert!(!allowed(key, mods));
            }
        }
    }

    #[test]
    fn independent_arrow_taps_stay_owned_until_up_even_after_win_is_released() {
        let (wake, _rx) = async_channel::bounded(1);
        let capture = Capture {
            hwnd: HWND::default(),
            hook: Cell::new(None),
            held: Cell::new(0),
            pending: RefCell::new(Vec::new()),
            wake,
        };
        for key in [VK_LEFT, VK_RIGHT, VK_UP, VK_DOWN] {
            assert!(capture.intercept(key, true, |k| k == VK_RWIN));
            assert!(capture.intercept(key, true, |_| false));
        }
        for key in [VK_UP, VK_RIGHT, VK_LEFT, VK_DOWN] {
            assert!(capture.intercept(key, false, |_| false));
            assert!(!capture.intercept(key, true, |_| false));
        }
        let shortcuts = capture.pending.take();
        assert_eq!(
            shortcuts.iter().map(|s| s.code).collect::<Vec<_>>(),
            ["ArrowLeft", "ArrowRight", "ArrowUp", "ArrowDown"]
        );
        assert!(shortcuts.iter().all(|s| s.mods == Modifiers::command()));
    }

    #[test]
    fn owned_press_taps_once_and_unowned_repeats_stay_local() {
        let (wake, _rx) = async_channel::bounded(1);
        let capture = Capture {
            hwnd: HWND::default(),
            hook: Cell::new(None),
            held: Cell::new(0),
            pending: RefCell::new(Vec::new()),
            wake,
        };
        let win = |vk| vk == VK_LWIN;
        assert!(!capture.intercept(VK_R, true, |vk| vk == VK_R || win(vk)));
        assert!(!capture.intercept(VK_R, false, win));
        assert!(capture.intercept(VK_R, true, win));
        assert!(capture.intercept(VK_R, true, |_| false));
        assert!(capture.intercept(VK_R, false, |_| false));
        assert!(!capture.intercept(VK_R, true, |_| false));
        let taps = capture.pending.take();
        assert_eq!(taps.len(), 1);
        assert_eq!(taps[0].code, "KeyR");
        assert_eq!(taps[0].mods, Modifiers::command());
    }
}
