//! Linux `/dev/uinput` 虚拟键鼠回退后端。
//!
//! 当 Wayland 合成器既不提供 `zwlr_virtual_pointer_manager_v1` / `zwp_virtual_keyboard_manager_v1`，
//! 桌面门户也不提供 `org.freedesktop.portal.RemoteDesktop`（例如仅装了 `ScreenCast` 门户且用户开放了 `/dev/uinput` 权限）时，
//! 通过内核 uinput 创建虚拟键鼠注入输入。
//!
//! libinput 对同时声明 `REL_X/Y` 与 `ABS_X/Y` 的单一设备可能忽略绝对坐标，因此把"键盘 + 相对鼠标"与"绝对定位指针"
//! 分成两个虚拟设备，确保两种移动在所有基于 libinput 的合成器上都能生效。

use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::os::fd::AsRawFd;

use airhand_proto::session::{DisplayInfo, MouseButton};
use anyhow::{Context, Result, bail};

const UINPUT_MAX_NAME_SIZE: usize = 80;
const ABS_CNT: usize = 64;
const ABS_EXTENT: i32 = 65_535;

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const EV_ABS: u16 = 0x03;

const SYN_REPORT: u16 = 0;
const REL_X: u16 = 0x00;
const REL_Y: u16 = 0x01;
const REL_HWHEEL: u16 = 0x06;
const REL_WHEEL: u16 = 0x08;
const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;

const BUS_USB: u16 = 0x03;
const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;
const BTN_SIDE: u16 = 0x113;
const BTN_EXTRA: u16 = 0x114;

const UI_DEV_CREATE: libc::c_ulong = 0x5501;
const UI_DEV_DESTROY: libc::c_ulong = 0x5502;
const UI_SET_EVBIT: libc::c_ulong = 0x4004_5564;
const UI_SET_KEYBIT: libc::c_ulong = 0x4004_5565;
const UI_SET_RELBIT: libc::c_ulong = 0x4004_5566;
const UI_SET_ABSBIT: libc::c_ulong = 0x4004_5567;

#[repr(C)]
#[derive(Clone, Copy)]
struct InputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

#[repr(C)]
struct UinputUserDev {
    name: [u8; UINPUT_MAX_NAME_SIZE],
    id: InputId,
    ff_effects_max: u32,
    absmax: [i32; ABS_CNT],
    absmin: [i32; ABS_CNT],
    absfuzz: [i32; ABS_CNT],
    absflat: [i32; ABS_CNT],
}

#[repr(C)]
struct KernelInputEvent {
    tv_sec: libc::time_t,
    tv_usec: libc::suseconds_t,
    type_: u16,
    code: u16,
    value: i32,
}

fn ioctl_int(f: &File, req: libc::c_ulong, val: libc::c_int) -> Result<()> {
    // musl 的 `libc::ioctl` 第二个参数是 `c_int`，glibc 是 `c_ulong`：按目标环境自动转换
    #[allow(clippy::useless_conversion)]
    let r = unsafe { libc::ioctl(f.as_raw_fd(), req as _, val) };
    if r < 0 {
        bail!("uinput ioctl {req:#x}: {}", std::io::Error::last_os_error());
    }
    Ok(())
}

fn ioctl_none(f: &File, req: libc::c_ulong) -> Result<()> {
    #[allow(clippy::useless_conversion)]
    let r = unsafe { libc::ioctl(f.as_raw_fd(), req as _) };
    if r < 0 {
        bail!("uinput ioctl {req:#x}: {}", std::io::Error::last_os_error());
    }
    Ok(())
}

fn make_dev_header(label: &[u8]) -> UinputUserDev {
    let mut name = [0u8; UINPUT_MAX_NAME_SIZE];
    let n = label.len().min(UINPUT_MAX_NAME_SIZE - 1);
    name[..n].copy_from_slice(&label[..n]);
    UinputUserDev {
        name,
        id: InputId {
            bustype: BUS_USB,
            vendor: 0x1209,
            product: 0xa170,
            version: 1,
        },
        ff_effects_max: 0,
        absmax: [0; ABS_CNT],
        absmin: [0; ABS_CNT],
        absfuzz: [0; ABS_CNT],
        absflat: [0; ABS_CNT],
    }
}

fn write_struct<T>(f: &mut File, val: &T) -> Result<()> {
    let bytes =
        unsafe { std::slice::from_raw_parts((val as *const T).cast::<u8>(), size_of::<T>()) };
    f.write_all(bytes)?;
    Ok(())
}

fn emit(f: &mut File, type_: u16, code: u16, value: i32) -> Result<()> {
    let ev = KernelInputEvent {
        tv_sec: 0,
        tv_usec: 0,
        type_,
        code,
        value,
    };
    write_struct(f, &ev)
}

pub fn available() -> bool {
    OpenOptions::new().write(true).open("/dev/uinput").is_ok()
}

pub struct UinputInjector {
    rel_kb: File,
    abs_ptr: File,
}

