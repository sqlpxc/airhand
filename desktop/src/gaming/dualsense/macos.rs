//! USB HID and Core Audio are owned by the same IOKit worker.
use anyhow::{Result, anyhow, bail};
use std::ffi::c_void;

unsafe extern "C" {
    fn ah_ds_open(error: *mut i32, detail: *mut u8, detail_len: usize) -> *mut c_void;
    fn ah_ds_feature(device: *mut c_void, id: u8, bytes: *mut u8, len: usize) -> bool;
    fn ah_ds_poll(device: *mut c_void, report: *mut u8) -> i32;
    fn ah_ds_output(device: *mut c_void, report: *const u8, len: usize) -> bool;
    fn ah_ds_audio(device: *mut c_void, bytes: *const u8, len: usize);
    fn ah_ds_audio_idle(device: *mut c_void);
    fn ah_ds_record(device: *mut c_void, on: bool) -> i32;
    fn ah_ds_read(device: *mut c_void, bytes: *mut u8, len: usize) -> bool;
    fn ah_ds_close(device: *mut c_void);
}

pub(super) struct Device(*mut c_void);
impl Drop for Device {
    fn drop(&mut self) {
        unsafe { ah_ds_close(self.0) }
    }
}
impl Device {
    pub(super) fn feature(&self, id: u8, n: usize) -> Result<Vec<u8>> {
        let mut bytes = vec![0; n];
        if !unsafe { ah_ds_feature(self.0, id, bytes.as_mut_ptr(), n) } {
            bail!("USB HID GET_REPORT {id:#04x}");
        }
        Ok(bytes)
    }

    pub(super) fn open() -> Result<Self> {
        let mut error = 0;
        let mut detail = [0u8; 256];
        let raw = unsafe { ah_ds_open(&mut error, detail.as_mut_ptr(), detail.len()) };
        if raw.is_null() {
            let len = detail.iter().position(|&b| b == 0).unwrap_or(detail.len());
            let msg = String::from_utf8_lossy(&detail[..len]).trim().to_string();
            if !msg.is_empty() {
                bail!(msg);
            }
            bail!(match error {
                2 => "USB HID access",
                3 => "DualSense 48 kHz / 4 ch output",
                4 => "Multiple USB DualSense controllers",
                _ => "USB DualSense (054c:0ce6)",
            });
        }
        Ok(Self(raw))
    }

    pub(super) fn output(&self, b: &[u8]) -> Result<()> {
        unsafe { ah_ds_output(self.0, b.as_ptr(), b.len()) }
            .then_some(())
            .ok_or_else(|| anyhow!("USB HID SET_REPORT"))
    }

    pub(super) fn audio(&mut self, b: &[u8]) {
        unsafe { ah_ds_audio(self.0, b.as_ptr(), b.len()) }
    }

    pub(super) fn idle(&mut self) {
        unsafe { ah_ds_audio_idle(self.0) }
    }

    pub(super) fn record(&mut self, on: bool) -> Result<bool> {
        match unsafe { ah_ds_record(self.0, on) } {
            1 => Ok(true),
            0 => Ok(false), // Waiting for permission
            _ => Err(anyhow!("DualSense microphone permission / 48 kHz")),
        }
    }

    pub(super) fn poll(&mut self, report: &mut [u8; 64]) -> Result<bool> {
        match unsafe { ah_ds_poll(self.0, report.as_mut_ptr()) } {
            1 => Ok(true),
            0 => Ok(false),
            _ => Err(anyhow!("DualSense disconnected")),
        }
    }

    pub(super) fn read(&mut self, pcm: &mut [u8; 768]) -> Result<bool> {
        Ok(unsafe { ah_ds_read(self.0, pcm.as_mut_ptr(), pcm.len()) })
    }
}
