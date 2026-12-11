use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use tracing::info;
use windows::Win32::Foundation::{CloseHandle, HWND};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::RemoteDesktop::{
    ProcessIdToSessionId, WTS_SESSIONSTATE_LOCK, WTS_SESSIONSTATE_UNLOCK, WTSActive, WTSFreeMemory,
    WTSINFOEXW, WTSQuerySessionInformationW, WTSSessionInfoEx,
};
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::{
    CUIAutomation8, IUIAutomation2, IUIAutomationElement, IUIAutomationValuePattern,
    TreeScope_Descendants, UIA_EditControlTypeId, UIA_IsPasswordPropertyId, UIA_ValuePatternId,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP,
    KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC, MapVirtualKeyW, SendInput, VIRTUAL_KEY,
    VK_BACK, VK_END, VK_HOME, VK_RETURN, VK_SHIFT, VK_SPACE,
};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
use windows::core::{BSTR, PWSTR};
use zeroize::Zeroizing;

use crate::host::desktop::{self, WinlogonDesktop};
use crate::host::input::INJECTED;

use super::UnlockResult;

const POLL: Duration = Duration::from_millis(100);
const FIELD_WAIT: Duration = Duration::from_secs(4);
const REVEAL_RETRY: Duration = Duration::from_millis(750);
const MAX_REVEAL_ATTEMPTS: usize = 2;
const FOCUS_WAIT: Duration = Duration::from_millis(300);
const CHAR_GAP: Duration = Duration::from_millis(15);
const AUTO_SUBMIT_WAIT: Duration = Duration::from_millis(400);
const SUBMIT_WAIT: Duration = Duration::from_secs(5);

pub(super) fn supported() -> bool {
    crate::winsvc::is_agent()
}

pub(super) fn locked() -> Option<bool> {
    let locked = supported()
        .then(current_session)
        .flatten()
        .and_then(session_locked);
    info!(
        ?locked,
        "auto-unlock: checked whether the session is locked"
    );
    locked
}

fn current_session() -> Option<u32> {
    let mut session = 0;
    unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session).ok()? };
    (session != 0).then_some(session)
}

fn session_locked(session: u32) -> Option<bool> {
    let mut data = PWSTR::null();
    let mut size = 0;
    unsafe {
        WTSQuerySessionInformationW(None, session, WTSSessionInfoEx, &mut data, &mut size).ok()?;
        let info = if !data.is_null() && size as usize >= size_of::<WTSINFOEXW>() {
            Some(data.0.cast::<WTSINFOEXW>().read_unaligned())
        } else {
            None
        };
        WTSFreeMemory(data.0.cast());
        let info = info?;
        if info.Level != 1 {
            return None;
        }
        let info = info.Data.WTSInfoExLevel1;
        if info.SessionId != session || info.SessionState != WTSActive || info.UserName[0] == 0 {
            return None;
        }
        match info.SessionFlags as u32 {
            WTS_SESSIONSTATE_LOCK => Some(true),
            WTS_SESSIONSTATE_UNLOCK => Some(false),
            _ => None,
        }
    }
}

