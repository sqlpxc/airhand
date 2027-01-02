//! Win32 raw input and one-pixel pointer confinement.
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use airhand_proto::session::InputEvent;
use anyhow::{Result, ensure};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, MONITOR_DEFAULTTONULL, MonitorFromPoint, ScreenToClient,
};
use windows::Win32::UI::Input::KeyboardAndMouse::GetFocus;
use windows::Win32::UI::Input::{
    GetRawInputData, GetRegisteredRawInputDevices, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT,
    RAWINPUTDEVICE, RAWINPUTHEADER, RAWMOUSE, RID_INPUT, RIDEV_REMOVE, RIM_TYPEMOUSE,
    RegisterRawInputDevices,
};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    ClipCursor, GetClientRect, GetClipCursor, GetCursorPos, GetForegroundWindow, GetSystemMetrics,
    IsChild, IsIconic, IsWindowVisible, RIM_INPUT, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, ShowCursor, WA_INACTIVE, WM_ACTIVATE, WM_ACTIVATEAPP,
    WM_CANCELMODE, WM_DESTROY, WM_INPUT, WM_KILLFOCUS, WM_MOVE, WM_NCDESTROY, WM_SHOWWINDOW,
    WM_SIZE, WindowFromPoint,
};

pub(super) fn foreground(hwnd: HWND) -> bool {
    unsafe {
        !hwnd.is_invalid()
            && GetForegroundWindow() == hwnd
            && IsWindowVisible(hwnd).as_bool()
            && !IsIconic(hwnd).as_bool()
    }
}

// GetFocus is specific to the calling input queue. Only arm from the UI thread.
pub(super) fn focused(hwnd: HWND) -> bool {
    foreground(hwnd) && unsafe { GetFocus() == hwnd }
}

/// Physical client pixels. A D3D presenter is an input-transparent child.
/// Do not treat stale GPUI coordinates behind another window as a hover.
pub fn pointer(hwnd: HWND) -> Option<[i32; 2]> {
    if !focused(hwnd) {
        return None;
    }
    let mut p = POINT::default();
    unsafe {
        GetCursorPos(&mut p).ok()?;
        let hit = WindowFromPoint(p);
        if hit != hwnd && !IsChild(hwnd, hit).as_bool() {
            return None;
        }
        if !ScreenToClient(hwnd, &mut p).as_bool() {
            return None;
        }
    }
    Some([p.x, p.y])
}

// Raw mouse registration is process-wide. Don't replace a registration made
// by another window/library (including one for the whole Generic Desktop page).
const GENERIC_DESKTOP: u16 = 1;
const MOUSE: u16 = 2;
const DEVICE_SIZE: u32 = size_of::<RAWINPUTDEVICE>() as u32;

fn registered_mouse() -> Result<Option<RAWINPUTDEVICE>> {
    let mut count = 0;
    ensure!(
        unsafe { GetRegisteredRawInputDevices(None, &mut count, DEVICE_SIZE) } != u32::MAX,
        "cannot query raw input registrations"
    );
    if count == 0 {
        return Ok(None);
    }
    let mut devices = vec![RAWINPUTDEVICE::default(); count as usize];
    let n = unsafe {
        GetRegisteredRawInputDevices(Some(devices.as_mut_ptr()), &mut count, DEVICE_SIZE)
    };
    ensure!(n != u32::MAX, "cannot read raw input registrations");
    Ok(devices
        .into_iter()
        .take(n as usize)
        .find(|d| d.usUsagePage == GENERIC_DESKTOP && matches!(d.usUsage, 0 | MOUSE)))
}

fn mouse_device(hwnd: HWND) -> RAWINPUTDEVICE {
    RAWINPUTDEVICE {
        usUsagePage: GENERIC_DESKTOP,
        usUsage: MOUSE,
        hwndTarget: hwnd,
        // Foreground only, leaving legacy click and wheel messages for GPUI.
        ..Default::default()
    }
}

fn unregister(hwnd: HWND) {
    if registered_mouse().ok().flatten() == Some(mouse_device(hwnd)) {
        let remove = RAWINPUTDEVICE {
            dwFlags: RIDEV_REMOVE,
            ..mouse_device(HWND::default())
        };
        let _ = unsafe { RegisterRawInputDevices(&[remove], DEVICE_SIZE) };
    }
}

