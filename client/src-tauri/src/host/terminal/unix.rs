//! macOS / Linux 的伪终端：`openpty` 开一对，shell 在新的会话里（`setsid`），从终端那一头（slave）读写，
//! 以伪终端为控制终端（`TIOCSCTTY`）。shell 是登录 shell（argv[0] 前面加 `-`，和 login(1)、终端程序一样）：
//! `~/.zprofile`、`~/.bash_profile` 这些都读，`PATH` 和平时打开终端时一样（Homebrew、nvm……）。
//!
//! 读输出的一端用 `poll` 等着、隔一会儿看一眼结束了没有：结束终端时读线程马上读到结尾、放开伪终端（后台还拿着终端的程序
//! 收到挂断），不会一直卡在 `read` 里。

use std::ffi::{CStr, OsString};
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use airhand_link::host::{Pty, PtyControl, SpawnError};
use airhand_proto::terminal::TermSize;
use tracing::info;

/// 结束终端时先挂断，这么久还没退出就强制结束
const KILL_WAIT: Duration = Duration::from_secs(2);
/// 读输出时多久看一眼终端结束了没有
const POLL_MS: i32 = 250;

fn winsize(size: TermSize) -> libc::winsize {
    let size = size.sanitized();
    libc::winsize {
        ws_row: size.rows,
        ws_col: size.cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

fn cloexec(fd: RawFd) -> std::io::Result<()> {
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// 登录的用户的 shell 和主目录（passwd 里的；没有就看环境变量）
fn user_shell() -> (PathBuf, Option<PathBuf>) {
    let mut shell = None;
    let mut home = None;
    unsafe {
        let mut pw: libc::passwd = std::mem::zeroed();
        let mut out: *mut libc::passwd = std::ptr::null_mut();
        let mut buf = vec![0 as libc::c_char; 16 * 1024];
        if libc::getpwuid_r(
            libc::getuid(),
            &mut pw,
            buf.as_mut_ptr(),
            buf.len(),
            &mut out,
        ) == 0
            && !out.is_null()
        {
            let s = |p: *const libc::c_char| {
                (!p.is_null())
                    .then(|| OsString::from_vec(CStr::from_ptr(p).to_bytes().to_vec()))
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
            };
            shell = s(pw.pw_shell);
            home = s(pw.pw_dir);
        }
    }
    let shell = shell
        .or_else(|| std::env::var_os("SHELL").map(PathBuf::from))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("/bin/sh"));
    (shell, home.or_else(dirs::home_dir))
}

/// 伪终端的读端（见模块说明）：结束了（`closed`）就读到结尾
struct Reader {
    fd: File,
    closed: Arc<AtomicBool>,
}

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if self.closed.load(Ordering::Relaxed) {
                return Ok(0);
            }
            let mut p = libc::pollfd {
                fd: self.fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let n = unsafe { libc::poll(&mut p, 1, POLL_MS) };
            if n < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if n == 0 {
                continue;
            }
            return match self.fd.read(buf) {
                // Linux：终端那一头都关了（程序都退出了）时读到 EIO：就是结尾
                Err(e) if e.raw_os_error() == Some(libc::EIO) => Ok(0),
                r => r,
            };
        }
    }
}

struct Control {
    master: OwnedFd,
    pid: libc::pid_t,
    /// shell 退出了（等到了）：之后不再给这个进程号发信号（可能已经给了别的进程）
    exited: Arc<AtomicBool>,
    /// 结束了：读端读到结尾
    closed: Arc<AtomicBool>,
}

/// 给 shell 的进程组（`pid`）和终端现在的前台进程组发信号
fn signal(master: RawFd, pid: libc::pid_t, sig: libc::c_int) {
    unsafe {
        let fg = libc::tcgetpgrp(master);
        if fg > 0 && fg != pid {
            libc::kill(-fg, sig);
        }
        libc::kill(-pid, sig);
    }
}

impl PtyControl for Control {
    fn resize(&self, size: TermSize) -> std::io::Result<()> {
        let ws = winsize(size);
        // 终端的前台进程组随之收到 SIGWINCH
        if unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &ws) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    fn wait(&self) -> Option<i32> {
        let mut status = 0;
        let r = loop {
            let r = unsafe { libc::waitpid(self.pid, &mut status, 0) };
            if r < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break r;
        };
        self.exited.store(true, Ordering::SeqCst);
        (r == self.pid && libc::WIFEXITED(status)).then(|| libc::WEXITSTATUS(status))
    }

