use std::cell::RefCell;
use tauri::{AppHandle, Manager, WebviewWindow};

thread_local! {
    // Native grabs must be acquired and released on the window event thread.
    static ACTIVE: RefCell<Option<(String, platform::Grab)>> = const { RefCell::new(None) };
}

pub fn release(label: &str) {
    ACTIVE.with_borrow_mut(|current| {
        if current.as_ref().is_some_and(|(owner, _)| owner == label) {
            current.take();
        }
    });
}

#[tauri::command]
pub async fn set_shortcut_capture(
    app: AppHandle,
    label: String,
    enabled: bool,
    keys: tauri::ipc::Channel<(&'static str, bool)>,
) -> Result<(), String> {
    let window = if label == crate::CONSOLE {
        app.get_webview_window(&label)
    } else {
        crate::popout::window(&app, &label)
    };
    let window = window.ok_or("Remote window is closed")?;
    #[cfg(not(windows))]
    let _ = keys;
    let (send, recv) = tokio::sync::oneshot::channel();
    app.run_on_main_thread(move || {
        let result = if enabled {
            #[cfg(not(windows))]
            if !window.is_focused().unwrap_or(false) {
                let _ = send.send(Err("Remote window is not focused".into()));
                return;
            }
            ACTIVE.with_borrow_mut(|current| {
                if current.as_ref().is_some_and(|(owner, _)| owner == &label) {
                    return Ok(());
                }
                current.take();
                #[cfg(windows)]
                let grab = platform::Grab::new(&window, keys)?;
                #[cfg(not(windows))]
                let grab = platform::Grab::new(&window)?;
                *current = Some((label, grab));
                Ok(())
            })
        } else {
            release(&label);
            Ok(())
        };
        let _ = send.send(result);
    })
    .map_err(|e| e.to_string())?;
    recv.await.map_err(|e| e.to_string())?
}

#[cfg(windows)]
mod platform {
    use super::RefCell;
    use super::WebviewWindow;
    use crate::host::{
        INJECTED,
        keymap::{Key, dom_code},
    };
    use std::sync::mpsc::{self, Sender};
    use windows::Win32::{
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::*,
    };

    type Edge = (&'static str, bool);
    thread_local! {
        static TARGET: RefCell<Option<(HWND, Sender<Edge>)>> = const { RefCell::new(None) };
    }

    pub struct Grab(u32);
    impl Grab {
        pub fn new(
            window: &WebviewWindow,
            keys: tauri::ipc::Channel<Edge>,
        ) -> Result<Self, String> {
            let hwnd = HWND(window.hwnd().map_err(|e| e.to_string())?.0);
            if unsafe { GetForegroundWindow() } != hwnd {
                return Err("Remote window is not in the foreground".into());
            }
            let (tx, rx) = mpsc::channel();
            // Keep IPC off the low-level hook's thread. One sender preserves down/up order.
            std::thread::Builder::new()
                .name("remote-shortcuts".into())
                .spawn(move || {
                    for edge in rx {
                        if keys.send(edge).is_err() {
                            break;
                        }
                    }
                })
                .map_err(|e| e.to_string())?;
            let owner = hwnd.0 as usize;
            let (ready, started) = mpsc::sync_channel(1);
            std::thread::Builder::new()
                .name("shortcut-hook".into())
                .spawn(move || {
                    // A stalled window thread can cause Windows to silently remove its low-level hook.
                    let mut msg = MSG::default();
                    unsafe {
                        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                    }
                    let hook = unsafe {
                        GetModuleHandleW(None).and_then(|module| {
                            SetWindowsHookExW(
                                WH_KEYBOARD_LL,
                                Some(keyboard),
                                Some(HINSTANCE(module.0)),
                                0,
                            )
                        })
                    };
                    let hook = match hook {
                        Ok(hook) => hook,
                        Err(e) => {
                            let _ = ready.send(Err(e.to_string()));
                            return;
                        }
                    };
                    TARGET.replace(Some((HWND(owner as _), tx)));
                    let tid = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
                    if ready.send(Ok(tid)).is_ok() {
                        while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
                            unsafe {
                                DispatchMessageW(&msg);
                            }
                        }
                    }
                    TARGET.take();
                    unsafe {
                        let _ = UnhookWindowsHookEx(hook);
                    }
                })
                .map_err(|e| e.to_string())?;
            Ok(Self(started.recv().map_err(|e| e.to_string())??))
        }
    }
    impl Drop for Grab {
        fn drop(&mut self) {
            unsafe {
                let _ = PostThreadMessageW(self.0, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
    }

    unsafe extern "system" fn keyboard(code: i32, msg: WPARAM, data: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32
            && TARGET.with_borrow(|target| {
                let Some((owner, send)) = target else {
                    return false;
                };
                if unsafe { GetForegroundWindow() } != *owner {
                    return false;
                }
                let k = unsafe { &*(data.0 as *const KBDLLHOOKSTRUCT) };
                if k.dwExtraInfo == INJECTED {
                    return false;
                }
                let key = match k.vkCode {
                    0x13 => Key::Vk(0x13),          // Pause shares a scan code with NumLock.
                    0xa1 => Key::Scan(0x36, false), // Right Shift with an IME.
                    0x90 => Key::Scan(0x45, true),
                    _ => Key::Scan(k.scanCode as u16, k.flags.contains(LLKHF_EXTENDED)),
                };
                let down = matches!(msg.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
                dom_code(key).is_some_and(|name| send.send((name, down)).is_ok())
            })
        {
            return LRESULT(1);
        }
        unsafe { CallNextHookEx(None, code, msg, data) }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::WebviewWindow;
    use std::ffi::c_void;
    #[link(name = "Carbon", kind = "framework")]
    unsafe extern "C" {
        fn PushSymbolicHotKeyMode(options: u32) -> *mut c_void;
        fn PopSymbolicHotKeyMode(token: *mut c_void);
    }
    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> bool;
    }
    pub struct Grab(*mut c_void);
    impl Grab {
        pub fn new(_: &WebviewWindow) -> Result<Self, String> {
            if !unsafe { AXIsProcessTrusted() } {
                return Err("macOS Accessibility permission required".into());
            }
            let token = unsafe { PushSymbolicHotKeyMode(1) }; // kHIHotKeyModeAllDisabled
            if token.is_null() {
                return Err("macOS declined shortcut capture".into());
            }
            Ok(Self(token))
        }
    }
    impl Drop for Grab {
        fn drop(&mut self) {
            unsafe { PopSymbolicHotKeyMode(self.0) };
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::WebviewWindow;
    use glib::translate::ToGlibPtr;
    use gtk::{gdk, prelude::*};
    pub struct Grab(gdk::Seat);
    impl Grab {
        pub fn new(window: &WebviewWindow) -> Result<Self, String> {
            let top = window.gtk_window().map_err(|e| e.to_string())?;
            let surface = top.window().ok_or("Window is not mapped")?;
            let seat = surface.display().default_seat().ok_or("No keyboard seat")?;
            let result = unsafe {
                gdk::ffi::gdk_seat_grab(
                    seat.to_glib_none().0,
                    surface.to_glib_none().0,
                    gdk::ffi::GDK_SEAT_CAPABILITY_KEYBOARD,
                    1,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    None,
                    std::ptr::null_mut(),
                )
            };
            if result != gdk::ffi::GDK_GRAB_SUCCESS {
                return Err(format!("Keyboard grab failed ({result})"));
            }
            Ok(Self(seat))
        }
    }
    impl Drop for Grab {
        fn drop(&mut self) {
            self.0.ungrab();
        }
    }
}
