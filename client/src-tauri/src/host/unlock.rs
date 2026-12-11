use airhand_proto::session::{UnlockPassword, UnlockResult};
use tokio::sync::oneshot;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(windows)]
use windows as platform;

/// 是否支持自动解锁，以及当前是否有可解锁的用户会话。
pub(super) fn state() -> Option<bool> {
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    if platform::supported() {
        return Some(platform::locked() == Some(true));
    }
    None
}

/// 在阻塞线程池中检测自动解锁支持与锁屏状态，避免在会话事件循环上阻塞。
pub(super) fn probe() -> oneshot::Receiver<Option<bool>> {
    let (tx, rx) = oneshot::channel();
    tokio::task::spawn_blocking(move || {
        let _ = tx.send(state());
    });
    rx
}

/// 会话结束时关闭结果通道，线程会停止尚未提交的解锁操作。
pub(super) fn attempt(password: UnlockPassword) -> oneshot::Receiver<UnlockResult> {
    let (tx, rx) = oneshot::channel();
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    {
        use std::sync::Mutex;
        use std::time::{Duration, Instant};

        static LAST: Mutex<Option<Instant>> = Mutex::new(None);
        // 系统认证和锁屏界面的访问在专用线程上执行。
        let _ = std::thread::Builder::new()
            .name("auto-unlock".into())
            .spawn(move || {
                let result = match LAST.try_lock() {
                    Ok(mut last)
                        if last.is_none_or(|at| at.elapsed() >= Duration::from_secs(10)) =>
                    {
                        let result = platform::attempt(password.expose(), &|| tx.is_closed());
                        if result != UnlockResult::NotLocked {
                            *last = Some(Instant::now());
                        }
                        result
                    }
                    _ => UnlockResult::ManualRequired,
                };
                let _ = tx.send(result);
            });
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        drop(password);
        let _ = tx.send(UnlockResult::ManualRequired);
    }
    rx
}
