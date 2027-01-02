//! Compiled statically by build.mjs. A single allowlist drives packaging,
//! in-place upgrades and removal. Host data lives outside the payload.

#[path = "../../crates/airhand-paths/src/machine.rs"]
pub mod machine;
mod security;

use machine::HOST_FILES;
use std::fs::{self, File};
use std::io::{self, Error, ErrorKind, Read, Result, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const WORK: &str = ".airhand-transaction";
const UNREGISTERED: &str = ".airhand-unregistered";
const CONFIG: &str = "config.toml";
// Old setup media are obsolete, not the installed devices. ConPTY, unlike
// these files, is an active component and survives in-place upgrades.
const OBSOLETE: [&str; 5] = [
    "vdd/MttVDD.inf",
    "vdd/MttVDD.dll",
    "vdd/mttvdd.cat",
    "vdd/LICENSE.txt",
    "usbip/LICENSE.txt",
];
const CONPTY: [&str; 5] = [
    "conpty/conpty.dll",
    "conpty/x64/OpenConsole.exe",
    "conpty/arm64/OpenConsole.exe",
    "conpty/LICENSE.txt",
    "conpty/version.json",
];
const VDD: u8 = 1;
const USBIP: u8 = 2;
const CONPTY_PACKAGE: u8 = 4;
const DIRS: [&str; 6] = [
    "conpty/x64",
    "conpty/arm64",
    "conpty",
    "vdd",
    "usbip",
    "licenses",
];

fn payload() -> impl DoubleEndedIterator<Item = &'static str> {
    include_str!("payload.txt").lines()
}

fn files() -> impl Iterator<Item = &'static str> {
    payload().chain(["uninstall.exe"])
}

fn remove_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        r => r,
    }
}

fn copy_new(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to.parent().unwrap())?;
    copy_file_new(from, to)
}

fn copy_file_new(from: &Path, to: &Path) -> Result<()> {
    // Inherit the destination directory's security descriptor, NOT that
    // of a file extracted under the account's temporary directory.
    let mut source = File::open(from)?;
    let mut dest = File::create_new(to)?;
    let result = io::copy(&mut source, &mut dest).and_then(|_| dest.sync_all());
    if result.is_err() {
        drop(dest);
        let _ = fs::remove_file(to);
    }
    result
}

struct DataBackup {
    path: PathBuf,
    // Absence is recorded explicitly: a missing backup is never permission
    // to delete data that existed before registration.
    saved: Option<PathBuf>,
}

impl DataBackup {
    fn save(path: PathBuf, backup: PathBuf) -> Result<Self> {
        let saved = if path.try_exists()? {
            copy_new(&path, &backup)?;
            Some(backup)
        } else {
            None
        };
        Ok(Self { path, saved })
    }

    fn unchanged(&self, saved: &Path) -> Result<bool> {
        let mut old = File::open(saved)?;
        let mut live = match File::open(&self.path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
            result => result?,
        };
        if old.metadata()?.len() != live.metadata()?.len() {
            return Ok(false);
        }
        let (mut a, mut b) = ([0; 8192], [0; 8192]);
        loop {
            let n = old.read(&mut a)?;
            if n == 0 {
                return Ok(true);
            }
            live.read_exact(&mut b[..n])?;
            if a[..n] != b[..n] {
                return Ok(false);
            }
        }
    }

    fn restore(&self) -> Result<()> {
        let Some(saved) = &self.saved else {
            return remove_file(&self.path);
        };
        if self.unchanged(saved)? {
            return Ok(());
        }
        // ProgramData/LocalAppData may be on another volume. Publish a
        // complete sibling with the destination ACL, retaining old/ on error.
        let tmp = self
            .path
            .with_file_name(format!(".airhand-restore-{}", std::process::id()));
        copy_file_new(saved, &tmp)?;
        if let Err(error) = fs::rename(&tmp, &self.path) {
            let _ = fs::remove_file(tmp);
            return Err(error);
        }
        Ok(())
    }
}

struct Install {
    root: PathBuf,
    host: PathBuf,
    machine: bool,
}

#[derive(Debug)]
struct NotStarted(String);

impl std::fmt::Display for NotStarted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotStarted {}

fn confirm_retry(message: &str) -> bool {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn MessageBoxW(hwnd: isize, text: *const u16, title: *const u16, flags: u32) -> i32;
    }
    let text: Vec<u16> = format!(
        "{}\n{message}\n\nWindows did not start this process. Have you confirmed that Windows now permits it? Choose Yes to retry once, or No to stop this step.\n\n进程未启动。请先确认 Windows 已允许本次操作。是否重试一次？选择“否”将停止此步骤。",
        STEP.get()
    ).encode_utf16().chain([0]).collect();
    let title: Vec<u16> = "Airhand - Setup".encode_utf16().chain([0]).collect();
    // Yes/No, default No, warning icon, foreground.
    unsafe { MessageBoxW(0, text.as_ptr(), title.as_ptr(), 0x10134) == 6 }
}