fn cursor_clip() -> Result<RECT> {
    let mut rect = RECT::default();
    unsafe { GetClipCursor(&mut rect)? };
    Ok(rect)
}

fn desktop_bounds() -> RECT {
    unsafe {
        let left = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let top = GetSystemMetrics(SM_YVIRTUALSCREEN);
        RECT {
            left,
            top,
            right: left + GetSystemMetrics(SM_CXVIRTUALSCREEN),
            bottom: top + GetSystemMetrics(SM_CYVIRTUALSCREEN),
        }
    }
}

// Pin to an actual display tile, not the window center (which can be in a
// monitor gap). Automatic mode pins in place so a drag doesn't jump on exit.
fn pin(hwnd: HWND, [x, y]: [i32; 2]) -> Result<RECT> {
    let mut client = RECT::default();
    unsafe { GetClientRect(hwnd, &mut client)? };
    ensure!(
        (0..client.right).contains(&x) && (0..client.bottom).contains(&y),
        "point outside game window"
    );
    let mut p = POINT { x, y };
    unsafe { ClientToScreen(hwnd, &mut p).ok()? };
    ensure!(
        !unsafe { MonitorFromPoint(p, MONITOR_DEFAULTTONULL) }.is_invalid(),
        "game position is off screen"
    );
    Ok(RECT {
        left: p.x,
        top: p.y,
        right: p.x + 1,
        bottom: p.y + 1,
    })
}

// Avoid pointers into a view (or a borrowed TLS slot) across reentrant Win32
// callbacks. The subclass and the guard always run on the same GUI thread.
thread_local! {
    static CAPTURE: RefCell<Weak<Capture>> = const { RefCell::new(Weak::new()) };
}

struct Capture {
    hwnd: HWND,
    point: [i32; 2],
    clip: Cell<Option<RECT>>,
    hidden: u32,
    send: Box<dyn Fn(Vec<InputEvent>)>,
}

pub struct MouseLock(Rc<Capture>);

impl MouseLock {
    pub fn is_active(&self) -> bool {
        self.0.clip.get().is_some()
    }

    pub fn point(&self) -> [i32; 2] {
        self.0.point
    }

    pub fn new(
        parent: isize,
        point: [i32; 2],
        send: impl Fn(Vec<InputEvent>) + Send + Sync + 'static,
    ) -> Result<Self> {
        let hwnd = HWND(parent as _);
        ensure!(focused(hwnd), "game window does not have focus");
        let clip = pin(hwnd, point)?;
        ensure!(
            cursor_clip()? == desktop_bounds(),
            "cursor already confined"
        );
        ensure!(registered_mouse()?.is_none(), "raw mouse already in use");
        unsafe { RegisterRawInputDevices(&[mouse_device(hwnd)], DEVICE_SIZE)? };
        if let Err(error) = unsafe { ClipCursor(Some(&clip)) } {
            unregister(hwnd);
            return Err(error.into());
        }
        // Balance exactly our decrements, including if already hidden.
        let mut hidden = 1;
        while unsafe { ShowCursor(false) } >= 0 {
            hidden += 1;
        }
        let lock = Self(Rc::new(Capture {
            hwnd,
            point,
            clip: Cell::new(Some(clip)),
            hidden,
            send: Box::new(send),
        }));
        CAPTURE.with_borrow_mut(|slot| *slot = Rc::downgrade(&lock.0));
        ensure!(
            unsafe { SetWindowSubclass(hwnd, Some(mouse_proc), 0, 0) }.as_bool(),
            "cannot listen for raw mouse input"
        );
        ensure!(lock.0.owns_clip(), "game window lost mouse focus");
        Ok(lock)
    }
}

impl Drop for MouseLock {
    fn drop(&mut self) {
        self.0.release();
    }
}

impl Capture {
    fn owns_clip(&self) -> bool {
        let Some(clip) = self.clip.get() else {
            return false;
        };
        focused(self.hwnd) && cursor_clip().ok() == Some(clip)
    }