    fn kill(&self) {
        self.closed.store(true, Ordering::SeqCst);
        if self.exited.load(Ordering::SeqCst) {
            return;
        }
        signal(self.master.as_raw_fd(), self.pid, libc::SIGHUP);
        // 不理挂断的：过一会儿强制结束
        let (pid, master, exited) = (self.pid, self.master.try_clone().ok(), self.exited.clone());
        let _ = std::thread::Builder::new()
            .name("terminal-kill".into())
            .spawn(move || {
                std::thread::sleep(KILL_WAIT);
                if let Some(m) = master
                    && !exited.load(Ordering::SeqCst)
                {
                    signal(m.as_raw_fd(), pid, libc::SIGKILL);
                }
            });
    }
}

/// 开一个伪终端，跑登录的用户的 shell（`configured`：config.toml 的 `terminal_shell`，一个 shell 的路径）
pub fn spawn(size: TermSize, configured: Option<&str>) -> Result<Pty, SpawnError> {
    spawn_shell(size, configured).map_err(SpawnError::failed)
}

fn spawn_shell(size: TermSize, configured: Option<&str>) -> std::io::Result<Pty> {
    let (user_shell, home) = user_shell();
    let shell = configured
        .map(|s| PathBuf::from(s.trim()))
        .unwrap_or(user_shell);
    let (mut master, mut slave): (libc::c_int, libc::c_int) = (-1, -1);
    let mut ws = winsize(size);
    if unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut ws,
        )
    } < 0
    {
        return Err(std::io::Error::last_os_error());
    }
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    // shell 不要拿着本进程这一头（也不要多拿一份终端那一头）
    cloexec(master.as_raw_fd())?;
    cloexec(slave.as_raw_fd())?;

    let name = shell
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "sh".into());
    let mut cmd = Command::new(&shell);
    // 登录 shell：argv[0] 前面加 `-`
    cmd.arg0(format!("-{name}"))
        .env("TERM", super::TERM)
        .env("COLORTERM", "truecolor")
        .env("TERM_PROGRAM", "Airhand")
        .stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave));
    // 本进程的环境里可能没有语言设置（macOS 从启动台、登录项启动的程序没有 LANG）：命令行程序按 UTF-8 输出
    let has_locale = ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty()));
    if !has_locale {
        cmd.env(
            "LANG",
            if cfg!(target_os = "macos") {
                "en_US.UTF-8"
            } else {
                "C.UTF-8"
            },
        );
    }
    if let Some(home) = &home {
        cmd.current_dir(home);
        cmd.env("HOME", home);
    }
    unsafe {
        cmd.pre_exec(|| {
            // 新的会话，伪终端是它的控制终端（标准输入已经是终端那一头）
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.spawn()?;
    // 终端那一头只留在 shell 里（Command 拿着的几份随它放开）
    drop(cmd);
    let pid = child.id() as libc::pid_t;
    // 进程由 Control::wait 等（waitpid），Child 不用了
    drop(child);
    info!(pid, shell = %shell.display(), "started a shell in a pseudo terminal");
    let closed = Arc::new(AtomicBool::new(false));
    let reader = Reader {
        fd: File::from(master.try_clone()?),
        closed: closed.clone(),
    };
    let writer = File::from(master.try_clone()?);
    Ok(Pty {
        reader: Box::new(reader),
        writer: Box::new(writer),
        control: Arc::new(Control {
            master,
            pid,
            exited: Arc::new(AtomicBool::new(false)),
            closed,
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// 真的开一个 sh：输入一条命令，输出里有它的结果；改得了大小；退出码对得上，之后读得到结尾
    #[test]
    fn runs_a_shell() {
        let pty = spawn(TermSize { cols: 80, rows: 25 }, Some("/bin/sh")).unwrap();
        let Pty {
            mut reader,
            mut writer,
            control,
        } = pty;
        let out = std::thread::spawn(move || {
            let mut all = Vec::new();
            let mut buf = [0u8; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                all.extend_from_slice(&buf[..n]);
            }
            String::from_utf8_lossy(&all).into_owned()
        });
        control
            .resize(TermSize {
                cols: 100,
                rows: 30,
            })
            .unwrap();
        writer
            .write_all(b"echo airhand-$TERM-$(stty size | tr ' ' x)\nexit 7\n")
            .unwrap();
        assert_eq!(control.wait(), Some(7));
        let text = out.join().unwrap();
        assert!(text.contains("airhand-xterm-256color-30x100"), "{text}");
        control.kill();
    }

    /// 结束终端：shell 收到挂断退出，读端读到结尾
    #[test]
    fn kill_hangs_up() {
        let pty = spawn(TermSize::default(), Some("/bin/sh")).unwrap();
        let Pty {
            mut reader,
            writer: _w,
            control,
        } = pty;
        control.kill();
        assert_eq!(control.wait(), None);
        let mut buf = [0u8; 64];
        while reader.read(&mut buf).unwrap() != 0 {}
    }
}