pub(super) fn attempt(password: &str, cancelled: &dyn Fn() -> bool) -> UnlockResult {
    info!("auto-unlock: starting Windows unlock attempt");
    if cancelled() || !supported() {
        return UnlockResult::ManualRequired;
    }
    if password.is_empty() || password.chars().any(char::is_control) {
        return UnlockResult::Failed;
    }
    let Some(session) = current_session() else {
        return UnlockResult::ManualRequired;
    };
    match session_locked(session) {
        Some(false) => return UnlockResult::NotLocked,
        None => {
            info!("auto-unlock: could not confirm the session is locked");
            return UnlockResult::ManualRequired;
        }
        Some(true) => {}
    }
    let Some(_com) = Com::init() else {
        info!("auto-unlock: could not initialize COM");
        return UnlockResult::ManualRequired;
    };
    let automation = match unsafe {
        CoCreateInstance::<_, IUIAutomation2>(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
    } {
        Ok(automation) => automation,
        Err(error) => {
            info!(code = ?error.code(), "auto-unlock: could not start UI Automation");
            return UnlockResult::ManualRequired;
        }
    };
    if unsafe {
        automation.SetConnectionTimeout(250).is_err()
            || automation.SetTransactionTimeout(250).is_err()
    } {
        info!("auto-unlock: could not set UI Automation timeouts");
        return UnlockResult::ManualRequired;
    }

    let deadline = Instant::now() + FIELD_WAIT;
    let mut next_reveal = Instant::now();
    let mut reveal_attempts = 0;
    let mut wake_attempts = 0;
    let mut found_field = false;
    let mut desktop_guard: Option<WinlogonDesktop> = None;
    while !cancelled() && Instant::now() < deadline && session_locked(session) == Some(true) {
        if desktop::input_is_winlogon() == Some(false) {
            // 输入桌面不在 Winlogon：线程可能还绑在上面，丢掉附着让它跟回输入桌面。
            desktop_guard = None;
        }
        if desktop::input_is_winlogon() == Some(true) {
            // 桌面可能刚从锁屏封面切过来：附着一次，后续循环复用。
            if desktop_guard.is_none()
                && let Some(guard) = WinlogonDesktop::attach()
            {
                desktop_guard = Some(guard);
            }
            if desktop_guard.is_some() {
                if let Some(field) = credential_field(&automation, session, cancelled) {
                    found_field = true;
                    if still_focused(&automation, &field, session) {
                        info!("auto-unlock: found the focused credential field");
                        let result = submit(&automation, &field, session, password, cancelled);
                        info!(?result, "auto-unlock: finished credential entry");
                        return result;
                    }
                } else if reveal_attempts < MAX_REVEAL_ATTEMPTS
                    && Instant::now() >= next_reveal
                    && !cancelled()
                {
                    // Windows 接收空格后可能仍显示锁屏封面，等待凭据框出现，再决定是否重试。
                    reveal_lock_screen(session);
                    reveal_attempts += 1;
                    next_reveal = Instant::now() + REVEAL_RETRY;
                }
            }
        } else if desktop::input_is_default() == Some(true)
            && wake_attempts < MAX_REVEAL_ATTEMPTS
            && Instant::now() >= next_reveal
            && !cancelled()
        {
            // Windows 11 26340 上锁屏封面渲染在 Default 桌面：在 Default 上发空格，让系统切到登录界面。
            if session_locked(session) == Some(true) {
                wake_lock_screen();
                wake_attempts += 1;
            }
            next_reveal = Instant::now() + REVEAL_RETRY;
        }
        thread::sleep(POLL);
    }
    let locked = session_locked(session);
    info!(
        ?locked,
        found_field,
        reveal_attempts,
        cancelled = cancelled(),
        input_is_winlogon = ?desktop::input_is_winlogon(),
        "auto-unlock: ended while waiting for a focused credential field"
    );
    if locked == Some(false) {
        UnlockResult::NotLocked
    } else {
        UnlockResult::ManualRequired
    }
}

struct Com;

impl Com {
    fn init() -> Option<Self> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok().ok()? };
        Some(Self)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

fn at_lock_screen(session: u32) -> bool {
    session_locked(session) == Some(true) && desktop::input_is_winlogon() == Some(true)
}

fn foreground_logon_ui(session: u32) -> Option<(HWND, i32)> {
    let hwnd = unsafe { GetForegroundWindow() };
    let mut pid = 0;
    if hwnd.is_invalid() || unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) } == 0 {
        return None;
    }
    let mut foreground_session = 0;
    unsafe { ProcessIdToSessionId(pid, &mut foreground_session).ok()? };
    if foreground_session != session {
        return None;
    }

    let mut system = [0u16; 260];
    let size = unsafe { GetSystemDirectoryW(Some(&mut system)) } as usize;
    if size == 0 || size >= system.len() {
        return None;
    }
    let exe = PathBuf::from(std::ffi::OsString::from_wide(&system[..size])).join("LogonUI.exe");
    let mut image = [0u16; 260];
    let mut size = image.len() as u32;
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()? };
    let result = unsafe {
        let result = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_FORMAT(0),
            PWSTR(image.as_mut_ptr()),
            &mut size,
        );
        let _ = CloseHandle(process);
        result
    };
    result.ok()?;
    let image = String::from_utf16(&image[..size as usize]).ok()?;
    image
        .eq_ignore_ascii_case(exe.to_str()?)
        .then_some((hwnd, pid as i32))
}