    fn recenter(&self) -> Result<()> {
        ensure!(self.owns_clip(), "lost cursor clip");
        let rect = pin(self.hwnd, self.point)?;
        if self.clip.get() != Some(rect) {
            unsafe { ClipCursor(Some(&rect))? };
            self.clip.set(Some(rect));
        }
        Ok(())
    }

    fn release(&self) {
        let Some(clip) = self.clip.take() else { return };
        unsafe {
            let _ = RemoveWindowSubclass(self.hwnd, Some(mouse_proc), 0);
            // Another foreground window may already have changed the clip.
            if cursor_clip().ok() == Some(clip) {
                let _ = ClipCursor(None);
            }
            for _ in 0..self.hidden {
                ShowCursor(true);
            }
        }
        unregister(self.hwnd);
    }
}

unsafe extern "system" fn mouse_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    if let Some(capture) = CAPTURE.with_borrow(Weak::upgrade)
        && capture.hwnd == hwnd
        && capture.clip.get().is_some()
    {
        match msg {
            WM_KILLFOCUS | WM_CANCELMODE | WM_DESTROY | WM_NCDESTROY => capture.release(),
            WM_ACTIVATE if wp.0 & 0xffff == WA_INACTIVE as usize => capture.release(),
            WM_ACTIVATEAPP | WM_SHOWWINDOW if wp.0 == 0 => capture.release(),
            WM_MOVE | WM_SIZE if capture.recenter().is_err() => capture.release(),
            WM_INPUT if !capture.owns_clip() => capture.release(),
            WM_INPUT if wp.0 == RIM_INPUT as usize => {
                if let Some(delta) = read_delta(lp) {
                    let send = std::panic::AssertUnwindSafe(|| (capture.send)(vec![delta]));
                    if std::panic::catch_unwind(send).is_err() {
                        capture.release();
                    }
                }
            }
            _ => {}
        }
    }
    // Includes WM_INPUT: Windows requires default processing for cleanup.
    unsafe { DefSubclassProc(hwnd, msg, wp, lp) }
}

fn read_delta(lp: LPARAM) -> Option<InputEvent> {
    let mut packet = RAWINPUT::default();
    let mut size = size_of::<RAWINPUT>() as u32;
    let copied = unsafe {
        GetRawInputData(
            HRAWINPUT(lp.0 as _),
            RID_INPUT,
            Some((&raw mut packet).cast()),
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        )
    };
    if copied != size_of::<RAWINPUT>() as u32 || packet.header.dwType != RIM_TYPEMOUSE.0 {
        return None;
    }
    // SAFETY: the full packet is present and the header selects the mouse arm.
    relative_motion(unsafe { packet.data.mouse })
}

fn relative_motion(mouse: RAWMOUSE) -> Option<InputEvent> {
    let (dx, dy) = (mouse.lLastX, mouse.lLastY);
    (mouse.usFlags.0 & MOUSE_MOVE_ABSOLUTE.0 == 0 && (dx != 0 || dy != 0))
        .then_some(InputEvent::MouseDelta { dx, dy })
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::Input::MOUSE_MOVE_NOCOALESCE;

    #[test]
    fn neither_guard_can_arm_without_a_window() {
        assert!(MouseLock::new(0, [0, 0], |_| unreachable!()).is_err());
        assert!(crate::gaming::Gamepads::start(0, |_| unreachable!()).is_err());
    }

    #[test]
    fn raw_counts_are_unscaled_and_never_include_absolute_or_button_only_packets() {
        let mut mouse = RAWMOUSE::default();
        mouse.Anonymous.ulButtons = 1;
        assert_eq!(relative_motion(mouse), None);
        mouse.usFlags = MOUSE_MOVE_NOCOALESCE;
        mouse.lLastX = -3;
        mouse.lLastY = 70_000;
        assert_eq!(
            relative_motion(mouse),
            Some(InputEvent::MouseDelta { dx: -3, dy: 70_000 })
        );
        mouse.usFlags.0 |= MOUSE_MOVE_ABSOLUTE.0;
        assert_eq!(relative_motion(mouse), None);
    }
}
