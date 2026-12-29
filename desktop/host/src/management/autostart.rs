//! XDG login item for the installed application. The desktop entry, not
//! config.toml, is authoritative. Never overwrite a user's own launch command.
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result, ensure};

use crate::status::{AutostartView, StatusHub};

const NAME: &str = "airhand.desktop";
const ENTRY: &[u8] = b"[Desktop Entry]\n\
Type=Application\n\
Name=Airhand\n\
TryExec=/usr/bin/airhand\n\
Exec=/usr/bin/airhand --background\n\
Icon=airhand\n\
Terminal=false\n\
X-Airhand-Managed=true\n";

fn inspect(dir: &Path) -> Result<bool> {
    ensure!(dir.is_absolute(), "missing absolute config directory");
    match fs::symlink_metadata(dir) {
        Ok(meta) => ensure!(
            meta.is_dir() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o022 == 0,
            "untrusted autostart directory"
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    }
    let Some(data) = airhand_paths::read_regular(&dir.join(NAME), ENTRY.len() as u64)? else {
        return Ok(false);
    };
    ensure!(data == ENTRY, "non-Airhand or modified login item");
    Ok(true)
}

fn set(dir: &Path, on: bool) -> Result<()> {
    if inspect(dir)? == on {
        return Ok(());
    }
    let path = dir.join(NAME);
    if on {
        airhand_paths::write_new(&path, ENTRY)
    } else {
        fs::remove_file(path)?;
        Ok(())
    }
}

fn inherited(user: &Path) -> bool {
    let roots = std::env::var_os("XDG_CONFIG_DIRS")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "/etc/xdg".into());
    std::env::split_paths(&roots)
        .filter(|p| p.is_absolute())
        .map(|p| p.join("autostart"))
        .any(|dir| dir != user && dir.join(NAME).exists())
}

pub(super) fn update(hub: &StatusHub, request: Option<bool>) {
    super::configure(hub, move |hub| {
        static WRITER: Mutex<()> = Mutex::new(());
        let _writer = WRITER.lock().unwrap();
        let read = || -> Result<AutostartView> {
            let dir = dirs::config_dir()
                .context("no XDG config directory")?
                .join("autostart");
            // Removing a user entry would expose the administrator's
            // same-name entry, not disable login startup.
            if inherited(&dir) {
                return Ok(AutostartView {
                    on: true,
                    enabled: false,
                    note: Some("systemLoginItem"),
                });
            }
            if let Some(on) = request
                && let Err(e) = set(&dir, on)
            {
                tracing::warn!("cannot change Linux login item: {e:#}");
            }
            let on = inspect(&dir)?;
            Ok(AutostartView {
                on,
                enabled: true,
                note: request.is_some_and(|v| v != on).then_some("writeFailed"),
            })
        };
        let view = read().unwrap_or_else(|e| {
            tracing::warn!("cannot manage Linux login item: {e:#}");
            AutostartView {
                on: false,
                enabled: false,
                note: Some("unavailable"),
            }
        });
        hub.send_if_modified(|st| st.linux_autostart.replace(view) != Some(view));
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn login_item_is_opt_in_and_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("custom config/autostart");
        set(&dir, false).unwrap();
        assert!(!dir.exists());
        set(&dir, true).unwrap();
        set(&dir, true).unwrap();
        assert!(inspect(&dir).unwrap());
        assert!(
            fs::read_to_string(dir.join(NAME))
                .unwrap()
                .contains("Exec=/usr/bin/airhand --background\n")
        );
        set(&dir, false).unwrap();
        assert!(!inspect(&dir).unwrap());
    }

    #[test]
    fn preserve_manual_entries_and_links() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let path = dir.join(NAME);
        fs::write(&path, "Hidden=true").unwrap();
        for on in [false, true] {
            assert!(set(dir, on).is_err());
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), "Hidden=true");
        fs::remove_file(&path).unwrap();
        let target = dir.join("target");
        fs::write(&target, ENTRY).unwrap();
        symlink(&target, &path).unwrap();
        assert!(set(dir, false).is_err());
        assert!(path.is_symlink());
        symlink(dir, dir.join("linked")).unwrap();
        assert!(set(&dir.join("linked"), true).is_err());
    }
}
