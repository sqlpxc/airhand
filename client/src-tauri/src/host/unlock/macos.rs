use std::thread;
use std::time::{Duration, Instant};

use objc2_core_foundation::{CFBoolean, CFDictionary, CFRetained, CFString, CFType};
use objc2_core_graphics::{
    CGDisplayIsAsleep, CGEvent, CGEventFlags, CGEventSource, CGEventSourceStateID,
    CGEventTapLocation, CGSessionCopyCurrentDictionary,
};
use zeroize::Zeroizing;

use crate::host::input::INJECTED;
use crate::host::{macos, power};

use super::UnlockResult;

/// Apple `<CoreGraphics/CGSession.h>` 中 `kCGSessionOnConsoleKey` 宏展开后的实际字符串带两个 S。
const ON_CONSOLE: &str = "kCGSSessionOnConsoleKey";
const SCREEN_IS_LOCKED: &str = "CGSSessionScreenIsLocked";

const KEY_RETURN: u16 = 0x24;
const KEY_DELETE: u16 = 0x33;
const KEY_SHIFT_L: u16 = 0x38;
const KEY_RIGHT: u16 = 0x7C;
const FLAG_COMMAND: u64 = 0x0010_0000;
const FLAG_NUMERIC_PAD: u64 = 0x0020_0000;
const FLAG_SECONDARY_FN: u64 = 0x0080_0000;

const POLL: Duration = Duration::from_millis(100);
const WAKE_WAIT: Duration = Duration::from_secs(2);
const SETTLE: Duration = Duration::from_millis(250);
const CHAR_GAP: Duration = Duration::from_millis(10);
const SUBMIT_WAIT: Duration = Duration::from_secs(5);

pub(super) fn supported() -> bool {
    macos::input_allowed() && session_locked().is_some()
}

pub(super) fn locked() -> Option<bool> {
    supported().then(session_locked).flatten()
}

/// 只有在当前控制台图形会话里时才返回锁屏状态；快速用户切换切到别的用户时返回 `None`。
fn session_locked() -> Option<bool> {
    let session = CGSessionCopyCurrentDictionary()?;
    let session: CFRetained<CFDictionary<CFString, CFType>> =
        unsafe { CFRetained::cast_unchecked(session) };
    lock_state(&session)
}

fn lock_state(session: &CFDictionary<CFString, CFType>) -> Option<bool> {
    let on_console = session
        .get(&CFString::from_static_str(ON_CONSOLE))
        .and_then(|v| v.downcast_ref::<CFBoolean>().map(CFBoolean::as_bool));
    if on_console != Some(true) {
        return None;
    }
    let locked = session
        .get(&CFString::from_static_str(SCREEN_IS_LOCKED))
        .and_then(|v| v.downcast_ref::<CFBoolean>().map(CFBoolean::as_bool))
        .unwrap_or(false);
    Some(locked)
}

pub(super) fn attempt(password: &str, cancelled: &dyn Fn() -> bool) -> UnlockResult {
    if cancelled() || !supported() {
        return UnlockResult::ManualRequired;
    }
    if password.is_empty() || password.chars().any(char::is_control) {
        return UnlockResult::Failed;
    }
    match session_locked() {
        Some(false) => return UnlockResult::NotLocked,
        None => return UnlockResult::ManualRequired,
        Some(true) => {}
    }
    let Some(source) = event_source() else {
        return UnlockResult::ManualRequired;
    };

    power::wake_display();
    wait_for_display(cancelled);
    if !sleep_while_locked(SETTLE, cancelled) {
        return state_after_interrupt(cancelled);
    }

    // 轻点 Shift 唤醒屏幕保护，不向密码框输入字符，也不会像 Esc 那样熄屏。
    if !post_key(&source, KEY_SHIFT_L, 0, cancelled) {
        return state_after_interrupt(cancelled);
    }
    if !sleep_while_locked(SETTLE, cancelled) {
        return state_after_interrupt(cancelled);
    }

    // 清除密码框里可能残留的字符。
    if !clear_field(&source, cancelled) {
        return state_after_interrupt(cancelled);
    }
    if !sleep_while_locked(Duration::from_millis(50), cancelled) {
        return state_after_interrupt(cancelled);
    }

    // 逐字符发送 Unicode 字符串，不受输入法、键盘布局和 Caps Lock 影响；每发一个字符前重新确认仍处于锁屏。
    let mut buf = Zeroizing::new([0u16; 2]);
    for ch in password.chars() {
        let units = ch.encode_utf16(&mut *buf);
        if !post_unicode(&source, units, cancelled) {
            if !cancelled() && session_locked() == Some(true) {
                let _ = clear_field(&source, cancelled);
            }
            return UnlockResult::ManualRequired;
        }
        if !sleep_while_locked(CHAR_GAP, cancelled) {
            return UnlockResult::ManualRequired;
        }
    }

    if !sleep_while_locked(Duration::from_millis(50), cancelled)
        || !post_key(&source, KEY_RETURN, 0, cancelled)
    {
        if !cancelled() && session_locked() == Some(true) {
            let _ = clear_field(&source, cancelled);
        }
        return UnlockResult::ManualRequired;
    }

    let deadline = Instant::now() + SUBMIT_WAIT;
    while !cancelled() && Instant::now() < deadline {
        if session_locked() == Some(false) {
            return UnlockResult::Unlocked;
        }
        thread::sleep(POLL);
    }
    if !cancelled() && session_locked() == Some(true) {
        let _ = clear_field(&source, cancelled);
    }
    if cancelled() {
        UnlockResult::ManualRequired
    } else if session_locked() == Some(false) {
        UnlockResult::Unlocked
    } else {
        UnlockResult::Failed
    }
}

