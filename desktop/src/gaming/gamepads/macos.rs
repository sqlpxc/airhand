use super::{Pad, SLOTS, Sample};
use crate::gaming::GamepadFocusLost;
use anyhow::{Context, Result, bail, ensure};
use raw_window_handle::{RawWindowHandle, WindowHandle};
use std::ffi::c_void;
use std::ptr::NonNull;

unsafe extern "C" {
    fn ah_pads_open(view: *mut c_void) -> *mut c_void;
    fn ah_pads_read(pads: *mut c_void, states: *mut Pad) -> i32;
    fn ah_pads_rumble(pads: *mut c_void, index: u8, large: u8, small: u8);
    fn ah_pads_close(pads: *mut c_void);
}

const _: () = assert!(SLOTS == 4 && size_of::<Pad>() == 12);

pub(super) struct Devices(NonNull<c_void>);

impl Devices {
    pub(super) fn open(parent: WindowHandle<'_>) -> Result<Self> {
        let RawWindowHandle::AppKit(handle) = parent.as_raw() else {
            bail!("no AppKit view");
        };
        // The borrowed NSView is only used during open. The retained
        // GameController bridge has a weak reference to the owning window.
        let pads = unsafe { ah_pads_open(handle.ns_view.as_ptr()) };
        Ok(Self(NonNull::new(pads).context(GamepadFocusLost)?))
    }

    pub(super) fn sample(&mut self) -> Result<Sample> {
        let mut states = [Pad::default(); SLOTS];
        let mask = unsafe { ah_pads_read(self.0.as_ptr(), states.as_mut_ptr()) };
        ensure!(mask >= 0, GamepadFocusLost);
        Ok(std::array::from_fn(|i| {
            (mask & (1 << i) != 0).then_some(states[i])
        }))
    }

    pub(super) fn rumble(&mut self, i: usize, [large, small]: [u8; 2]) {
        unsafe { ah_pads_rumble(self.0.as_ptr(), i as u8, large, small) };
    }
}

impl Drop for Devices {
    fn drop(&mut self) {
        unsafe { ah_pads_close(self.0.as_ptr()) };
    }
}