fn is_credential_field(field: &IUIAutomationElement, pid: i32) -> windows::core::Result<bool> {
    unsafe {
        // Winlogon 安全桌面中 LogonUI.exe 的可见、可用受保护编辑框即当前激活的密码或 Windows Hello PIN 输入框。
        Ok(field.CurrentProcessId()? == pid
            && field.CurrentControlType()? == UIA_EditControlTypeId
            && field.CurrentIsPassword()?.as_bool()
            && field.CurrentIsEnabled()?.as_bool()
            && !field.CurrentIsOffscreen()?.as_bool())
    }
}

fn credential_field(
    automation: &IUIAutomation2,
    session: u32,
    cancelled: &dyn Fn() -> bool,
) -> Option<IUIAutomationElement> {
    let (hwnd, pid) = foreground_logon_ui(session)?;
    unsafe {
        if let Ok(focused) = automation.GetFocusedElement()
            && is_credential_field(&focused, pid).unwrap_or(false)
        {
            return Some(focused);
        }
        let root = automation.ElementFromHandle(hwnd).ok()?;
        let condition = automation
            .CreatePropertyCondition(UIA_IsPasswordPropertyId, &VARIANT::from(true))
            .ok()?;
        let fields = root.FindAll(TreeScope_Descendants, &condition).ok()?;
        for i in 0..fields.Length().ok()?.min(16) {
            if let Ok(field) = fields.GetElement(i)
                && is_credential_field(&field, pid).unwrap_or(false)
                && field.SetFocus().is_ok()
            {
                let deadline = Instant::now() + FOCUS_WAIT;
                while !cancelled() && Instant::now() < deadline {
                    if still_focused(automation, &field, session) {
                        return Some(field);
                    }
                    thread::sleep(Duration::from_millis(25));
                }
            }
        }
    }
    None
}

fn still_focused(automation: &IUIAutomation2, field: &IUIAutomationElement, session: u32) -> bool {
    let Some((_, pid)) = foreground_logon_ui(session) else {
        return false;
    };
    unsafe {
        is_credential_field(field, pid).unwrap_or(false)
            && automation
                .GetFocusedElement()
                .and_then(|focused| automation.CompareElements(field, &focused))
                .is_ok_and(|same| same.as_bool())
            && at_lock_screen(session)
    }
}

fn clear_field(automation: &IUIAutomation2, field: &IUIAutomationElement, session: u32) -> bool {
    if !still_focused(automation, field, session) {
        return false;
    }
    if let Ok(value) =
        (unsafe { field.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) })
        && unsafe { value.SetValue(&BSTR::new()) }.is_ok()
    {
        return true;
    }
    // 某些 XAML 凭据框（如 Windows Hello PIN）不暴露 ValuePattern，用与键盘布局无关的 End + Shift+Home + Backspace 清空。
    tap_at_lock_screen(session, VK_END)
        && tap_shifted_at_lock_screen(session, VK_HOME)
        && tap_at_lock_screen(session, VK_BACK)
}

fn submit(
    automation: &IUIAutomation2,
    field: &IUIAutomationElement,
    session: u32,
    password: &str,
    cancelled: &dyn Fn() -> bool,
) -> UnlockResult {
    if cancelled() {
        return UnlockResult::ManualRequired;
    }
    if !clear_field(automation, field, session) {
        return UnlockResult::ManualRequired;
    }
    thread::sleep(Duration::from_millis(30));

    // 通过 SendInput(KEYEVENTF_UNICODE) 逐字符输入到已验证聚焦的 LogonUI 凭据框：
    // 同时兼容 Windows 密码和 Windows Hello PIN（包括自动提交与非 ASCII 字符），且不受键盘布局、Caps Lock、输入法影响。
    let mut buf = Zeroizing::new([0u16; 2]);
    for ch in password.chars() {
        if cancelled() || !still_focused(automation, field, session) {
            if !cancelled() && still_focused(automation, field, session) {
                let _ = clear_field(automation, field, session);
            }
            return if !cancelled() && session_locked(session) == Some(false) {
                UnlockResult::NotLocked
            } else {
                UnlockResult::ManualRequired
            };
        }
        let units = ch.encode_utf16(&mut *buf);
        if !send_unicode_at_lock_screen(session, units) {
            if !cancelled() && still_focused(automation, field, session) {
                let _ = clear_field(automation, field, session);
            }
            return UnlockResult::ManualRequired;
        }
        thread::sleep(CHAR_GAP);
    }

    // Windows Hello PIN 输完最后一位会自动提交（输入框随即失焦或直接解锁），先短暂观察，避免多余的 Enter。
    let auto_deadline = Instant::now() + AUTO_SUBMIT_WAIT;
    let mut auto_submitted = false;
    while !cancelled() && Instant::now() < auto_deadline {
        if session_locked(session) == Some(false) {
            return UnlockResult::Unlocked;
        }
        if !still_focused(automation, field, session) {
            auto_submitted = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }

    if !auto_submitted {
        if cancelled() {
            if still_focused(automation, field, session) {
                let _ = clear_field(automation, field, session);
            }
            return UnlockResult::ManualRequired;
        }
        if still_focused(automation, field, session) && !tap_at_lock_screen(session, VK_RETURN) {
            let _ = clear_field(automation, field, session);
            return UnlockResult::ManualRequired;
        }
    }

    let deadline = Instant::now() + SUBMIT_WAIT;
    while !cancelled() && Instant::now() < deadline {
        if session_locked(session) == Some(false) {
            return UnlockResult::Unlocked;
        }
        thread::sleep(POLL);
    }
    if !cancelled() && still_focused(automation, field, session) {
        let _ = clear_field(automation, field, session);
    }
    if cancelled() {
        UnlockResult::ManualRequired
    } else if session_locked(session) == Some(false) {
        UnlockResult::Unlocked
    } else {
        UnlockResult::Failed
    }
}

fn key_input(vk: VIRTUAL_KEY, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                dwExtraInfo: INJECTED,
                ..Default::default()
            },
        },
    }
}

