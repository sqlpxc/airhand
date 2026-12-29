# Storage and backups

[← README](../README.md) · [简体中文](storage.zh-CN.md)

## Desktop

Use the [package for your platform](building.md#build):

- **Windows:** run Setup and choose [all users or just this account](usage.md#windows-installation). Approve elevation if prompted.
- **macOS:** quit Airhand, then drag `Airhand.app` from the disk image into Applications.
- **Linux:** install the local package with `sudo apt install "./<filename>.deb"`, substituting the actual filename.

**Reinstalling?** Keep your controller profile. On Windows and macOS, choose to keep the host's control code and pairings when [uninstalling](usage.md#uninstalling). Reinstall under the same account and, on Windows, with the same installation scope. Removing the Linux package keeps personal settings.

**Backing up your device list?** Choose **Settings → Storage & data → Export JSON**. The file doesn't include pairing credentials and cannot restore this computer's control code.

<details>
<summary>File locations, backup contents and portable installs</summary>

Open **Settings → Storage** to see user and temporary data. On Windows, **System data** also lists the host service and virtual display settings, even in controller-only mode. Viewing or refreshing the list never creates folders. Only accessible folders can be opened. **Created** means the folder exists, not that the computer is being shared.

**Program folder** is the directory containing the running executable. Windows also lists its `conpty` terminal add-on.

| System | Persistent files | Cache, logs and runtime |
|---|---|---|
| Windows | `%LOCALAPPDATA%\Airhand\` → `controller`, `preferences`, `host` (per-user or standalone). An all-users installation uses `%ProgramData%\Airhand\host` for the service only. | `cache\updates`, `logs`, `runtime` under `%LOCALAPPDATA%\Airhand` |
| macOS | `~/Library/Application Support/Airhand/` → `controller`, `preferences`, `host` | `~/Library/Caches/Airhand`, `~/Library/Logs/Airhand`, private temporary storage |
| Linux | `$XDG_DATA_HOME/airhand/controller`; `$XDG_CONFIG_HOME/airhand/` → `preferences`, `host` | `$XDG_CACHE_HOME/airhand`, `$XDG_STATE_HOME/airhand/logs`, `$XDG_RUNTIME_DIR/airhand` or a private per-user temporary directory |

Linux defaults: `~/.local/share` (data), `~/.config` (config), `~/.cache` (cache), `~/.local/state` (state).

- `controller/profile.dat` holds the controller identity, relay list and trust history, devices and reconnect tokens. Session defaults and per-device fullscreen, clipboard, system shortcut and mouse overrides stay in this profile, outside device JSON imports and exports. `host/config.toml` holds a **separate** host identity, control code and pairings for each relay address, even when sharing is paused. Keep both private. Windows stores the optional privacy image in `host/privacy.png`; driver settings stay in `%ProgramData%\Airhand\VirtualDisplay`.
- `preferences/` holds `settings.json`, `window.json` and custom shortcuts in `keymaps.json`. Shortcuts are global or scoped to an authenticated host public key. They contain no pairing credentials and are not part of the device JSON export. **Reset appearance** restores the system language, theme and motion settings and resets the toolbar and window size (on restart). Shortcuts, devices and relays are kept.
- **Clear cache** only removes unlocked, incomplete update downloads at least 24 hours old for this installation. Active downloads and installers are excluded.
- **Export JSON** saves device metadata and preferences only. Choose a new local `.json` file. It contains **private control codes and relay addresses in plain text**, but no secrets, keys, pairing credentials or trust records. **Import JSON** adds missing devices, not an identity; verify the relay and pair again if needed.
- **Export diagnostics** saves a separate local summary (version, OS, architecture, relay state and device count), not logs or a backup. Nothing is uploaded.
- **Logs** are off by default. Start the desktop with `AIRHAND_LOG_FILE=1` to keep a local `logs/desktop.log` (up to 256 KiB). It records launch/exit times and the module and line of warnings and errors, not message contents, paths or credentials. The developer console's stderr output is separate.

Portable and development builds use the per-user directories above. On Windows, keep service credentials separate from user profiles. See [host settings](usage.md#configuration-file).

Application IDs: desktop `app.airhand.desktop`, Android `app.airhand.android`, iOS `app.airhand.ios`, broadcast extension `app.airhand.ios.broadcast`, macOS AirDrop helper `app.airhand.awdl`.

</details>

## Relay and web console

**Keep the existing directories when upgrading.** Stop each standalone service, replace its binary in place and restart it. For Docker, [update the images](deploy.md#images-and-upgrades) with the same mounts. Keep the services' private data separate.

| Deployment | Relay | Web console |
|---|---|---|
| Standalone | `data/` beside the relay binary | `data/` beside the web binary |
| Docker Compose (relative to the repository root) | `data/` | `web/data/` |
| Standard Cargo builds (relative to the repository root) | `data/relay/` | `data/web/` |
| Standalone directory override | `AIRHAND_RELAY_DATA_DIR` | `AIRHAND_WEB_DATA_DIR` |
| Per-file overrides (highest priority) | `AIRHAND_CERT`, `AIRHAND_KEY`, `AIRHAND_DB` | `AIRHAND_WEB_CERT`, `AIRHAND_WEB_KEY`, `AIRHAND_WEB_IDENTITY`, `AIRHAND_SERVER_TRUST` |

Use absolute directory overrides for direct launches. For Compose, edit only the host path on the left of `./data:/data`. Relative paths resolve from each Compose file. Changing the certificate path alone does not move the database, identity or trust files.

Back up each service's `cert.pem` and `key.pem`, the relay's `airhand.db` and SQLite sidecars, and the web console's `controller-key.txt` and `server-trust.txt` (if present).

<details>
<summary>Development outputs</summary>

At the repository root, `target/airhand-cache/` holds rebuildable `web/riv_web.wasm`. Use `artifacts/{screenshots,benchmarks,reports,logs}/` for private development outputs and `dist/` for release packages. None of these are service data directories.

</details>
