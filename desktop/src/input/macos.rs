//! Ask macOS to yield symbolic hotkeys to this key window. Ordinary GPUI
//! events still perform translation, modifier swapping and key-up recovery.
use super::{Keyboard, shortcuts::Forwarding};
use gpui_kit::{Context, Window};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::ffi::c_void;
use std::ptr::NonNull;

unsafe extern "C" {
    fn ah_hotkeys_trusted() -> bool;
    fn ah_hotkeys_acquire(view: *mut c_void) -> *mut c_void;
    fn ah_hotkeys_active(lock: *mut c_void) -> bool;
    fn ah_hotkeys_release(lock: *mut c_void);
}

pub(crate) fn trusted() -> bool {
    // No prompt. Only the user's Settings button can ask for permission.
    unsafe { ah_hotkeys_trusted() }
}

pub(super) struct Lock(NonNull<c_void>);

impl Keyboard {
    pub(super) fn acquire<T: 'static>(
        &mut self,
        window: &Window,
        _: &Context<T>,
        _: fn(&mut T, &mut Window, &mut Context<T>),
    ) {
        let Ok(handle) = HasWindowHandle::window_handle(window) else {
            return;
        };
        let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
            return;
        };
        // SAFETY: GPUI owns this view on the main thread. The non-Send
        // result holds a weak window, not a borrowed view.
        let token = unsafe { ah_hotkeys_acquire(handle.ns_view.as_ptr()) };
        self.forwarding = match NonNull::new(token) {
            Some(token) => Forwarding::Active(Lock(token)),
            None => Forwarding::Unavailable,
        };
    }

    pub fn lock_active(&self) -> bool {
        matches!(&self.forwarding, Forwarding::Active(lock) if unsafe { ah_hotkeys_active(lock.0.as_ptr()) })
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        // SAFETY: release the single retained reference on the same thread.
        unsafe { ah_hotkeys_release(self.0.as_ptr()) }
    }
}