fn tap_at_lock_screen(session: u32, key: VIRTUAL_KEY) -> bool {
    let input = [
        key_input(key, 0, KEYBD_EVENT_FLAGS(0)),
        key_input(key, 0, KEYEVENTF_KEYUP),
    ];
    at_lock_screen(session) && unsafe { SendInput(&input, size_of::<INPUT>() as i32) == 2 }
}

fn reveal_lock_screen(session: u32) {
    let space = unsafe { MapVirtualKeyW(u32::from(VK_SPACE.0), MAPVK_VK_TO_VSC) } as u16;
    let input = [
        key_input(VIRTUAL_KEY(0), space, KEYEVENTF_SCANCODE),
        key_input(VIRTUAL_KEY(0), space, KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP),
    ];
    if space != 0 && at_lock_screen(session) {
        let inserted = unsafe { SendInput(&input, size_of::<INPUT>() as i32) };
        info!(
            inserted,
            "auto-unlock: sent Space to reveal the sign-in screen"
        );
    }
}

fn wake_lock_screen() {
    let space = unsafe { MapVirtualKeyW(u32::from(VK_SPACE.0), MAPVK_VK_TO_VSC) } as u16;
    let input = [
        key_input(VIRTUAL_KEY(0), space, KEYEVENTF_SCANCODE),
        key_input(VIRTUAL_KEY(0), space, KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP),
    ];
    if space != 0 {
        let inserted = unsafe { SendInput(&input, size_of::<INPUT>() as i32) };
        info!(
            inserted,
            "auto-unlock: sent Space to wake the lock screen"
        );
    }
}

fn tap_shifted_at_lock_screen(session: u32, key: VIRTUAL_KEY) -> bool {
    let input = [
        key_input(VK_SHIFT, 0, KEYBD_EVENT_FLAGS(0)),
        key_input(key, 0, KEYBD_EVENT_FLAGS(0)),
        key_input(key, 0, KEYEVENTF_KEYUP),
        key_input(VK_SHIFT, 0, KEYEVENTF_KEYUP),
    ];
    at_lock_screen(session) && unsafe { SendInput(&input, size_of::<INPUT>() as i32) == 4 }
}

fn send_unicode_at_lock_screen(session: u32, units: &[u16]) -> bool {
    let mut inputs = [INPUT::default(); 4];
    let mut count = 0;
    for &unit in units {
        inputs[count] = key_input(VIRTUAL_KEY(0), unit, KEYEVENTF_UNICODE);
        inputs[count + 1] = key_input(VIRTUAL_KEY(0), unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP);
        count += 2;
    }
    let ok = at_lock_screen(session)
        && unsafe { SendInput(&inputs[..count], size_of::<INPUT>() as i32) == count as u32 };
    for input in &mut inputs[..count] {
        unsafe { std::ptr::write_volatile(&mut input.Anonymous.ki.wScan, 0) };
    }
    ok
}