fn launch<T>(
    exe: &Path,
    arg: &str,
    interactive: bool,
    mut spawn: impl FnMut() -> Result<T>,
    ask: impl FnOnce(&str) -> bool,
) -> Result<T> {
    let describe = |e: &Error| format!("CreateProcess {} {arg}: {e}", exe.display());
    match spawn() {
        Ok(child) => Ok(child),
        Err(e)
            if interactive
                && matches!(e.raw_os_error(), Some(5 | 32 | 33 | 1260))
                && ask(&describe(&e)) =>
        {
            spawn().map_err(|e| Error::other(NotStarted(describe(&e))))
        }
        Err(e) => Err(Error::other(NotStarted(describe(&e)))),
    }
}

impl Install {
    fn check(&self) -> Result<()> {
        security::check_root(&self.root, self.machine, &self.host)?;
        for dir in DIRS.iter().rev() {
            security::check_entry(&self.root.join(dir), self.machine, true)?;
        }
        for file in files().chain(OBSOLETE).chain(CONPTY).chain([UNREGISTERED]) {
            security::check_entry(&self.root.join(file), self.machine, false)?;
        }
        // Never overwrite the only surviving backup after a power loss.
        if self.root.join(WORK).try_exists()? {
            return Err(Error::other("a previous transaction needs recovery"));
        }
        Ok(())
    }