fn event_source() -> Option<CFRetained<CGEventSource>> {
    let source = CGEventSource::new(CGEventSourceStateID::CombinedSessionState)?;
    CGEventSource::set_local_events_suppression_interval(Some(&source), 0.0);
    CGEventSource::set_user_data(Some(&source), INJECTED);
    Some(source)
}

fn wait_for_display(cancelled: &dyn Fn() -> bool) {
    let deadline = Instant::now() + WAKE_WAIT;
    while !cancelled() && Instant::now() < deadline && session_locked() == Some(true) {
        let ids = macos::online_display_ids();
        if ids.is_empty() || ids.into_iter().any(|id| !CGDisplayIsAsleep(id)) {
            return;
        }
        thread::sleep(POLL);
    }
}

fn sleep_while_locked(duration: Duration, cancelled: &dyn Fn() -> bool) -> bool {
    let deadline = Instant::now() + duration;
    loop {
        if cancelled() || session_locked() != Some(true) {
            return false;
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return true;
        };
        thread::sleep(remaining.min(POLL));
    }
}

fn state_after_interrupt(cancelled: &dyn Fn() -> bool) -> UnlockResult {
    if !cancelled() && session_locked() == Some(false) {
        UnlockResult::NotLocked
    } else {
        UnlockResult::ManualRequired
    }
}

fn clear_field(source: &CGEventSource, cancelled: &dyn Fn() -> bool) -> bool {
    // ⌘→ + ⌘⌫ 在所有键盘布局下都把光标移到行尾并清空整行，不依赖字母键的物理键位。
    post_key(
        source,
        KEY_RIGHT,
        FLAG_COMMAND | FLAG_NUMERIC_PAD | FLAG_SECONDARY_FN,
        cancelled,
    ) && post_key(source, KEY_DELETE, FLAG_COMMAND, cancelled)
}

fn post_key(
    source: &CGEventSource,
    keycode: u16,
    flags: u64,
    cancelled: &dyn Fn() -> bool,
) -> bool {
    if cancelled() || session_locked() != Some(true) {
        return false;
    }
    for down in [true, false] {
        let Some(ev) = CGEvent::new_keyboard_event(Some(source), keycode, down) else {
            return false;
        };
        CGEvent::set_flags(Some(&ev), CGEventFlags(flags));
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&ev));
    }
    true
}

fn post_unicode(source: &CGEventSource, units: &[u16], cancelled: &dyn Fn() -> bool) -> bool {
    if cancelled() || session_locked() != Some(true) {
        return false;
    }
    for down in [true, false] {
        let Some(ev) = CGEvent::new_keyboard_event(Some(source), 0, down) else {
            return false;
        };
        unsafe {
            CGEvent::keyboard_set_unicode_string(Some(&ev), units.len() as _, units.as_ptr());
        }
        CGEvent::set_flags(Some(&ev), CGEventFlags(0));
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&ev));
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_state_requires_console_session() {
        let on_console = CFString::from_static_str(ON_CONSOLE);
        let locked = CFString::from_static_str(SCREEN_IS_LOCKED);
        let yes: &CFType = CFBoolean::new(true);
        let no: &CFType = CFBoolean::new(false);

        let d1 = CFDictionary::from_slices(&[&*on_console, &*locked], &[yes, yes]);
        assert_eq!(lock_state(&d1), Some(true));

        let d2 = CFDictionary::from_slices(&[&*on_console, &*locked], &[yes, no]);
        assert_eq!(lock_state(&d2), Some(false));

        let d3 = CFDictionary::from_slices(&[&*on_console, &*locked], &[no, yes]);
        assert_eq!(lock_state(&d3), None);

        let d4 = CFDictionary::from_slices(&[&*on_console], &[yes]);
        assert_eq!(lock_state(&d4), Some(false));

        let d5 = CFDictionary::from_slices(&[&*locked], &[yes]);
        assert_eq!(lock_state(&d5), None);
    }

    #[test]
    fn live_session_dictionary_reads_console_state() {
        if CGSessionCopyCurrentDictionary().is_some() {
            let state = session_locked();
            println!(
                "live session_locked={state:?}, input_allowed={}, supported={}",
                macos::input_allowed(),
                supported()
            );
            assert!(
                state.is_some(),
                "expected kCGSSessionOnConsoleKey to match live GUI session"
            );
        }
    }
}