impl UinputInjector {
    pub fn open() -> Result<Self> {
        let mut rel_kb = OpenOptions::new()
            .write(true)
            .open("/dev/uinput")
            .context("open /dev/uinput")?;
        ioctl_int(&rel_kb, UI_SET_EVBIT, EV_KEY as _)?;
        ioctl_int(&rel_kb, UI_SET_EVBIT, EV_REL as _)?;
        for code in 1..=248 {
            ioctl_int(&rel_kb, UI_SET_KEYBIT, code)?;
        }
        for btn in [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE, BTN_SIDE, BTN_EXTRA] {
            ioctl_int(&rel_kb, UI_SET_KEYBIT, btn as _)?;
        }
        for rel in [REL_X, REL_Y, REL_WHEEL, REL_HWHEEL] {
            ioctl_int(&rel_kb, UI_SET_RELBIT, rel as _)?;
        }
        let dev = make_dev_header(b"Airhand Virtual Input");
        write_struct(&mut rel_kb, &dev)?;
        ioctl_none(&rel_kb, UI_DEV_CREATE)?;

        let mut abs_ptr = match OpenOptions::new().write(true).open("/dev/uinput") {
            Ok(f) => f,
            Err(e) => {
                let _ = ioctl_none(&rel_kb, UI_DEV_DESTROY);
                return Err(e).context("open /dev/uinput for absolute pointer");
            }
        };
        let setup_abs = (|| -> Result<()> {
            ioctl_int(&abs_ptr, UI_SET_EVBIT, EV_KEY as _)?;
            ioctl_int(&abs_ptr, UI_SET_EVBIT, EV_ABS as _)?;
            ioctl_int(&abs_ptr, UI_SET_KEYBIT, BTN_LEFT as _)?;
            ioctl_int(&abs_ptr, UI_SET_ABSBIT, ABS_X as _)?;
            ioctl_int(&abs_ptr, UI_SET_ABSBIT, ABS_Y as _)?;
            let mut abs_dev = make_dev_header(b"Airhand Virtual Pointer");
            abs_dev.absmax[ABS_X as usize] = ABS_EXTENT;
            abs_dev.absmax[ABS_Y as usize] = ABS_EXTENT;
            write_struct(&mut abs_ptr, &abs_dev)?;
            ioctl_none(&abs_ptr, UI_DEV_CREATE)?;
            Ok(())
        })();
        if let Err(e) = setup_abs {
            let _ = ioctl_none(&rel_kb, UI_DEV_DESTROY);
            return Err(e);
        }

        Ok(Self { rel_kb, abs_ptr })
    }

    /// 归一化坐标换算到整个 Wayland 桌面的逻辑外接矩形 `[0..65535]`
    pub fn move_abs(
        &mut self,
        display: &DisplayInfo,
        desktop_bounds: Option<(i32, i32, u32, u32)>,
        (disp_lx, disp_ly, disp_lw, disp_lh): (i32, i32, u32, u32),
        x: f32,
        y: f32,
    ) -> Result<()> {
        let nx = x.clamp(0.0, 1.0) as f64;
        let ny = y.clamp(0.0, 1.0) as f64;
        let (min_x, min_y, total_w, total_h) = desktop_bounds.unwrap_or((
            display.x.min(0),
            display.y.min(0),
            (display.x.max(0) as u32 + disp_lw).max(1),
            (display.y.max(0) as u32 + disp_lh).max(1),
        ));
        let gx = (disp_lx - min_x) as f64 + nx * disp_lw.max(1) as f64;
        let gy = (disp_ly - min_y) as f64 + ny * disp_lh.max(1) as f64;
        let ax = ((gx / total_w.max(1) as f64) * ABS_EXTENT as f64)
            .round()
            .clamp(0.0, ABS_EXTENT as f64) as i32;
        let ay = ((gy / total_h.max(1) as f64) * ABS_EXTENT as f64)
            .round()
            .clamp(0.0, ABS_EXTENT as f64) as i32;
        emit(&mut self.abs_ptr, EV_ABS, ABS_X, ax)?;
        emit(&mut self.abs_ptr, EV_ABS, ABS_Y, ay)?;
        emit(&mut self.abs_ptr, EV_SYN, SYN_REPORT, 0)
    }

    pub fn move_rel(&mut self, dx: i32, dy: i32) -> Result<()> {
        emit(&mut self.rel_kb, EV_REL, REL_X, dx)?;
        emit(&mut self.rel_kb, EV_REL, REL_Y, dy)?;
        emit(&mut self.rel_kb, EV_SYN, SYN_REPORT, 0)
    }

    pub fn button(&mut self, button: MouseButton, down: bool) -> Result<()> {
        let code = match button {
            MouseButton::Left => BTN_LEFT,
            MouseButton::Right => BTN_RIGHT,
            MouseButton::Middle => BTN_MIDDLE,
            MouseButton::Back => BTN_SIDE,
            MouseButton::Forward => BTN_EXTRA,
            MouseButton::Unknown(_) => return Ok(()),
        };
        emit(&mut self.rel_kb, EV_KEY, code, i32::from(down))?;
        emit(&mut self.rel_kb, EV_SYN, SYN_REPORT, 0)
    }

    pub fn scroll_steps(&mut self, horizontal_steps: i32, vertical_steps: i32) -> Result<()> {
        if vertical_steps != 0 {
            emit(&mut self.rel_kb, EV_REL, REL_WHEEL, vertical_steps)?;
        }
        if horizontal_steps != 0 {
            emit(&mut self.rel_kb, EV_REL, REL_HWHEEL, horizontal_steps)?;
        }
        if vertical_steps != 0 || horizontal_steps != 0 {
            emit(&mut self.rel_kb, EV_SYN, SYN_REPORT, 0)?;
        }
        Ok(())
    }

    pub fn key(&mut self, evdev_code: u16, down: bool) -> Result<()> {
        emit(&mut self.rel_kb, EV_KEY, evdev_code, i32::from(down))?;
        emit(&mut self.rel_kb, EV_SYN, SYN_REPORT, 0)
    }
}

impl Drop for UinputInjector {
    fn drop(&mut self) {
        let _ = ioctl_none(&self.abs_ptr, UI_DEV_DESTROY);
        let _ = ioctl_none(&self.rel_kb, UI_DEV_DESTROY);
    }
}
