use std::collections::HashMap;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use gio::{BusType, DBusCallFlags, DBusConnection};
use glib::variant::ToVariant;
use glib::{Variant, VariantDict};
use x11rb::connection::Connection;
use x11rb::protocol::xkb::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{self, ConnectionExt as _, ModMask, ScreenSaver};
use x11rb::protocol::xtest::{self, ConnectionExt as _};

use crate::host::x11::{self, X11};

use super::UnlockResult;

const DBUS_TIMEOUT_MS: i32 = 1_000;
const POLL: Duration = Duration::from_millis(100);
const WAKE_SETTLE: Duration = Duration::from_millis(250);
const REVEAL_SETTLE: Duration = Duration::from_millis(300);
const CHAR_GAP: Duration = Duration::from_millis(10);
const SUBMIT_WAIT: Duration = Duration::from_secs(5);

const XK_BACKSPACE: u32 = 0xff08;
const XK_RETURN: u32 = 0xff0d;
const XK_SHIFT_L: u32 = 0xffe1;
const XK_CONTROL_L: u32 = 0xffe3;
const XK_CAPS_LOCK: u32 = 0xffe5;
const XK_SPACE: u32 = 0x0020;
const XK_A: u32 = 0x0061;

const SCREENSAVERS: [(&str, &str, &str); 5] = [
    (
        "org.gnome.ScreenSaver",
        "/org/gnome/ScreenSaver",
        "org.gnome.ScreenSaver",
    ),
    (
        "org.freedesktop.ScreenSaver",
        "/ScreenSaver",
        "org.freedesktop.ScreenSaver",
    ),
    (
        "org.cinnamon.ScreenSaver",
        "/org/cinnamon/ScreenSaver",
        "org.cinnamon.ScreenSaver",
    ),
    (
        "org.mate.ScreenSaver",
        "/org/mate/ScreenSaver",
        "org.mate.ScreenSaver",
    ),
    (
        "org.xfce.ScreenSaver",
        "/org/xfce/ScreenSaver",
        "org.xfce.ScreenSaver",
    ),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LogindState {
    Unavailable,
    Inactive,
    Unlocked,
    Locked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScreenSaverState {
    Unavailable,
    Inactive,
    Active,
}

pub(super) fn supported() -> bool {
    x11::environment_notice().is_none() && xtest_available() && dbus_locked().is_some()
}

pub(super) fn locked() -> Option<bool> {
    if x11::environment_notice().is_some() || !xtest_available() {
        return None;
    }
    dbus_locked()
}

fn dbus_locked() -> Option<bool> {
    combine_lock_state(logind_state(), screensaver_state())
}

fn xtest_available() -> bool {
    X11::connect().is_ok_and(|x| x.has_extension(xtest::X11_EXTENSION_NAME))
}

fn combine_lock_state(logind: LogindState, screensaver: ScreenSaverState) -> Option<bool> {
    match logind {
        LogindState::Inactive => None,
        LogindState::Locked => Some(true),
        LogindState::Unlocked => match screensaver {
            ScreenSaverState::Active => Some(true),
            ScreenSaverState::Inactive | ScreenSaverState::Unavailable => Some(false),
        },
        LogindState::Unavailable => match screensaver {
            ScreenSaverState::Active => Some(true),
            ScreenSaverState::Inactive => Some(false),
            ScreenSaverState::Unavailable => None,
        },
    }
}

fn logind_state() -> LogindState {
    let Ok(bus) = gio::bus_get_sync(BusType::System, None::<&gio::Cancellable>) else {
        return LogindState::Unavailable;
    };
    let Some(path) = logind_session_path(&bus) else {
        return LogindState::Unavailable;
    };
    let Ok(reply) = bus.call_sync(
        Some("org.freedesktop.login1"),
        &path,
        "org.freedesktop.DBus.Properties",
        "GetAll",
        Some(&("org.freedesktop.login1.Session",).to_variant()),
        None,
        DBusCallFlags::NO_AUTO_START,
        DBUS_TIMEOUT_MS,
        None::<&gio::Cancellable>,
    ) else {
        return LogindState::Unavailable;
    };
    if reply.n_children() == 0 {
        return LogindState::Unavailable;
    }
    let props = VariantDict::new(Some(&reply.child_value(0)));
    if props.lookup::<bool>("Active").ok().flatten() == Some(false) {
        return LogindState::Inactive;
    }
    match props.lookup::<bool>("LockedHint").ok().flatten() {
        Some(true) => LogindState::Locked,
        Some(false) => LogindState::Unlocked,
        None => LogindState::Unavailable,
    }
}

fn logind_session_path(bus: &DBusConnection) -> Option<String> {
    if let Ok(reply) = bus.call_sync(
        Some("org.freedesktop.login1"),
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
        "GetSessionByPID",
        Some(&(std::process::id(),).to_variant()),
        None,
        DBusCallFlags::NO_AUTO_START,
        DBUS_TIMEOUT_MS,
        None::<&gio::Cancellable>,
    ) && let Some(path) = first_object_path(&reply)
    {
        return Some(path);
    }

    if let Ok(id) = std::env::var("XDG_SESSION_ID")
        && !id.is_empty()
        && let Ok(reply) = bus.call_sync(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
            "GetSession",
            Some(&(id,).to_variant()),
            None,
            DBusCallFlags::NO_AUTO_START,
            DBUS_TIMEOUT_MS,
            None::<&gio::Cancellable>,
        )
        && let Some(path) = first_object_path(&reply)
    {
        return Some(path);
    }

    // systemd --user 服务可能不在图形会话 cgroup 内，回退查当前用户的主图形会话 Display。
    let reply = bus
        .call_sync(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1/user/self",
            "org.freedesktop.DBus.Properties",
            "Get",
            Some(&("org.freedesktop.login1.User", "Display").to_variant()),
            None,
            DBusCallFlags::NO_AUTO_START,
            DBUS_TIMEOUT_MS,
            None::<&gio::Cancellable>,
        )
        .ok()?;
    if reply.n_children() == 0 {
        return None;
    }
    let inner = reply.child_value(0).as_variant()?;
    if inner.n_children() < 2 {
        return None;
    }
    let child = inner.child_value(1);
    let path = child.str()?;
    valid_object_path(path)
}

fn first_object_path(reply: &Variant) -> Option<String> {
    if reply.n_children() == 0 {
        return None;
    }
    let child = reply.child_value(0);
    let path = child.str()?;
    valid_object_path(path)
}

fn valid_object_path(path: &str) -> Option<String> {
    (!path.is_empty() && path != "/").then(|| path.to_owned())
}

fn screensaver_state() -> ScreenSaverState {
    let Ok(bus) = gio::bus_get_sync(BusType::Session, None::<&gio::Cancellable>) else {
        return ScreenSaverState::Unavailable;
    };
    let mut saw_inactive = false;
    for (service, path, iface) in SCREENSAVERS {
        let Ok(reply) = bus.call_sync(
            Some(service),
            path,
            iface,
            "GetActive",
            None,
            None,
            DBusCallFlags::NO_AUTO_START,
            DBUS_TIMEOUT_MS,
            None::<&gio::Cancellable>,
        ) else {
            continue;
        };
        if reply.n_children() == 0 {
            continue;
        }
        match reply.child_value(0).get::<bool>() {
            Some(true) => return ScreenSaverState::Active,
            Some(false) => saw_inactive = true,
            None => {}
        }
    }
    if saw_inactive {
        ScreenSaverState::Inactive
    } else {
        ScreenSaverState::Unavailable
    }
}

pub(super) fn attempt(password: &str, cancelled: &dyn Fn() -> bool) -> UnlockResult {
    if cancelled() || x11::environment_notice().is_some() {
        return UnlockResult::ManualRequired;
    }
    if password.is_empty() || password.chars().any(|c| keysym(c).is_none()) {
        return UnlockResult::Failed;
    }
    match locked() {
        Some(false) => return UnlockResult::NotLocked,
        None => return UnlockResult::ManualRequired,
        Some(true) => {}
    }

    let Ok(mut typer) = X11Typer::open() else {
        return UnlockResult::ManualRequired;
    };

    // 先唤醒熄屏或无密码屏保，不输入字符；若已解锁则直接返回 NotLocked。
    if typer.wake().is_err() || !sleep_while_locked(WAKE_SETTLE, cancelled) {
        return state_after_interrupt(cancelled);
    }

    // 空格用于抬起 GNOME 锁屏帷幕或呼出屏保输入框，随后立刻用 Ctrl+A + BackSpace 清空。
    if !tap_special_while_locked(&typer, XK_SPACE, cancelled)
        || !sleep_while_locked(REVEAL_SETTLE, cancelled)
        || !clear_field(&typer, cancelled)
        || !sleep_while_locked(Duration::from_millis(50), cancelled)
    {
        return state_after_interrupt(cancelled);
    }

    let submitted = typer.type_password_and_submit(password, cancelled);
    // 立刻释放临时绑定的键码并恢复 Caps Lock，不等后续 5 秒的解锁轮询。
    drop(typer);

    if !submitted {
        if !cancelled() && dbus_locked() == Some(true) {
            if let Ok(clearer) = X11Typer::open() {
                let _ = clear_field(&clearer, cancelled);
            }
        }
        return UnlockResult::ManualRequired;
    }

    let deadline = Instant::now() + SUBMIT_WAIT;
    while !cancelled() && Instant::now() < deadline {
        if dbus_locked() == Some(false) {
            return UnlockResult::Unlocked;
        }
        thread::sleep(POLL);
    }
    if !cancelled() && dbus_locked() == Some(true) {
        if let Ok(clearer) = X11Typer::open() {
            let _ = clear_field(&clearer, cancelled);
        }
    }
    if cancelled() {
        UnlockResult::ManualRequired
    } else if dbus_locked() == Some(false) {
        UnlockResult::Unlocked
    } else {
        UnlockResult::Failed
    }
}

fn sleep_while_locked(duration: Duration, cancelled: &dyn Fn() -> bool) -> bool {
    let deadline = Instant::now() + duration;
    loop {
        if cancelled() || dbus_locked() != Some(true) {
            return false;
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return true;
        };
        thread::sleep(remaining.min(POLL));
    }
}

fn state_after_interrupt(cancelled: &dyn Fn() -> bool) -> UnlockResult {
    if !cancelled() && dbus_locked() == Some(false) {
        UnlockResult::NotLocked
    } else {
        UnlockResult::ManualRequired
    }
}

fn tap_special_while_locked(typer: &X11Typer, ks: u32, cancelled: &dyn Fn() -> bool) -> bool {
    if cancelled() || dbus_locked() != Some(true) {
        return false;
    }
    typer.tap_special(ks).is_ok()
}

fn clear_field(typer: &X11Typer, cancelled: &dyn Fn() -> bool) -> bool {
    if cancelled() || dbus_locked() != Some(true) {
        return false;
    }
    typer.clear_field().is_ok()
}

/// 字符 → X11 keysym（与 `input::x11` 保持一致，不接受控制字符）。
fn keysym(c: char) -> Option<u32> {
    if c.is_control() {
        return None;
    }
    Some(match c as u32 {
        0x20..=0x7e | 0xa0..=0xff => c as u32,
        code => 0x0100_0000 | code,
    })
}

struct X11Typer {
    x: X11,
    xkb: bool,
    special: HashMap<u32, u8>,
    existing: HashMap<u32, (u8, bool)>,
    spare: Vec<u8>,
    bound: Option<u8>,
    caps_toggled: Option<u8>,
}

impl X11Typer {
    fn open() -> Result<Self> {
        let x = X11::connect()?;
        if !x.has_extension(xtest::X11_EXTENSION_NAME) {
            bail!("the X server doesn't support the XTEST extension");
        }
        x.conn.xtest_get_version(2, 2)?.reply().context("XTEST")?;
        let xkb = x.has_extension(xkb::X11_EXTENSION_NAME)
            && x.conn
                .xkb_use_extension(1, 0)?
                .reply()
                .is_ok_and(|r| r.supported);

        let (min, max) = (x.conn.setup().min_keycode, x.conn.setup().max_keycode);
        let map = x.conn.get_keyboard_mapping(min, max - min + 1)?.reply()?;
        let per = map.keysyms_per_keycode as usize;
        let sym = |kc: u8, col: usize| {
            if col < per {
                map.keysyms[(kc - min) as usize * per + col]
            } else {
                0
            }
        };

        let mut special = HashMap::new();
        for kc in min..=max {
            let ks = sym(kc, 0);
            if matches!(
                ks,
                XK_SHIFT_L
                    | XK_CONTROL_L
                    | XK_CAPS_LOCK
                    | XK_RETURN
                    | XK_BACKSPACE
                    | XK_SPACE
                    | XK_A
            ) {
                special.entry(ks).or_insert(kc);
            }
        }

        let group = if xkb {
            x.conn
                .xkb_get_state(xkb::ID::USE_CORE_KBD.into())?
                .reply()
                .map(|s| u8::from(s.group))
                .unwrap_or(0)
        } else {
            0
        };

        let mut existing = HashMap::new();
        if group == 0 {
            for col in [0, 1] {
                for kc in min..=max {
                    let ks = sym(kc, col);
                    if ks != 0 {
                        existing.entry(ks).or_insert((kc, col == 1));
                    }
                }
            }
        }

        let spare: Vec<u8> = (min..=max)
            .filter(|&kc| (0..per).all(|c| sym(kc, c) == 0))
            .collect();

        Ok(Self {
            x,
            xkb,
            special,
            existing,
            spare,
            bound: None,
            caps_toggled: None,
        })
    }

    fn key(&self, kc: u8, down: bool) -> Result<()> {
        self.x.conn.xtest_fake_input(
            if down {
                xproto::KEY_PRESS_EVENT
            } else {
                xproto::KEY_RELEASE_EVENT
            },
            kc,
            x11rb::CURRENT_TIME,
            self.x.root(),
            0,
            0,
            0,
        )?;
        Ok(())
    }

    fn tap(&self, kc: u8, modifier: Option<u8>) -> Result<()> {
        if let Some(m) = modifier {
            self.key(m, true)?;
        }
        self.key(kc, true)?;
        self.key(kc, false)?;
        if let Some(m) = modifier {
            self.key(m, false)?;
        }
        self.x.conn.flush()?;
        Ok(())
    }

    fn tap_special(&self, ks: u32) -> Result<()> {
        let Some(&kc) = self.special.get(&ks) else {
            bail!("missing keysym {ks:#x}");
        };
        self.tap(kc, None)
    }

    fn wake(&self) -> Result<()> {
        self.x.conn.force_screen_saver(ScreenSaver::RESET)?;
        if let Some(&shift) = self.special.get(&XK_SHIFT_L) {
            self.tap(shift, None)?;
        } else {
            self.x.conn.flush()?;
        }
        Ok(())
    }

    fn clear_field(&self) -> Result<()> {
        if let (Some(&ctrl), Some(&a)) = (self.special.get(&XK_CONTROL_L), self.special.get(&XK_A))
        {
            self.tap(a, Some(ctrl))?;
        }
        if let Some(&bs) = self.special.get(&XK_BACKSPACE) {
            self.tap(bs, None)?;
        }
        Ok(())
    }

    fn disable_caps_if_needed(&mut self, password: &str) -> Result<()> {
        if !self.xkb
            || !password
                .chars()
                .any(|c| c.is_lowercase() || c.is_uppercase())
        {
            return Ok(());
        }
        let state = self
            .x
            .conn
            .xkb_get_state(xkb::ID::USE_CORE_KBD.into())?
            .reply()?;
        if state.locked_mods.contains(ModMask::LOCK)
            && let Some(&kc) = self.special.get(&XK_CAPS_LOCK)
        {
            self.tap(kc, None)?;
            self.caps_toggled = Some(kc);
        }
        Ok(())
    }

    fn type_char(&mut self, ch: char) -> Result<()> {
        let ks = keysym(ch).context("unsupported character")?;
        let shift = self.special.get(&XK_SHIFT_L).copied();
        if let Some(&(kc, need_shift)) = self.existing.get(&ks)
            && (!need_shift || shift.is_some())
        {
            return self.tap(kc, if need_shift { shift } else { None });
        }
        let Some(&kc) = self.spare.first() else {
            bail!("no free X11 keycode for unlock character");
        };
        self.x.conn.change_keyboard_mapping(1, kc, 2, &[ks, ks])?;
        self.bound = Some(kc);
        self.x.sync()?;
        thread::sleep(Duration::from_millis(10));
        self.tap(kc, None)?;
        self.x.sync()?;
        Ok(())
    }

    fn type_password_and_submit(&mut self, password: &str, cancelled: &dyn Fn() -> bool) -> bool {
        if self.disable_caps_if_needed(password).is_err() {
            return false;
        }
        for ch in password.chars() {
            if cancelled() || dbus_locked() != Some(true) {
                return false;
            }
            if self.type_char(ch).is_err() {
                return false;
            }
            if !sleep_while_locked(CHAR_GAP, cancelled) {
                return false;
            }
        }
        if !sleep_while_locked(Duration::from_millis(50), cancelled) {
            return false;
        }
        tap_special_while_locked(self, XK_RETURN, cancelled)
    }
}

impl Drop for X11Typer {
    fn drop(&mut self) {
        if let Some(kc) = self.bound.take() {
            let _ = self.x.conn.change_keyboard_mapping(1, kc, 2, &[0, 0]);
        }
        if let Some(kc) = self.caps_toggled.take() {
            let _ = self.tap(kc, None);
        }
        let _ = self.x.sync();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_state_combination_respects_active_vt_and_screensaver() {
        assert_eq!(
            combine_lock_state(LogindState::Inactive, ScreenSaverState::Active),
            None
        );
        assert_eq!(
            combine_lock_state(LogindState::Locked, ScreenSaverState::Unavailable),
            Some(true)
        );
        assert_eq!(
            combine_lock_state(LogindState::Unlocked, ScreenSaverState::Active),
            Some(true)
        );
        assert_eq!(
            combine_lock_state(LogindState::Unlocked, ScreenSaverState::Inactive),
            Some(false)
        );
        assert_eq!(
            combine_lock_state(LogindState::Unavailable, ScreenSaverState::Active),
            Some(true)
        );
        assert_eq!(
            combine_lock_state(LogindState::Unavailable, ScreenSaverState::Inactive),
            Some(false)
        );
        assert_eq!(
            combine_lock_state(LogindState::Unavailable, ScreenSaverState::Unavailable),
            None
        );
    }

    #[test]
    fn keysym_maps_printable_and_rejects_control() {
        assert_eq!(keysym('a'), Some(0x61));
        assert_eq!(keysym('!'), Some(0x21));
        assert_eq!(keysym('é'), Some(0xe9));
        assert_eq!(keysym('密'), Some(0x0100_5bc6));
        assert_eq!(keysym('\n'), None);
        assert_eq!(keysym('\0'), None);
    }
}