    // A retained add-on may be the only item left after uninstall. Keep
    // the clean-root check for every other file, including nested DLLs.
    fn retained_only(&self, dir: &Path) -> Result<bool> {
        for item in fs::read_dir(dir)? {
            let item = item?;
            let path = item.path();
            let name = path.strip_prefix(&self.root).unwrap();
            if item.file_type()?.is_dir() {
                if !["conpty", "conpty/x64", "conpty/arm64"]
                    .iter()
                    .any(|d| name == Path::new(d))
                    || !self.retained_only(&path)?
                {
                    return Ok(false);
                }
            } else if !CONPTY.iter().any(|f| name == Path::new(f)) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn check_host(&self, create: bool) -> Result<bool> {
        machine::prepare_host(&self.host, self.machine, create)
    }

    fn removal_scope(&self) -> &'static str {
        if self.machine {
            "Airhand unregistered v1 AllUsers"
        } else {
            "Airhand unregistered v1 CurrentUser"
        }
    }

    fn keeps_host(&self, file: &Path) -> Result<bool> {
        let mut value = String::new();
        File::open(file)?.take(128).read_to_string(&mut value)?;
        let scope = self.removal_scope();
        if value == format!("{scope} delete") {
            return Ok(false);
        }
        if value == format!("{scope} keep") {
            return Ok(true);
        }
        Err(Error::other("invalid uninstall checkpoint"))
    }

    fn restore_data(&self, backups: &[DataBackup]) -> Result<()> {
        self.check_host(self.machine || backups.iter().any(|b| b.saved.is_some()))?;
        let mut result = Ok(());
        for backup in backups {
            // Also restore the other files if one is locked.
            result = result.and(backup.restore());
        }
        result
    }

    fn run(root: &Path, arg: &str, interactive: bool) -> Result<()> {
        if !matches!(
            arg,
            "--check-host"
                | "--check-host-user"
                | "--install"
                | "--install-user"
                | "--stop"
                | "--uninstall"
                | "--uninstall-vdd"
                | "--uninstall-usbip"
                | "--uninstall-conpty"
        ) {
            return Err(Error::other("unexpected installation step"));
        }
        let exe = root.join("airhand.exe");
        let mut command = Command::new(&exe);
        command
            .arg(arg)
            .current_dir(root)
            .creation_flags(0x08000000)
            .stderr(std::process::Stdio::piped());
        let child = launch(
            &exe,
            arg,
            interactive && STEP.get() != "Rollback",
            || command.spawn(),
            confirm_retry,
        )?;
        // Waiting and interpreting the result must never re-enter launch.
        let output = child
            .wait_with_output()
            .map_err(|e| Error::other(format!("Wait for {arg}: {e}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let reason = stderr
                .lines()
                .rev()
                .find(|line| line.contains(" failed:"))
                .or_else(|| stderr.lines().last())
                .unwrap_or("");
            let hint = if matches!(arg, "--check-host" | "--check-host-user") {
                " Check config.toml syntax, required fields and read access."
            } else {
                ""
            };
            return Err(Error::other(format!(
                "{arg} ({}): {reason}{hint}",
                output.status
            )));
        }
        Ok(())
    }

    fn install(
        &self,
        source: &Path,
        upgrade: bool,
        mut run: impl FnMut(&Path, &str) -> Result<()>,
    ) -> Result<()> {
        let root = &self.root;
        if root.join(UNREGISTERED).try_exists()? {
            return Err(Error::other(
                "finish the pending uninstall before installing",
            ));
        }
        if !upgrade && root.try_exists()? && !self.retained_only(root)? {
            return Err(Error::other(
                "choose an empty folder for a new installation",
            ));
        }
        fs::create_dir_all(root)?;
        security::check_entry(root, self.machine, true)?;
        let work = root.join(WORK);
        fs::create_dir(&work)?;
        let stage = work.join("new");
        let old = work.join("old");
        let (preflight, register) = if self.machine {
            ("--check-host", "--install")
        } else {
            ("--check-host-user", "--install-user")
        };
        let mut moved = Vec::new();
        let mut backups = Vec::new();
        let mut stopped = false;
        let mut registering = false;
        let attempt = (|| {
            STEP.set("Stage payload");
            // Prepare the complete payload on the destination volume first.
            // Extraction errors or lack of space must not interrupt the host.
            for name in files() {
                let new = stage.join(name);
                copy_new(&source.join(name), &new)?;
                security::check_entry(&new, self.machine, false)?;
            }
            // The staged app reads only this scope's host configuration.
            // Check it before --stop, then revalidate during registration.
            STEP.set("Validate host configuration");
            if self.check_host(self.machine)? && self.host.join(CONFIG).try_exists()? {
                security::check_entry(&stage, self.machine, true)?;
                run(&stage, preflight)?;
            }
            if upgrade && root.join("airhand.exe").try_exists()? {
                STEP.set("Stop previous version");
                run(root, "--stop")?;
                stopped = true;
            }
            STEP.set("Back up host data");
            // Registration may create or change host files. Save the final
            // state after --stop, never the surrounding application data.
            self.check_host(self.machine)?;
            for name in HOST_FILES {
                backups.push(DataBackup::save(
                    self.host.join(name),
                    old.join("host").join(name),
                )?);
            }
            STEP.set("Replace application files");
            for name in files() {
                let dest = root.join(name);
                let backup = old.join(name);
                fs::create_dir_all(dest.parent().unwrap())?;
                let existed = dest.try_exists()?;
                if existed {
                    fs::create_dir_all(backup.parent().unwrap())?;
                    fs::rename(&dest, &backup)?;
                }
                moved.push((name, existed));
                fs::rename(stage.join(name), dest)?;
            }
            for name in OBSOLETE {
                if root.join(name).try_exists()? {
                    let backup = old.join(name);
                    fs::create_dir_all(backup.parent().unwrap())?;
                    fs::rename(root.join(name), backup)?;
                    moved.push((name, true));
                }
            }
            STEP.set("Register host");
            registering = true;
            run(root, register)
        })();
        if let Err(error) = attempt {
            let failed_step = STEP.replace("Rollback");
            eprintln!("Install failed: {error}. Rolling back…");
            let started = !error.get_ref().is_some_and(|e| e.is::<NotStarted>());
            let restored = if registering && started {
                let _ = run(root, if upgrade { "--stop" } else { "--uninstall" });
                self.restore_data(&backups)
            } else {
                Ok(())
            };
            // Never clean WORK if restoring a file fails (e.g. antivirus
            // holds a DLL open). Its old/ directory is then the recovery copy.
            for (name, existed) in moved.into_iter().rev() {
                if existed {
                    fs::rename(old.join(name), root.join(name))?;
                } else {
                    remove_file(&root.join(name))?;
                }
            }
            restored?;
            if stopped {
                run(root, register)?;
            }
            fs::remove_dir_all(&work)?;
            if !upgrade {
                self.remove_empty_directories();
            }
            STEP.set(failed_step);
            return Err(error);
        }
        // Registration succeeded: never report a successful install as a
        // failed swap just because a backup is temporarily locked.
        if let Err(error) = fs::remove_dir_all(&work) {
            eprintln!("Could not remove backup {}: {error}", work.display());
        }
        self.remove_empty_directories();
        Ok(())
    }

    fn remove_empty_directories(&self) {
        for dir in DIRS {
            let _ = fs::remove_dir(self.root.join(dir));
        }
    }

    fn remove(
        &self,
        keep_data: bool,
        components: u8,
        mut run: impl FnMut(&str) -> Result<()>,
    ) -> Result<()> {
        // A missing exe alone is never proof that registration was removed.
        // Checkpoints are subject to the same root, ACL and reparse checks
        // as the payload. Never consume an unrelated or wrong-scope file.
        let stamp = self.root.join(UNREGISTERED);
        let scope = self.removal_scope();
        let pending = stamp.try_exists()?;
        // A retry cannot turn a previous keep decision into a deletion.
        let keep_data = if pending {
            let retained = self.keeps_host(&stamp)?;
            if !retained && keep_data {
                return Err(Error::other(
                    "finish the pending removal before reinstalling",
                ));
            }
            retained
        } else {
            keep_data
        };
        if !keep_data {
            self.check_host(false)?;
        }
        let exe = self.root.join("airhand.exe");
        if !pending || exe.try_exists()? {
            run("--uninstall")?;
            if !pending {
                if components & VDD != 0 && self.machine {
                    run("--uninstall-vdd")?;
                }
                if components & USBIP != 0 {
                    run("--uninstall-usbip")?;
                }
                if components & CONPTY_PACKAGE != 0 {
                    run("--uninstall-conpty")?;
                }
                let decision = if keep_data { "keep" } else { "delete" };
                let mut file = File::create_new(&stamp)?;
                if let Err(e) = file
                    .write_all(format!("{scope} {decision}").as_bytes())
                    .and_then(|_| file.sync_all())
                {
                    drop(file);
                    let _ = fs::remove_file(&stamp);
                    return Err(e);
                }
            }
            // If this fails the full runtime is still present. Once it
            // succeeds, retries need only finish deleting allowlisted files.
            remove_file(&exe)?;
        }
        for name in payload().filter(|name| *name != "airhand.exe") {
            remove_file(&self.root.join(name))?;
        }
        if !keep_data && self.check_host(false)? {
            for name in HOST_FILES {
                remove_file(&self.host.join(name))?;
            }
        }
        self.remove_empty_directories();
        remove_file(&stamp)
    }
}

thread_local! {
    static STEP: std::cell::Cell<&'static str> = const { std::cell::Cell::new("Validate installation") };
}

fn report(error: &Error) -> Result<()> {
    let hint = match error.raw_os_error() {
        Some(32 | 33) => "File in use. Close applications using Airhand files.",
        Some(5 | 1260 | 225) => "Check Windows Security and access permissions with IT.",
        _ => "",
    };
    let message = format!("{}: {error} {hint}", STEP.get()).replace(['\r', '\n'], " ");
    let path = std::env::current_exe()?.with_file_name("transaction-error.txt");
    let mut file = File::create_new(path)?;
    file.write_all(
        &message
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>(),
    )
}

fn main() {
    if let Err(error) = execute() {
        let _ = report(&error);
        std::process::exit(1);
    }
}

fn execute() -> Result<()> {
    let mut args: Vec<_> = std::env::args_os().skip(1).collect();
    let interactive = args.last().is_some_and(|arg| arg == "--interactive");
    if interactive {
        args.pop();
    }
    if !matches!(args.len(), 4 | 5) || (args[1] != "AllUsers" && args[1] != "CurrentUser") {
        return Err(Error::other("invalid installer arguments"));
    }
    let machine = args[1] == "AllUsers";
    let install = Install {
        root: args[2].clone().into(),
        host: if machine {
            machine::host_dir()?
        } else {
            machine::local_app_data()?.join("Airhand").join("host")
        },
        machine,
    };
    install.check()?;
    match args[0].to_str() {
        Some("install") if args.len() == 4 => {
            let upgrade = match args[3].to_str() {
                Some("fresh") => false,
                Some("upgrade") => true,
                _ => return Err(Error::other("unknown installation mode")),
            };
            let source = std::env::current_exe()?.with_file_name("payload");
            let mut stopped = false;
            let result = install.install(&source, upgrade, |root, arg| {
                Install::run(root, arg, interactive)?;
                stopped |= arg == "--stop";
                Ok(())
            });
            // Only reopen the previous tray when rollback *completed*.
            // Other failures include invalid or untrusted installation paths.
            if stopped
                && result.is_err()
                && !install.root.join(WORK).try_exists()?
                && install.root.join("airhand.exe").try_exists()?
            {
                if let Err(error) = &result {
                    let _ = report(error);
                }
                std::process::exit(2);
            }
            result
        }
        Some("remove") if args.len() == 5 => {
            let components = args[4]
                .to_str()
                .and_then(|s| s.parse::<u8>().ok())
                .filter(|mask| mask & !(VDD | USBIP | CONPTY_PACKAGE) == 0)
                .ok_or_else(|| Error::other("invalid component selection"))?;
            let keep = match args[3].to_str() {
                Some("keep") => true,
                Some("uninstall") => false,
                Some("resume")
                    if components == 0 && install.root.join(UNREGISTERED).try_exists()? =>
                {
                    false
                }
                _ => return Err(Error::other("unknown or expired removal choice")),
            };
            STEP.set("Uninstall");
            install.remove(keep, components, |arg| {
                Install::run(&install.root, arg, interactive)
            })
        }
        _ => Err(Error::other("unknown installer operation")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Each case uses a unique, private fixture and a fake CLI. Never start
    // the app, access an installation or register anything in these tests.
    fn fixture(id: &str, test: impl FnOnce(&Install, &Path)) {
        let parent = std::env::current_dir()
            .unwrap()
            .join(format!(".test-{id}-{}", std::process::id()));
        fs::create_dir(&parent).unwrap();
        let source = parent.join("payload");
        for name in files() {
            let dest = source.join(name);
            fs::create_dir_all(dest.parent().unwrap()).unwrap();
            fs::write(dest, b"new").unwrap();
        }
        let root = parent.join("app");
        fs::create_dir(&root).unwrap();
        for name in ["airhand.exe", "uninstall.exe", "unrelated.txt"] {
            fs::write(root.join(name), b"old").unwrap();
        }
        test(
            &Install {
                root,
                host: parent.join("Airhand").join("host"),
                machine: false,
            },
            &source,
        );
        fs::remove_dir_all(parent).unwrap();
    }

    const PROFILE: &[u8] = b"autostart = false\n";

    #[test]
    fn registration_retry_does_not_replay_transaction() {
        fixture("retry-register", |app, source| {
            let mut calls = Vec::new();
            let mut attempts = 0;
            let mut prompts = 0;
            app.install(source, true, |dir, arg| {
                calls.push(arg.to_owned());
                if arg == "--install-user" {
                    launch(
                        &dir.join("airhand.exe"),
                        arg,
                        true,
                        || {
                            attempts += 1;
                            if attempts == 1 {
                                Err(Error::from_raw_os_error(5))
                            } else {
                                Ok(())
                            }
                        },
                        |_| {
                            prompts += 1;
                            true
                        },
                    )?;
                }
                Ok(())
            })
            .unwrap();
            assert_eq!(calls, ["--stop", "--install-user"]);
            assert_eq!((attempts, prompts), (2, 1));
            assert!(!app.root.join(WORK).exists());
        });
    }

    #[test]
    fn cancelled_or_denied_registration_restores_old_host() {
        for consent in [false, true] {
            fixture("cancel-register", |app, source| {
                save_host(app);
                let mut attempts = 0;
                let mut calls = Vec::new();
                let result = app.install(source, true, |dir, arg| {
                    calls.push(arg.to_owned());
                    if arg == "--install-user" && fs::read(dir.join("airhand.exe"))? == b"new" {
                        return launch(
                            &dir.join("airhand.exe"),
                            arg,
                            true,
                            || {
                                attempts += 1;
                                Err(Error::from_raw_os_error(5))
                            },
                            |_| consent,
                        );
                    }
                    Ok(())
                });
                assert!(result.is_err());
                assert_eq!(attempts, if consent { 2 } else { 1 });
                assert_eq!(
                    calls,
                    [
                        "--check-host-user",
                        "--stop",
                        "--install-user",
                        "--install-user"
                    ]
                );
                assert_eq!(fs::read(app.root.join("airhand.exe")).unwrap(), b"old");
                assert_eq!(fs::read(app.host.join(CONFIG)).unwrap(), PROFILE);
                assert!(!app.root.join(WORK).exists());
            });
        }
    }

    #[test]
    fn only_creation_failure_can_prompt() {
        let exe = Path::new("airhand.exe");
        for (interactive, code) in [(false, 5), (true, 2)] {
            assert!(
                launch::<()>(
                    exe,
                    "--install",
                    interactive,
                    || Err(Error::from_raw_os_error(code)),
                    |_| panic!("unexpected prompt")
                )
                .is_err()
            );
        }
        let mut calls = 0;
        let exit = launch(
            exe,
            "--install",
            true,
            || {
                calls += 1;
                Ok(37)
            },
            |_| panic!("already started"),
        )
        .unwrap();
        assert_eq!((calls, exit), (1, 37));
    }

    #[test]
    fn fresh_install_stages_and_registers() {
        fixture("fresh-success", |app, source| {
            fs::remove_dir_all(&app.root).unwrap();
            let mut steps = Vec::new();
            app.install(source, false, |_, arg| {
                steps.push(arg.to_owned());
                Ok(())
            })
            .unwrap();
            assert_eq!(steps, ["--install-user"]);
            for name in files() {
                assert_eq!(fs::read(app.root.join(name)).unwrap(), b"new");
            }
            assert!(!app.root.join(WORK).exists());
        });
    }

    fn save_host(app: &Install) {
        fs::create_dir_all(&app.host).unwrap();
        fs::write(app.host.join(CONFIG), PROFILE).unwrap();
        fs::write(app.host.join("privacy.png"), b"image").unwrap();
    }

    #[test]
    fn old_install_directory_config_is_preserved_but_not_imported() {
        fixture("legacy", |app, source| {
            let old = b"autostart = true\n[host]\n";
            fs::write(app.root.join(CONFIG), old).unwrap();
            app.install(source, true, |_, _| Ok(())).unwrap();
            assert_eq!(fs::read(app.root.join(CONFIG)).unwrap(), old);
            assert!(!app.host.join(CONFIG).exists());
        });
    }

    #[test]
    fn upgrade_and_repair_never_replace_data() {
        fixture("upgrade", |app, source| {
            save_host(app);
            for installed in [b"old", b"new"] {
                let mut calls = Vec::new();
                app.install(source, true, |dir, arg| {
                    if arg == "--check-host-user" {
                        assert_eq!(dir, app.root.join(WORK).join("new"));
                        assert!(files().all(|name| dir.join(name).is_file()));
                        assert_eq!(fs::read(dir.join("airhand.exe"))?, b"new");
                        assert!(!dir.join(CONFIG).exists());
                    } else {
                        assert_eq!(dir, app.root);
                    }
                    if arg == "--stop" {
                        assert_eq!(fs::read(dir.join("airhand.exe"))?, installed);
                    }
                    calls.push(arg.to_owned());
                    Ok(())
                })
                .unwrap();
                assert_eq!(calls, ["--check-host-user", "--stop", "--install-user"]);
                for file in files() {
                    assert_eq!(fs::read(app.root.join(file)).unwrap(), b"new");
                }
                assert_eq!(fs::read(app.host.join(CONFIG)).unwrap(), PROFILE);
                assert_eq!(fs::read(app.host.join("privacy.png")).unwrap(), b"image");
                assert_eq!(fs::read(app.root.join("unrelated.txt")).unwrap(), b"old");
                assert!(!app.root.join(WORK).exists());
            }
        });
    }

    #[test]
    fn missing_payload_does_not_stop_the_old_app() {
        fixture("missing", |app, source| {
            fs::remove_file(source.join("vcruntime140.dll")).unwrap();
            assert!(
                app.install(source, true, |_, _| panic!("not staged"))
                    .is_err()
            );
            assert_eq!(fs::read(app.root.join("airhand.exe")).unwrap(), b"old");
            assert!(!app.root.join(WORK).exists());
        });
    }

    #[test]
    fn failed_preflight_does_not_stop_or_reregister_the_host() {
        fixture("preflight", |app, source| {
            fs::create_dir_all(&app.host).unwrap();
            fs::write(app.host.join(CONFIG), b"autostart = false\n[broken").unwrap();
            let result = app.install(source, true, |dir, arg| {
                assert_eq!(arg, "--check-host-user");
                assert_eq!(dir, app.root.join(WORK).join("new"));
                Err(Error::other("invalid config.toml"))
            });
            assert_eq!(result.unwrap_err().to_string(), "invalid config.toml");
            assert_eq!(fs::read(app.root.join("airhand.exe")).unwrap(), b"old");
            assert_eq!(
                fs::read(app.host.join(CONFIG)).unwrap(),
                b"autostart = false\n[broken"
            );
            assert!(!app.root.join(WORK).exists());
        });
    }

    #[test]
    fn non_payload_files_are_never_host_data() {
        fixture("foreign", |app, source| {
            for name in HOST_FILES {
                fs::write(app.root.join(name), b"foreign").unwrap();
            }
            let mut calls = Vec::new();
            app.install(source, true, |_, arg| {
                calls.push(arg.to_owned());
                Ok(())
            })
            .unwrap();
            assert_eq!(calls, ["--stop", "--install-user"]);
            assert!(!app.host.exists());
            app.remove(false, 0, |_| Ok(())).unwrap();
            for name in HOST_FILES {
                assert_eq!(fs::read(app.root.join(name)).unwrap(), b"foreign");
            }
        });
    }

    #[test]
    fn wrong_type_in_external_data_blocks_registration_and_removal() {
        fixture("unsafe-host", |app, source| {
            fs::create_dir_all(app.host.join(CONFIG)).unwrap();
            assert!(
                app.install(source, true, |_, _| panic!("unsafe host"))
                    .is_err()
            );
            assert!(app.remove(false, 0, |_| panic!("unsafe host")).is_err());
            assert!(app.host.join(CONFIG).is_dir());
            assert_eq!(fs::read(app.root.join("airhand.exe")).unwrap(), b"old");
            assert!(!app.root.join(WORK).exists());
        });
    }

    #[test]
    fn locked_file_restores_already_moved_files() {
        use std::os::windows::fs::OpenOptionsExt;
        fixture("locked", |app, source| {
            let _lock = File::options()
                .read(true)
                .share_mode(0)
                .open(app.root.join("uninstall.exe"))
                .unwrap();
            let mut calls = Vec::new();
            assert!(
                app.install(source, true, |_, arg| {
                    calls.push(arg.to_owned());
                    Ok(())
                })
                .is_err()
            );
            assert_eq!(calls, ["--stop", "--install-user"]);
            assert_eq!(fs::read(app.root.join("airhand.exe")).unwrap(), b"old");
            assert!(!app.root.join("vcruntime140.dll").exists());
            assert!(!app.root.join(WORK).exists());
        });
    }

    #[test]
    fn only_explicit_uninstall_removes_host_data() {
        for keep in [true, false] {
            fixture(if keep { "keep" } else { "remove" }, |app, source| {
                app.install(source, true, |_, _| Ok(())).unwrap();
                fs::write(app.root.join("profile.dat"), b"user").unwrap();
                let data = app.host.parent().unwrap();
                for dir in ["controller", "preferences", "VirtualDisplay", "host"] {
                    fs::create_dir_all(data.join(dir)).unwrap();
                    fs::write(data.join(dir).join("unknown"), b"other").unwrap();
                    for name in HOST_FILES {
                        fs::write(data.join(dir).join(name), b"current").unwrap();
                    }
                }
                let mut calls = Vec::new();
                app.remove(keep, VDD, |arg| {
                    calls.push(arg.to_owned());
                    Ok(())
                })
                .unwrap();
                assert_eq!(calls, ["--uninstall"]);
                assert!(!app.root.join(UNREGISTERED).exists());
                for name in payload() {
                    assert!(!app.root.join(name).exists());
                }
                for dir in ["controller", "preferences", "VirtualDisplay", "host"] {
                    assert_eq!(fs::read(data.join(dir).join("unknown")).unwrap(), b"other");
                    for name in HOST_FILES {
                        assert_eq!(data.join(dir).join(name).exists(), keep || dir != "host");
                    }
                }
                for name in ["unrelated.txt", "profile.dat", "uninstall.exe"] {
                    assert!(app.root.join(name).exists());
                }
            });
        }
    }

    #[test]
    fn display_driver_removal_requires_machine_scope_and_opt_in() {
        for remove in [true, false] {
            fixture("driver", |app, _| {
                let machine = Install {
                    root: app.root.clone(),
                    host: app.host.clone(),
                    machine: true,
                };
                let mut calls = Vec::new();
                machine
                    .remove(true, if remove { VDD } else { 0 }, |arg| {
                        calls.push(arg.to_owned());
                        Ok(())
                    })
                    .unwrap();
                if remove {
                    assert_eq!(calls, ["--uninstall", "--uninstall-vdd"]);
                } else {
                    assert_eq!(calls, ["--uninstall"]);
                }
            });
        }
    }

    #[test]
    fn components_are_independent_and_retained_by_default() {
        fixture("components", |app, source| {
            for name in OBSOLETE.into_iter().chain(CONPTY) {
                let path = app.root.join(name);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, b"old").unwrap();
            }
            app.install(source, true, |_, _| Ok(())).unwrap();
            assert!(OBSOLETE.iter().all(|name| !app.root.join(name).exists()));
            app.remove(false, 0, |arg| {
                assert_eq!(arg, "--uninstall");
                Ok(())
            })
            .unwrap();
            for name in ["unrelated.txt", "uninstall.exe"] {
                fs::remove_file(app.root.join(name)).unwrap();
            }
            let unknown = app.root.join("conpty/other.dll");
            fs::write(&unknown, b"keep").unwrap();
            assert!(app.install(source, false, |_, _| panic!()).is_err());
            fs::remove_file(unknown).unwrap();
            app.install(source, false, |_, _| Ok(())).unwrap();
            assert!(CONPTY.iter().all(|name| app.root.join(name).is_file()));
            let mut calls = vec![];
            app.remove(true, USBIP | CONPTY_PACKAGE, |arg| {
                calls.push(arg.to_owned());
                Ok(())
            })
            .unwrap();
            assert_eq!(
                calls,
                ["--uninstall", "--uninstall-usbip", "--uninstall-conpty"]
            );
        });
    }

    #[test]
    fn reinstall_requires_a_clean_directory_and_respects_the_removal_choice() {
        fixture("reinstall", |app, source| {
            save_host(app);
            app.remove(true, 0, |arg| {
                assert_eq!(arg, "--uninstall");
                Ok(())
            })
            .unwrap();
            // NSIS deletes its own image, but never removes unrelated files.
            fs::remove_file(app.root.join("uninstall.exe")).unwrap();
            assert!(
                app.install(source, false, |_, _| panic!("non-empty folder"))
                    .is_err()
            );
            assert_eq!(fs::read(app.root.join("unrelated.txt")).unwrap(), b"old");
            fs::remove_file(app.root.join("unrelated.txt")).unwrap();
            fs::remove_dir(&app.root).unwrap();
            let mut calls = Vec::new();
            app.install(source, false, |_, arg| {
                calls.push(arg.to_owned());
                Ok(())
            })
            .unwrap();
            assert_eq!(calls, ["--check-host-user", "--install-user"]);
            assert_eq!(fs::read(app.host.join(CONFIG)).unwrap(), PROFILE);
            assert_eq!(fs::read(app.host.join("privacy.png")).unwrap(), b"image");
            assert!(!app.root.join(CONFIG).exists());

            app.remove(false, 0, |_| Ok(())).unwrap();
            fs::remove_file(app.root.join("uninstall.exe")).unwrap();
            assert!(HOST_FILES.iter().all(|name| !app.host.join(name).exists()));
            calls.clear();
            app.install(source, false, |_, arg| {
                calls.push(arg.to_owned());
                Ok(())
            })
            .unwrap();
            assert_eq!(calls, ["--install-user"]);
        });
    }

    #[test]
    fn uninstall_retry_finishes_after_locked_data_or_runtime() {
        use std::os::windows::fs::OpenOptionsExt;
        for (id, locked, keep) in [
            ("locked-config", CONFIG, false),
            ("locked-image", "privacy.png", false),
            ("locked-dll", "msvcp140.dll", false),
            ("locked-keep", "msvcp140.dll", true),
        ] {
            fixture(id, |app, source| {
                save_host(app);
                app.install(source, true, |_, _| Ok(())).unwrap();
                let lock = File::options()
                    .read(true)
                    .share_mode(0)
                    .open(if HOST_FILES.contains(&locked) {
                        app.host.join(locked)
                    } else {
                        app.root.join(locked)
                    })
                    .unwrap();
                assert!(
                    app.remove(keep, 0, |arg| {
                        assert_eq!(arg, "--uninstall");
                        Ok(())
                    })
                    .is_err()
                );
                assert!(!app.root.join("airhand.exe").exists());
                assert!(app.root.join(UNREGISTERED).exists());
                assert!(app.root.join("uninstall.exe").exists());
                drop(lock);
                assert!(
                    app.install(source, true, |_, _| panic!("pending removal"))
                        .is_err()
                );
                // A new uninstaller process no longer has the radio-button state.
                app.remove(false, 0, |_| panic!("exe already removed"))
                    .unwrap();
                assert!(!app.root.join(UNREGISTERED).exists());
                assert!(payload().all(|name| !app.root.join(name).exists()));
                for name in HOST_FILES {
                    assert_eq!(app.host.join(name).exists(), keep);
                }
                assert!(app.root.join("unrelated.txt").exists());
            });
        }
    }

    #[test]
    fn failed_unregister_or_unknown_marker_never_authorizes_cleanup() {
        fixture("failed-unregister", |app, _| {
            save_host(app);
            assert!(
                app.remove(false, 0, |_| Err(Error::other("denied")))
                    .is_err()
            );
            let stamp = app.root.join(UNREGISTERED);
            assert!(!stamp.exists());
            assert!(app.root.join("airhand.exe").exists());
            fs::remove_file(app.root.join("airhand.exe")).unwrap();
            assert!(
                app.remove(false, 0, |_| Err(Error::other("exe missing")))
                    .is_err()
            );
            for invalid in [
                "Airhand unregistered v1 AllUsers delete",
                app.removal_scope(),
                "unknown",
            ] {
                fs::write(&stamp, invalid).unwrap();
                assert!(app.remove(false, 0, |_| panic!("bad marker")).is_err());
                assert_eq!(fs::read(app.host.join(CONFIG)).unwrap(), PROFILE);
                assert!(stamp.exists());
            }
        });
    }

    #[test]
    fn failed_registration_restores_files_config_and_registration() {
        fixture("rollback", |app, source| {
            let mut calls = Vec::new();
            let result = app.install(source, true, |_, arg| {
                calls.push(arg.to_owned());
                if calls.len() == 2 {
                    assert_eq!(fs::read(app.root.join("airhand.exe"))?, b"new");
                    fs::create_dir_all(&app.host)?;
                    for name in HOST_FILES {
                        fs::write(app.host.join(name), b"incomplete")?;
                    }
                    return Err(Error::other("injected failure"));
                }
                if calls.len() == 4 {
                    assert_eq!(fs::read(app.root.join("airhand.exe"))?, b"old");
                    assert!(HOST_FILES.iter().all(|name| !app.host.join(name).exists()));
                }
                Ok(())
            });
            assert!(result.is_err());
            assert_eq!(
                calls,
                ["--stop", "--install-user", "--stop", "--install-user"]
            );
            for name in ["airhand.exe", "uninstall.exe", "unrelated.txt"] {
                assert_eq!(fs::read(app.root.join(name)).unwrap(), b"old");
            }
            assert!(!app.root.join("vcruntime140.dll").exists());
            assert!(!app.root.join(WORK).exists());
        });
    }

    #[test]
    fn blocked_host_restore_retains_the_recovery_copy() {
        use std::os::windows::fs::OpenOptionsExt;
        fixture("blocked-restore", |app, source| {
            fs::create_dir_all(&app.host).unwrap();
            let config = app.host.join(CONFIG);
            let image = app.host.join("privacy.png");
            fs::write(&config, b"prior config").unwrap();
            fs::write(&image, b"prior image").unwrap();
            let mut lock = None;
            let result = app.install(source, true, |_, arg| {
                if arg == "--install-user" {
                    assert!(lock.is_none(), "must not restart with incomplete data");
                    fs::write(&config, b"partial registration")?;
                    fs::remove_file(&image)?;
                    lock = Some(File::options().read(true).share_mode(0).open(&config)?);
                    return Err(Error::other("injected failure"));
                }
                Ok(())
            });
            drop(lock);
            assert!(result.is_err());
            let saved = app.root.join(WORK).join("old").join("host");
            assert_eq!(fs::read(saved.join(CONFIG)).unwrap(), b"prior config");
            assert_eq!(fs::read(image).unwrap(), b"prior image");
            assert_eq!(fs::read(app.root.join("airhand.exe")).unwrap(), b"old");
        });
    }

    #[test]
    fn failed_install_preserves_prior_host_store_including_on_fresh_install() {
        for upgrade in [false, true] {
            fixture(
                if upgrade { "old-host" } else { "new-host" },
                |app, source| {
                    let app = Install {
                        root: if upgrade {
                            app.root.clone()
                        } else {
                            app.root.with_file_name("fresh")
                        },
                        host: app.host.clone(),
                        machine: false,
                    };
                    save_host(&app);
                    fs::write(app.host.join("other"), b"unknown").unwrap();
                    let mut calls = Vec::new();
                    let result = app.install(source, upgrade, |_, arg| {
                        calls.push(arg.to_owned());
                        match arg {
                            // Back up the final write, not the preflight state.
                            "--stop" if calls.len() == 2 => {
                                fs::write(app.host.join(CONFIG), b"final")?
                            }
                            "--install-user" if calls.len() <= 3 => {
                                fs::write(app.host.join(CONFIG), b"changed")?;
                                fs::remove_file(app.host.join("privacy.png"))?;
                                return Err(Error::other("injected registration failure"));
                            }
                            _ => {}
                        }
                        Ok(())
                    });
                    assert!(result.is_err());
                    if upgrade {
                        assert_eq!(
                            calls,
                            [
                                "--check-host-user",
                                "--stop",
                                "--install-user",
                                "--stop",
                                "--install-user"
                            ]
                        );
                        assert_eq!(fs::read(app.host.join(CONFIG)).unwrap(), b"final");
                    } else {
                        assert_eq!(
                            calls,
                            ["--check-host-user", "--install-user", "--uninstall"]
                        );
                        assert_eq!(fs::read(app.host.join(CONFIG)).unwrap(), PROFILE);
                        assert!(!app.root.join("airhand.exe").exists());
                    }
                    assert_eq!(fs::read(app.host.join("privacy.png")).unwrap(), b"image");
                    assert_eq!(fs::read(app.host.join("other")).unwrap(), b"unknown");
                    assert!(!app.root.join(WORK).exists());
                },
            );
        }
    }
}
