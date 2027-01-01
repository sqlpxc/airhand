//! Standard wired DualSense only. Identify the physical USB function before
//! opening anything, including when this PC also hosts a USB/IP DualSense.
use super::wasapi::Audio;
use anyhow::{Context, Result, bail, ensure};
use windows::{
    Win32::{
        Devices::{DeviceAndDriverInstallation::*, HumanInterfaceDevice::*, Properties::*},
        Foundation::{
            ERROR_IO_PENDING, ERROR_OPERATION_ABORTED, GENERIC_READ, GENERIC_WRITE, HANDLE,
            WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        Storage::FileSystem::{
            CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
            ReadFile, WriteFile,
        },
        System::{
            IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
            Threading::{CreateEventW, WaitForSingleObject},
        },
    },
    core::{GUID, Owned, PCWSTR},
};

fn instance(node: u32) -> Option<String> {
    let mut id = [0u16; MAX_DEVICE_ID_LEN as usize];
    unsafe {
        (CM_Get_Device_IDW(node, &mut id, 0) == CR_SUCCESS).then_some(())?;
    }
    let end = id.iter().position(|&c| c == 0)?;
    Some(String::from_utf16_lossy(&id[..end]).to_ascii_uppercase())
}

fn parent(node: u32) -> Option<u32> {
    let mut p = 0;
    unsafe { (CM_Get_Parent(&mut p, node, 0) == CR_SUCCESS).then_some(p) }
}

fn physical_usb(hid: u32) -> Option<GUID> {
    let interface = parent(hid)?;
    if !instance(interface)?.starts_with("USB\\VID_054C&PID_0CE6&MI_03\\") {
        return None;
    }
    // usbip-win2's emulated host controller is ROOT\USB. Do not loop a
    // forwarded gamepad back into another session, even if it has the same VID/PID.
    let mut node = interface;
    for _ in 0..12 {
        node = parent(node)?;
        let id = instance(node)?;
        if id.starts_with("USB\\ROOT_HUB") {
            let bus = instance(parent(node)?)?;
            if !bus.starts_with("PCI\\") && !bus.starts_with("ACPI\\") {
                return None;
            }
            let mut container = GUID::zeroed();
            let mut ty = DEVPROPTYPE::default();
            let mut size = size_of::<GUID>() as u32;
            let status = unsafe {
                CM_Get_DevNode_PropertyW(
                    hid,
                    &DEVPKEY_Device_ContainerId,
                    &mut ty,
                    Some((&raw mut container).cast()),
                    &mut size,
                    0,
                )
            };
            return (status == CR_SUCCESS
                && ty == DEVPROP_TYPE_GUID
                && size == 16
                && container != GUID::zeroed())
            .then_some(container);
        }
    }
    None
}

fn find() -> Result<(Vec<u16>, GUID)> {
    unsafe {
        let guid = HidD_GetHidGuid();
        let set = Owned::new(SetupDiGetClassDevsW(
            Some(&guid),
            PCWSTR::null(),
            None,
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        )?);
        let mut found = None;
        for i in 0.. {
            let mut data = SP_DEVINFO_DATA {
                cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
                ..Default::default()
            };
            if SetupDiEnumDeviceInfo(*set, i, &mut data).is_err() {
                break;
            }
            let Some(id) = instance(data.DevInst) else {
                continue;
            };
            if !id.starts_with("HID\\VID_054C&PID_0CE6&MI_03\\") {
                continue;
            }
            let Some(container) = physical_usb(data.DevInst) else {
                continue;
            };
            ensure!(found.is_none(), "Multiple USB DualSense controllers");
            let id: Vec<_> = id.encode_utf16().chain([0]).collect();
            let flags = CM_GET_DEVICE_INTERFACE_LIST_PRESENT;
            let mut n = 0;
            ensure!(
                CM_Get_Device_Interface_List_SizeW(&mut n, &guid, PCWSTR(id.as_ptr()), flags)
                    == CR_SUCCESS
                    && n > 1,
                "DualSense HID interface missing"
            );
            let mut path = vec![0; n as usize];
            ensure!(
                CM_Get_Device_Interface_ListW(&guid, PCWSTR(id.as_ptr()), &mut path, flags)
                    == CR_SUCCESS
                    && path[0] != 0,
                "DualSense HID path"
            );
            found = Some((path, container));
        }
        found.context("USB DualSense (054c:0ce6)")
    }
}

// Offsets include the report ID. A zero-strength rumble command must release
// the emulated rumble path or the controller keeps ignoring the PCM channels.
fn output_report(report: &[u8]) -> Result<[u8; 48]> {
    ensure!(
        (48..=64).contains(&report.len()) && report[0] == 2,
        "invalid DualSense output"
    );
    let mut bytes = [0; 48];
    bytes.copy_from_slice(&report[..48]);
    if (bytes[1] & 1 != 0 || bytes[39] & 4 != 0) && bytes[1] & 2 != 0 && bytes[3..5] == [0, 0] {
        bytes[1] &= !3;
        bytes[39] &= !4;
    }
    Ok(bytes)
}

struct Hid {
    file: Owned<HANDLE>,
    event: Owned<HANDLE>,
    feature_len: usize,
}

impl Hid {
    fn open(path: &[u16]) -> Result<Self> {
        unsafe {
            let file = Owned::new(
                CreateFileW(
                    PCWSTR(path.as_ptr()),
                    GENERIC_READ.0 | GENERIC_WRITE.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED,
                    None,
                )
                .context("DualSense HID access")?,
            );
            let mut data = PHIDP_PREPARSED_DATA::default();
            ensure!(
                HidD_GetPreparsedData(*file, &mut data),
                "DualSense HID descriptor"
            );
            let mut caps = HIDP_CAPS::default();
            let status = HidP_GetCaps(data, &mut caps);
            HidD_FreePreparsedData(data);
            ensure!(
                status == HIDP_STATUS_SUCCESS
                    && caps.UsagePage == 1
                    && caps.Usage == 5
                    && caps.InputReportByteLength == 64
                    && caps.OutputReportByteLength == 48
                    && caps.FeatureReportByteLength >= 64,
                "Unexpected DualSense HID report sizes"
            );
            HidD_SetNumInputBuffers(*file, 4);
            let event = Owned::new(CreateEventW(None, true, false, PCWSTR::null())?);
            Ok(Self {
                file,
                event,
                feature_len: caps.FeatureReportByteLength as usize,
            })
        }
    }

    // One transfer at a time on this worker. The buffer and OVERLAPPED remain
    // valid until completion, even on timeout, cancellation or physical unplug.
    fn transfer(&self, buf: &mut [u8], write: bool) -> Result<bool> {
        unsafe {
            let mut op = OVERLAPPED {
                hEvent: *self.event,
                ..Default::default()
            };
            let mut n = 0;
            let start = if write {
                WriteFile(*self.file, Some(buf), Some(&mut n), Some(&mut op))
            } else {
                ReadFile(*self.file, Some(buf), Some(&mut n), Some(&mut op))
            };
            if let Err(e) = start {
                if e.code() != ERROR_IO_PENDING.to_hresult() {
                    return Err(e.into());
                }
                let wait = WaitForSingleObject(*self.event, if write { 100 } else { 6 });
                if wait != WAIT_OBJECT_0 {
                    let _ = CancelIoEx(*self.file, Some(&op));
                    let done = GetOverlappedResult(*self.file, &op, &mut n, true);
                    if !write
                        && wait == WAIT_TIMEOUT
                        && done
                            .as_ref()
                            .is_err_and(|e| e.code() == ERROR_OPERATION_ABORTED.to_hresult())
                    {
                        return Ok(false);
                    }
                    done.context("DualSense HID transfer timed out")?;
                } else {
                    GetOverlappedResult(*self.file, &op, &mut n, false)?;
                }
            }
            ensure!(
                n as usize == buf.len(),
                "Short DualSense HID transfer ({n} bytes)"
            );
            Ok(true)
        }
    }

    fn reset(&self) -> Result<()> {
        let mut off = [0u8; 48];
        off[..2].copy_from_slice(&[2, 0x0c]);
        off[11] = 5;
        off[22] = 5;
        self.transfer(&mut off, true)?;
        Ok(())
    }
}

pub(super) struct Device {
    hid: Hid,
    audio: Audio,
}

impl Device {
    pub(super) fn open() -> Result<Self> {
        let (path, container) = find()?;
        let hid = Hid::open(&path)?;
        let audio = Audio::open(container)?;
        hid.reset().context("DualSense HID reset effects")?;
        Ok(Self { hid, audio })
    }

    pub(super) fn feature(&self, id: u8, n: usize) -> Result<Vec<u8>> {
        // HidD_GetFeature requires the maximum descriptor size even for short reports.
        let mut bytes = vec![0; self.hid.feature_len];
        bytes[0] = id;
        if !unsafe {
            HidD_GetFeature(
                *self.hid.file,
                bytes.as_mut_ptr().cast(),
                bytes.len() as u32,
            )
        } || bytes[0] != id
            || n > bytes.len()
        {
            bail!("DualSense HID GET_REPORT {id:#04x}");
        }
        bytes.truncate(n);
        Ok(bytes)
    }

    pub(super) fn output(&self, b: &[u8]) -> Result<()> {
        self.hid
            .transfer(&mut output_report(b)?, true)
            .context("DualSense HID output")?;
        Ok(())
    }

    pub(super) fn audio(&mut self, b: &[u8]) {
        self.audio.push(b);
    }

    pub(super) fn idle(&mut self) {
        self.audio.idle();
    }

    pub(super) fn record(&mut self, on: bool) -> Result<bool> {
        self.audio
            .record(on)
            .context("DualSense microphone permission / 48 kHz")?;
        Ok(true)
    }

    pub(super) fn poll(&mut self, report: &mut [u8; 64]) -> Result<bool> {
        self.audio
            .render()
            .context("DualSense 48 kHz / 4 ch playback")?;
        if !self
            .hid
            .transfer(report, false)
            .context("DualSense HID input")?
        {
            return Ok(false);
        }
        if report[0] != 1 {
            bail!("Unexpected DualSense input report");
        }
        Ok(true)
    }

    pub(super) fn read(&mut self, pcm: &mut [u8; 768]) -> Result<bool> {
        self.audio.read(pcm).context("DualSense microphone capture")
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        self.audio.idle();
        let _ = self.audio.record(false);
        let _ = self.hid.reset();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn only_zero_motor_commands_release_pcm_mode() {
        for (flags, mode) in [(3, 0), (2, 4)] {
            let mut data = [0x55; 64];
            data[0] = 2;
            data[1] = 0xfc | flags;
            data[39] = 2 | mode;
            assert_eq!(output_report(&data).unwrap(), data[..48]);
            data[3..5].fill(0);
            let stopped = output_report(&data).unwrap();
            data[1] = 0xfc;
            data[39] = 2;
            assert_eq!(stopped, data[..48]);
            data[1] = 2;
            assert_eq!(output_report(&data).unwrap(), data[..48]);
        }
        assert!(output_report(&[2; 47]).is_err());
        assert!(output_report(&[2; 65]).is_err());
        assert!(output_report(&[1; 48]).is_err());
    }

    // Measure changes in the three acceleration axes without logging reports.
    fn measure(device: &mut Device, name: &str, ms: u64, channel: Option<usize>) -> Result<()> {
        let start = Instant::now();
        let mut previous = [0f64; 3];
        let (mut sum, mut count, mut sent) = (0.0, 0, 0);
        let mut report = [0; 64];
        while start.elapsed() < Duration::from_millis(ms) {
            if let Some(ch) = channel
                && sent <= start.elapsed().as_micros() * 48 / 1000
            {
                let mut block = [0u8; 192 * 8];
                for frame in block.chunks_exact_mut(8) {
                    let phase = std::f64::consts::TAU * sent as f64 / 480.0;
                    let v = (phase.sin() * 7800.0) as i16;
                    frame[2 * ch..2 * ch + 2].copy_from_slice(&v.to_le_bytes());
                    sent += 1;
                }
                device.audio(&block);
            }
            if !device.poll(&mut report)? {
                continue;
            }
            for (prev, axis) in previous.iter_mut().zip(report[22..28].chunks_exact(2)) {
                let value = i16::from_le_bytes([axis[0], axis[1]]) as f64;
                if count > 0 {
                    sum += (value - *prev).powi(2);
                }
                *prev = value;
            }
            count += 1;
        }
        ensure!(count > 1, "no controller input");
        println!(
            "{name}: {count} reports, acceleration delta RMS {:.1}",
            (sum / (count - 1) as f64).sqrt()
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires a wired DualSense, briefly vibrates the controller"]
    fn windows_wired_haptics() -> Result<()> {
        let mut device = Device::open()?;
        for (id, len) in [(5, 41), (9, 20), (32, 64)] {
            let b = device.feature(id, len)?;
            ensure!(
                b.len() == len && b[0] == id && b[1..].iter().any(|v| *v != 0),
                "empty feature {id}"
            );
        }
        measure(&mut device, "rest", 300, None)?;
        for side in 0..2 {
            let mut report = [0; 48];
            report[0] = 2;
            report[1] = if side == 0 { 3 } else { 2 };
            report[39] = if side == 0 { 0 } else { 4 };
            report[4 - side] = 90;
            device.output(&report)?;
            measure(
                &mut device,
                if side == 0 { "legacy" } else { "enhanced" },
                240,
                None,
            )?;
            report[4 - side] = 0;
            device.output(&report)?;
            measure(&mut device, "settle", 360, None)?;
            measure(
                &mut device,
                if side == 0 { "PCM left" } else { "PCM right" },
                320,
                Some(2 + side),
            )?;
            measure(&mut device, "drain", 160, None)?;
            device.idle();
        }
        Ok(())
    }

    #[test]
    #[ignore = "opens only the wired DualSense microphone for a local frame count"]
    fn windows_wired_microphone() -> Result<()> {
        let (_, id) = find()?;
        let mut audio = Audio::open(id)?;
        let mut block = [0; 768];
        assert!(!audio.read(&mut block)?);
        audio.record(true)?;
        let start = Instant::now();
        let mut frames = 0;
        while start.elapsed() < Duration::from_millis(300) {
            if audio.read(&mut block)? {
                frames += 192;
            } else {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        audio.record(false)?;
        assert!(!audio.read(&mut block)?);
        println!("Captured and discarded {frames} stereo frames");
        ensure!(frames > 0, "No microphone frames");
        Ok(())
    }
}
