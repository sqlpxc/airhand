# Usage guide

[← Back to README](../README.md) · [简体中文](usage.zh-CN.md)

## LAN connections

The devices can reach each other over a LAN or a virtual network such as Tailscale. You don't need `airhand-server` or, on a local network, Internet access. Unlike **Prefer direct**, this mode never contacts an Airhand relay for the session, even for pairing. Both sharing methods can run simultaneously. To eliminate unrelated relay traffic too, disable relay sharing and remove unused relay configurations.

1. **Host**: enable LAN sharing in the sharing panel (off by default). Start an uninstalled desktop build with `--host`. Start screen capture on Android or a screen broadcast on iPhone/iPad (view only). If several interfaces are listed, choose one the controller can reach.
2. **Controller**: enter the address in Quick connect or choose LAN in the mobile Remote tab. Examples: `192.168.1.20:4434`, `[fd00::20]:4434`. The host can change the UDP port. Accepted addresses are private IPv4 (`10/8`, `172.16/12`, `192.168/16`), CGNAT (`100.64.0.0/10`) and IPv6 ULA (`fc00::/7`) literals. No DNS lookup, broadcast or discovery.
3. **Scan on mobile**: show the QR code for that address on the host. In LAN mode on Android or iOS, tap Scan, grant camera access and check the destination. A QR code such as `airhand://lan/192.168.1.20:4434` has no pairing code or keys. Manual entry works without camera access, including on Android TV (view only).
4. **First pairing**: enter the six-digit pairing code from the **LAN** section, not the relay's control or pairing code. Saved devices verify the host key on reconnect. If it changes, verify the device before pairing again. Use the new address if the IP or port changes. To revoke access, forget paired controllers on the host and disconnect existing sessions.

**Tailscale and similar networks**: both devices need a version of Airhand that supports CGNAT. Use the virtual adapter's IPv4 address shown on the host (e.g. `100.101.102.103:4434`), not a device name. Check that the virtual network's access policy allows the controller to reach that UDP port. The CGNAT range runs from `100.64.0.0` through `100.127.255.255`, not all `100.x` addresses.

**Windows (installed for all users)**: *Listening* means the port is bound, not that the phone can reach it. If the connection times out, choose **Allow this network** next to the host's relevant Wi-Fi, Ethernet or virtual network address, not the WSL virtual adapter. Verify the network name, source range and port, then select **Trust and allow** only on a trusted network. There is no need to switch your home Wi-Fi from Public to Private. Do not approve public Wi-Fi.

The service adds one inbound UDP rule for this Airhand executable, the selected interface and local address, its current profile and the approved source range. Normally this is the interface's subnet. A CGNAT `/32` covers only the host itself, so Airhand asks to allow the full `100.64.0.0/10` range on that interface instead. Carriers also use this range; verify the adapter before approving.

The rule follows port changes. **Remove rule**, stopping sharing or the service, or a detected network change removes the rule. Approve again to restore it. Manually created rules are unaffected. For per-user or portable builds, or if the network can't be identified, check the firewall manually.

**Still can't connect?** Check that sharing is running, the address is current, the host firewall permits inbound UDP on the selected port from trusted networks and the access point does not isolate clients. Allow Local Network access on iOS/macOS. Do not forward the port to the Internet.

**Web console**: the destination must be reachable from the machine running `airhand-web`. Disabled by default. Set `AIRHAND_WEB_LAN_ALLOW=192.168.1.20:4434,[fd00::20]:4434` with an explicit port for each allowed endpoint. Set `AIRHAND_SERVER=lan` for LAN-only use. Restrict access and set a web password; see [deployment](../web/README.md).

## Host (default)

The **installed** desktop app starts the native tray and host. Windows installations for all users use a system service; per-user Windows, macOS and Linux installations host in the signed-in user's process. Open the main window from the tray (menu bar on macOS) to manage sharing or [control other devices](#controller).

| Launch | What happens |
|---|---|
| `airhand` (`airhand.exe` on Windows) | Installed: tray and host. Uninstalled, including a normal Cargo build: controller only |
| `airhand --controller` | Standalone controller. Does not start a host or stop any already running host or service |
| `airhand --host` | Explicit sharing. With an uninstalled build, the host runs in the foreground app as the signed-in user until the main window closes. It does not install a service or bypass an existing Windows service |
| `airhand --background` | Installed autostart: start in the tray without opening the main window. A standalone build requires explicit `--host --background` for resident sharing |
| `airhand --help` / `airhand --version` | Show launch options or the version and exit without opening the desktop app |

**Closing the window is not the same as quitting.** When a tray icon is active, closing the main window leaves the host available. Choose **Quit Airhand** to stop sharing. If the tray is unavailable, the app keeps a window accessible instead of hiding the host.

Open **Share this device** in the main window to see the details needed to connect to this computer. This panel isn't available in `--controller` mode.

The pairing code is hidden by default. Click the eye to reveal it for 30 seconds or until the window loses focus. You can also copy it without revealing it. Only share these codes with someone you trust.

- Check that the host says **Ready to connect**. Resolve any missing permissions or stopped-service warning here.
- Find the relay by address and copy its **control code** and, for a new controller, its **pairing code**. Changing a control code ends sessions and terminals, replaces the pairing code and forgets existing pairings **on that relay only**. Changing only the pairing code does not revoke previously paired controllers. Use **Forget all** to revoke their access.
- **Connected to this device** lists active connections, session types and safety codes. Use **Disconnect all** to end them.

Under **Share this device**, use **Sharing & pairing** for connections and pairing, **Local terminals** for shells opened here by other devices, and **Access & privacy** for viewing permissions, terminal access, locking and privacy mode. **Settings → General** shows the startup and power options supported by the host. The packaged Mac app also offers **Uninstall Airhand** there (see [Uninstalling](#uninstalling)).

The tray menu shows the host status or control code. Choose **Open Airhand**, **This device…** or **Settings…**. When connected, you can copy the control code or disconnect controllers. The tray also shows available updates and offers **Quit Airhand**.

You can toggle **Lock the screen when remote control ends** in the tray menu without opening the main window. On macOS the menu bar also offers **Prevent automatic sleep** and **Pause AirDrop during remote control**, in sync with **Settings → General**. A checkmark enables the AirDrop option; the menu says “AirDrop is paused” only while it's actually paused.

After a network drop the host reconnects automatically with exponential backoff and **gets its old control code back**, even after a server restart. The code is **fixed**: it's saved in `config.toml`, and the server keeps it for this computer however long it stays offline (codes unused for 180 days are released), so it stays the same across restarts and upgrades until you change it.

**Pairing**: the relay server assigns control codes, so it knows all of them; the control code alone therefore doesn't get anyone in (otherwise the server could connect by itself). The first time a controller connects to this computer it has to enter the 6-digit **pairing code** from **Share this device**; the pairing code never goes through the server. After that this computer remembers the controller and the control code is enough. After 5 wrong pairing codes in a row pairing is paused (the sharing panel and tray menu say so) until you pick a new pairing code. There's no way to turn pairing off. See [Security → End-to-end encryption](security.md#end-to-end-encryption).

**Allow viewing only**: turn this on in **Share this device → Access & privacy**. It applies immediately to current and future desktop sessions, including paired devices. It blocks input, clipboard sync, file sharing, microphone forwarding and device actions such as locking the screen. It ends all remote terminals (even detached ones) and disconnects remote apps and wireless displays. Turning it off lets viewers switch back to control; it doesn't grant control automatically.

**[Privacy mode](#privacy-mode)** (Windows and macOS): under **Share this device**, choose manual activation (default), automatic activation when remote desktop starts, or disallow it. Set this once on the host for connections from phones, computers and the web.

**Lock the screen when remote control ends** (off by default): turn this on under **Share this device** to lock this computer as soon as the last controller disconnects. If the connection drops, Airhand waits 30 seconds for the controller to reconnect before locking. Disconnecting all controllers or quitting Airhand while a controller is connected locks it too. In [privacy mode](#privacy-mode), the screen locks before the monitors come back. Changes take effect right away (saved as `lock_on_end` in `config.toml`, see [Configuration file](#configuration-file)).

**Linux Wayland**: run Airhand in a logged-in desktop session. Choose a mode on the host under **Share this device → Wayland desktop sharing**. Changes apply to new connections. Remote terminals do not request screen sharing.

- **Ask every time** (default): select screens and allow keyboard and mouse access locally for each connection. A ScreenCast portal without RemoteDesktop is view-only.
- **Remember approval**: the first connection still needs approval. If the portal supports and allows it, the same paired device can restore the previous selection. View-only and control sessions have separate grants. Changing modes, forgetting a pairing or changing the control code clears the corresponding saved grants. The portal can refuse restoration or ask again.
- **Native wlr**: for compositors such as Hyprland and Sway that expose the required protocols. **Authenticated controllers can view all screens, including newly attached ones, and use supported input devices without local confirmation.** Only enable this for devices you trust. Without native screen capture support, Airhand asks through the portal each time.
- **Virtual · Ask / Virtual · Remember**: request a single virtual monitor extending this desktop. The portal must advertise virtual monitors and confirm the returned source. Airhand never substitutes a physical monitor. Virtual and physical approvals are separate.

**If prompts repeat**, check the latest diagnostic below the selector. Select Remember in the system prompt if available. Disconnect on the controller and reconnect using the same paired device, sharing endpoint and access mode. Airhand distinguishes unsupported portal versions, missing tokens, storage failures and restore attempts. The desktop decides whether to prompt again; stopping sharing in the system UI revokes the grant. Never share your `config.toml`.

Cancelling or stopping sharing in the portal disconnects that controller without switching backends. Changing modes does not end existing sessions; disconnect the controllers locally to stop them immediately. If sharing fails, check the [runtime dependencies](building.md#requirements).

**Linux login startup**: choose **Settings → General → Start at login** or use the tray in the Debian package. This is off by default. The XDG entry at `$XDG_CONFIG_HOME/autostart/airhand.desktop` (usually under `~/.config`) runs `--background` after graphical sign-in, not before login. Airhand will not overwrite a custom entry. Remove any duplicate manual startup entry that opens the main window.

> The Linux tray uses StatusNotifierItem over the desktop session bus. Airhand waits for the panel at sign-in. On GNOME you may need “AppIndicator and KStatusNotifierItem Support”. Without a working tray the main window remains accessible to manage and stop sharing.

**Headless Linux**: for existing windows, try the Wayland portal virtual monitor above. To start without a monitor, the Debian package can run a **separate virtual desktop** without the Airhand GUI. Quit the existing host for this user first. Use a regular interactive login terminal (including SSH with PAM) and choose one backend:

```sh
# X11: authenticated Xvfb, Openbox and a terminal
sudo apt install xvfb xauth x11-utils openbox xterm dbus-daemon util-linux
airhand-headless --check x11 1920x1080
airhand-headless x11 1920x1080

# Wayland: headless Sway with software compositing and a terminal
sudo apt install sway foot jq dbus-daemon
airhand-headless --check wayland 1600x900
airhand-headless wayland 1600x900
```

`--check` tests the display without sharing. Size defaults to 1920×1080. The foreground host uses your normal sharing settings and pairings; type `codes` in the launching terminal to see codes. Minimal Sway does not provide a full portal desktop. If you trust the paired devices, type `allow-wlr` to explicitly enable native wlr for this process only; this does not change future logins. XWayland is disabled here, so use X11 with FUSE if you need the file clipboard.

Keep the launching terminal open. `disconnect` disconnects controllers; `quit` or Ctrl+C ends the entire virtual desktop. Save your work first. This does not take over an existing physical display, migrate windows, control the login screen or isolate account permissions. Physical session locking is unavailable in the virtual desktop; audio and some desktop services may be unavailable.

> On macOS the host needs **Screen & System Audio Recording** for capture and **Accessibility** for input. Under **Share this device**, use **Open Settings** to grant them in System Settings → Privacy & Security. If necessary, add `Airhand.app` from Applications using **+**. Quit and reopen Airhand after allowing screen recording.

> **Start at login** on macOS (under **Settings → General**): after you log in, Airhand starts in the menu bar by itself, so the Mac can still be controlled after a restart (on macOS programs can only run after login, and the login window can't be captured anyway; with automatic login it amounts to starting at boot). It is the same entry as "Open at Login" in System Settings → General → Login Items ("Login Items & Extensions" on some versions of macOS), so turning it off there works too and Settings follows. **It's turned on the first time Airhand runs from the Applications folder** (macOS shows a "Login Item Added" notification), and only that once: if you turn it off, it stays off and Airhand never turns it back on by itself. Only an Airhand in the Applications folder (`/Applications` or `~/Applications`) can turn it on: when it's opened straight from Downloads or a disk image, macOS runs it from a temporary location that won't be there next time, so Settings asks you to move it to the Applications folder first.

> **Lock screen and sleep** on macOS: while a controller is connected the Mac doesn't turn its display off or go to sleep because nobody touches the keyboard and mouse. A locked Mac can still be controlled: if its display is off, Airhand wakes it when a controller connects, you see the lock screen and typing the password unlocks it (with **Lock screen when remote control ends** on, it locks again after you disconnect). But a Mac that is **asleep** is offline (programs are frozen and the connection to the server drops), so controllers can't reach it until it wakes up. To keep it reachable, turn on **Prevent automatic sleep** under **Settings → General** (off by default, takes effect right away, saved as `prevent_sleep` in `config.toml`): while Airhand runs as a host on a power adapter the Mac doesn't sleep when idle or when you close a laptop's lid, and the display still turns off; on battery it sleeps as usual. It works much like "Prevent automatic sleeping when the display is off" in System Settings (under Energy on desktops, Battery → Options on laptops), except that it only applies while Airhand runs, also covers a closed lid and doesn't change your settings. Choosing Sleep from the Apple menu, closing the lid on battery and a low battery still put it to sleep.
>
> **Privacy mode**: when a controller turns it on (see [Privacy mode](#privacy-mode)), all of this Mac's displays go black (the backlight stays on) with a black window over each of them, and its keyboard, mouse and trackpad stop working, while the controller still sees and controls everything. Airhand needs the **Accessibility** permission for it (the host needs it to control the keyboard and mouse anyway); without it the controller's switch is greyed out. No display settings are changed: when Airhand quits (or crashes) the displays, keyboard and mouse come back right away.
>
> **Closing the lid during remote control** (MacBook): on a power adapter the Mac keeps running and stays under control. While a controller is connected to a MacBook on power with no external display (and, with **Prevent automatic sleeping** on, all the time Airhand runs as a host, so a controller connecting after the lid has been closed gets a picture too), Airhand keeps a virtual display ready that mirrors the built-in one ("Airhand" in System Settings → Displays; the screen may flash once when it's added and when it's removed). While it mirrors, a 120 Hz display may run at 60 Hz. You won't notice it, and the controller still sees one display. Close the lid and macOS switches to it: the windows move onto it and the controller keeps seeing and controlling the desktop, with sound. Open the lid and macOS switches back. A Mac with no display connected (a Mac mini) gets a virtual display too. Without **Prevent automatic sleeping**, the virtual display stays for 30 seconds after the last controller disconnects (in case it reconnects); after that a Mac with its lid closed goes to sleep as usual. On battery a closed lid still puts the Mac to sleep.

> **Periodic stutter over Wi-Fi** (macOS): AirDrop, AirPlay, Sidecar, Universal Control and similar features use a Wi-Fi peer-to-peer link (AWDL) that shares the Mac's wireless card with Wi-Fi. While it's on, it keeps switching the card to its own channel for a moment, and meanwhile the remote control's picture and input just wait. When the Mac being controlled is on Wi-Fi with AWDL on, the controller shows a notice (click it to dismiss; it doesn't come back in that tab). There are three ways out:
>
> - **Use an Ethernet cable** (best): it doesn't go through the wireless card, so nothing interferes.
> - Turn on **Pause AirDrop during remote control** under **Settings → General** (off by default, takes effect right away, saved as `pause_awdl` in `config.toml`): while this Mac is on Wi-Fi and is being controlled or controls another computer, Airhand pauses AWDL, and resumes it 20 seconds after the last connection ends (so reconnecting doesn't flip it back and forth); on Ethernet nothing is paused. While it's paused Settings says "AirDrop is paused", and this Mac's AirDrop, AirPlay to this Mac, Sidecar, Universal Control, Continuity Camera, iPhone Mirroring and the like don't work. The first time you turn it on, Airhand explains this and then installs a small helper that does only this: it runs with system privileges, so you enter an administrator password once. macOS then notifies you that a background item was added; the helper is listed under "Allow in the Background" in System Settings → General → Login Items & Extensions, and if you turn it off there nothing can be paused (Settings says so, with **Reinstall**). Turning the option off keeps the helper (it doesn't run when there's no remote control); it's removed when you uninstall Airhand (see [Uninstalling](#uninstalling)).
> - Set the router's 5 GHz channel to **149** (or 44; 6 on 2.4 GHz): those are the channels AWDL uses anyway, and switching costs much less when Wi-Fi is on the same one. iPhones and iPads can't pause their own AWDL when they're the controller, so this helps them too.

## Windows installation

On Windows Airhand is installed with its installer, either for all users or just for you:

| | For all users (recommended) | Just for me |
|---|---|---|
| Administrator rights | Needed | Not needed |
| Installed into | `C:\Program Files\Airhand`, shared by all users | `%LOCALAPPDATA%\Programs\Airhand`, only for you |
| Host | A system service: the lock screen, the sign-in screen and UAC prompts can be controlled too | Inside the tray process, running as you: the lock screen, the sign-in screen and UAC prompts can't be controlled, and windows running as administrator can only be viewed |
| Starts automatically | With Windows, so the computer can be controlled before anyone signs in | When you sign in |
| Install folder | Only inside Program Files: the service runs the program there as SYSTEM, and elsewhere ordinary users might be able to change it | A user-writable folder outside Program Files and the Windows folder |

- **First install**: run Setup without elevation to choose **Install for all users** (requests administrator rights) or **Install just for me**. A setup process already running as administrator installs for all users
- **Reinstalling in place**: Setup uses the existing scope and location. An all-users installation needs administrator rights. Setup stops Airhand before replacing files, so active remote sessions may disconnect. It preserves the host configuration and per-user controller profiles
- **Switching between the two**: uninstall first, then install again
- **Optional components**: Setup neither bundles nor offers VDD, usbip-win2 or ConPTY. Manage them under [Settings → Components](#local-components).
- **Keyboard and mouse**: **Share this device → Prefer USB HID keyboard and mouse** is on by default on the host. With the driver installed, Airhand attaches a virtual USB keyboard and mouse when remote control starts and unplugs them after the last controller disconnects. It uses software input while the devices aren't ready, if the driver is unavailable or while blocking local input, and for Unicode text and absolute positioning across multiple monitors. To use USB HID with the privacy screen, see [Privacy mode](#privacy-mode)
  - If Windows stops reading the virtual keyboard and mouse, Airhand discards queued input, unplugs the devices and switches to software input. It tries USB HID again on the next connection after all controllers disconnect
  - If you can still see the desktop but can't control it, or if a game stops responding to a local gamepad after you disconnect, try turning this off. **The change applies on the next connection after all controllers disconnect.** Airhand then uses software input (`SendInput`) without plugging or unplugging a virtual keyboard and mouse. This doesn't affect gamepad or microphone forwarding. Software input can't send `Ctrl+Alt+Del`

### Local components

Open **Settings → Components** to see installed versions. Choose **Check for updates** to refresh both the local inventory and GitHub releases. The version menu offers up to five recent verified stable releases, plus your installed version if it is still in the release list. Selecting a version does not install it. Choose **Install**, **Upgrade**, **Downgrade** or **Reinstall** and confirm. Updating Airhand does not install or update these packages.

- **VDD**: on Windows x64, only an **all-users installation** of Airhand can install, repair, reinstall or switch VDD versions, including from the local Driver Store. Portable and just-me copies can still list versions, uninstall Airhand’s device and remove unused packages. The menu shows both release and driver versions when they differ. End [virtual display](#virtual-display) and isolation sessions first. MttVDD devices belonging to other apps are read-only.
- **[usbip-win2](https://github.com/vadimgrn/usbip-win2/releases)**: install on the host to receive [gamepads](#gamepads), a [microphone](#microphone) or a [camera](#usb-video), or on the controller for [Airhand Screen output to OBS](#airhand-screen-for-obs). Ordinary keyboard and mouse control works without it. Setup keeps one system-wide version. Replacing or removing it can affect other apps.
- **[ConPTY](https://github.com/microsoft/terminal/releases)**: Microsoft's optional terminal package improves color and mouse support. Close remote terminals before changing it on the host. Switching versions replaces only this copy of Airhand's add-on. Uninstalling restores the Windows built-in fallback.

Expand **Windows Driver Store** to see coexisting driver versions and their `oem*.inf` names. USBip's controller and filter are separate packages, not necessarily different versions. Their driver versions differ from the installer version. You can switch or reinstall VDD from a local package or delete individual unused driver packages. **Delete package** does not uninstall the whole component or force removal of packages still referenced by devices.

Checks and downloads use the configured [update proxy](#updates). Unless Airhand already has the reviewed digest for a release, it also checks the metadata directly with GitHub. Incorrect sizes, SHA-256 digests or publisher signatures block installation. Local detection and removal work offline.

### For all users

The host runs as the system service **Airhand**, as SYSTEM in the session of whoever is at the screen, so it keeps working on the lock screen, the sign-in screen and UAC prompts, and follows when users are switched. The tray icon is an ordinary program that shows the service's status and controls it:

- Opening Airhand starts the service. When you choose **Quit Airhand** in the tray menu, the tray waits for the service to stop. If it can't confirm that the service stopped, Airhand warns you that the computer may still be controlled remotely
- **Start with Windows** (Settings → General, on by default): the service starts at boot, so the computer can be controlled before anyone signs in, and the tray icon appears after signing in (without opening the window). Disabling Airhand under Startup apps in Task Manager only keeps the tray from opening after sign-in (the service still starts at boot), and the switch in Settings doesn't follow it: turn Start with Windows off and on again in Settings to bring it back
- **With Start with Windows off**, remote control is available only while Airhand is running in the current user's tray. Closing the main window or locking the screen doesn't close the tray. After sign-out or shutdown (including Windows Fast Startup), you need to open Airhand again before even a paired device can connect
- The service maintains `%ProgramData%\Airhand\host\config.toml`. Stop sharing before editing it as administrator. See [Configuration file](#configuration-file)
- [Uninstalling](#uninstalling) removes the app, service and startup entry. You can choose whether to keep the host settings and pairings.
- **Virtual display driver**: install on demand; see [Virtual display](#virtual-display).

### Just for me

- The host runs inside the tray process: after **Quit Airhand** the computer can't be controlled, but it keeps running when the main window is closed, the same as when installed for all users. Share this device says "Installed just for you"
- **Start at login** (Settings → General, on by default): Airhand starts in the tray by itself after you sign in. If you disabled Airhand under Startup apps in Task Manager, the switch in Settings doesn't follow it: turn it off and on again in Settings to bring it back
- The tray maintains `%LOCALAPPDATA%\Airhand\host\config.toml`. Quit Airhand before [editing it](#configuration-file)
- Uninstalling and upgrading work the same as for all users (see [Uninstalling](#uninstalling))
- If someone else then installs Airhand for all users, the copy installed just for you stops running (two hosts would run at the same time) and no longer starts when you sign in, and asks whether to uninstall it. This also happens while it's running: its host stops as soon as it notices

### Virtual display

The **virtual display driver** comes from the open-source [Virtual Display Driver](https://github.com/VirtualDrivers/Virtual-Display-Driver) project (MIT license). It stays disabled and shows nothing until the host needs it for one of these features:

- **Remote control with the monitor switched off**: many monitors (DisplayPort ones especially) disappear from Windows when switched off, leaving no desktop to capture. With the driver, whenever a controller is connected and no monitor is on the desktop (switched off, unplugged, or none at all), Airhand turns on a virtual display at the resolution of the monitor that was there; the controller's picture moves to it a few seconds later. It turns off again once a monitor is back, or 30 seconds after the last controller disconnects
- **Physical display isolation**: an optional [privacy method](#privacy-mode). Local monitors lose their signal and the local keyboard and mouse stop working. The privacy screen doesn't need the virtual display driver
- **[Multiple virtual displays](#multiple-virtual-displays)**: add monitors to a regular remote desktop, each with its own resolution, scale and position
- **[Wireless second display](#wireless-second-display)**: adds a monitor for the controller without turning off this computer's displays

On a computer with multiple GPUs, Airhand prefers a GPU that can encode AV1 in hardware, then HEVC, and lets the driver choose if neither works. When the host supports virtual displays, go to **Settings → Components → Virtual display GPU** to pick a GPU, **Automatic** or **Driver default**. Airhand saves the choice automatically and applies it the next time the virtual display is enabled, without interrupting the current session or changing which GPU drives a physical monitor.

Also, while a controller is connected Windows doesn't turn the screen off or go to sleep for lack of keyboard and mouse activity (this part doesn't need the driver): with the screen off the picture freezes, and on computers with Modern Standby, screen off means standby and the connection drops. Closing a laptop's lid or pressing the power button still puts it to sleep; to control a laptop with its lid closed, choose "Do nothing" under Power Options → Choose what closing the lid does.

- **Installing**: install Airhand for all users, then choose **Settings → Components → Virtual display · VDD**. Windows asks for administrator approval and may also ask about device software from "SignPath Foundation". Quit Airhand from the tray and reopen it afterwards.
- **Upgrading or removing**: close virtual displays and end display isolation first. Uninstalling Airhand disables and preserves the driver by default.
- If another program (Sunshine, for example) already installed a Virtual Display Driver on this computer, Airhand leaves it alone, and these features are unavailable
- The driver's settings are in `%ProgramData%\Airhand\VirtualDisplay`, maintained by Airhand

You can run `airhand.exe --controller` without installing it. For temporary sharing without another host or service, use `airhand.exe --host`. It uses the same per-user host directory as **Just for me**, not the executable's directory. It cannot control the secure desktop.

## Updates

In the installed app, builds configured with an update repository check GitHub Releases ([official releases](https://github.com/sqlpxc/airhand/releases)). See **Settings → General → Software updates**. These controls are not part of `--controller` mode. For mobile, see [Android](android.md#updates) and [iOS](ios.md#updates).

- **Channel**: **Stable** (the default) only updates to released versions; **Pre-release** also updates to versions being tested (`-rc.N`, marked Pre-release on GitHub): new features sooner, possibly unstable. Updates only go forward: switching from pre-release back to stable doesn't downgrade, you get the next stable version that's newer than yours
- **Check automatically** (on by default): a minute after starting, then every 6 hours; **Check for updates now** works any time. It uses GitHub's API without signing in (60 requests per hour per IP). If GitHub needs a proxy, set `HTTPS_PROXY`; on Windows the system proxy settings work too
- **Update proxy** (builds with an update public key): **GitHub (direct)** by default. If GitHub is unreachable, choose **GH-Proxy** (`https://gh-proxy.org/`) or a **Custom** HTTPS prefix. The proxy must accept both `https://api.github.com/…` and `https://github.com/…/releases/download/…` appended to the prefix. Checks, signed manifests and installer downloads go through it; release pages still open on GitHub. Use a service you trust: it can see your IP, version and platform, and may serve stale results or hide updates
- **When a new version is available**, check the tray menu or Software updates. Nothing installs automatically. Installing stops Airhand and interrupts current remote sessions
- **Installing**: builds with an update public key verify the publisher signature on `Airhand-update.json` and check the installer size and SHA-256, even when connecting directly. Missing or invalid manifests and mismatched installers stop the update. Builds without a key connect directly and use GitHub's SHA-256 (or `SHA256SUMS.txt`):
  - Windows: the installer runs in passive mode (a progress bar, no questions) and upgrades the existing installation the same way it was installed. Installed for all users, it needs administrator rights, so User Account Control asks (you can answer it remotely too); the tray reopens afterwards
  - macOS: the updater replaces `Airhand.app` and reopens it. If the app isn't writable, install it manually from the `.dmg`. Releases are ad-hoc signed; you may need to grant screen recording and Accessibility again in System Settings → Privacy & Security
  - Linux (deb): installed with `pkexec apt-get install` (a dialog asks for an administrator password), then Airhand reopens
  - Copies that can't update themselves (debug builds, not installed from a package): Update opens the release page to download it yourself
- The channel, proxy and automatic checks are saved as `update_channel`, `update_proxy` and `check_updates` in `config.toml` (shared by all accounts when installed for all users). Use **Settings → Storage & data → Clear cache** to remove stale, incomplete downloads
- Self-built clients do not check for updates by default. See [Building → Updates](building.md#updates)

## Configuration file

The native desktop controller and host do not share an identity. The host keeps a separate control code, private key, pairing state and certificate record for each relay address in `config.toml`, alongside machine-wide settings. The controller keeps its private key, saved devices, host keys, resume tokens, relay trust and default network route in `profile.dat`, one per signed-in user. Editing the host file does not edit that profile.

| System | Host: `config.toml` | Controller: `profile.dat` |
|---|---|---|
| Windows | All users: `%ProgramData%\Airhand\host\config.toml`; otherwise `%LOCALAPPDATA%\Airhand\host\config.toml` | `%LOCALAPPDATA%\Airhand\controller\profile.dat` |
| macOS | `~/Library/Application Support/Airhand/host/config.toml` | `~/Library/Application Support/Airhand/controller/profile.dat` |
| Linux | `$XDG_CONFIG_HOME/airhand/host/config.toml` | `$XDG_DATA_HOME/airhand/controller/profile.dat` |

On Linux, `$XDG_CONFIG_HOME` defaults to `~/.config` and `$XDG_DATA_HOME` to `~/.local/share`. The separate per-user `preferences/` directory holds `settings.json` and `window.json`. See [Storage and backups](storage.md#desktop) for all paths.

Open **Settings → Storage & data** to locate the folders, clear stale partial downloads, reset appearance or export a local diagnostic summary. **Export JSON** creates a plaintext device list containing private control codes, relay addresses and device preferences, **not** credentials, keys or trust records. Keep it private. **Import JSON** adds missing devices without replacing existing ones. You may need to pair again.

The desktop console and pairing window use the system's blur effect where available. On Windows 10 and Windows 11 21H2, they use an opaque gradient in the selected light or dark theme to avoid lag when dragging windows. The web console background follows the light or dark theme. Remote video and terminals stay opaque.

**Share through multiple relays**: in **Settings → Connections & servers**, add a relay, then choose **Share this device** on each relay that should accept connections. Verify the address and fingerprint before confirming. Adding a relay does not enable hosting. All relays are peers and register, reconnect and pair independently. Only a fresh host configuration starts with the build-time relay enabled. You can disable or remove any entry, including the last one.

For example, share the same computer on a home and an office relay. Family members only need the home relay and its codes; colleagues use the office relay and its codes. The relays do not need to communicate. **The same six digits can occur on different relays**. This separates connections and authorization, not the desktop itself: someone controlling it can see what's on screen.

**Stop sharing** ends incoming sessions and terminals on that relay only. Its identity, code and pairings are kept so the host can reclaim its code when re-enabled. Choose **Remove hosting** after stopping to delete that relay's host records. Machine settings such as view-only access, terminal permissions, privacy and screen locking apply across all relays.

The table below covers the **host's `config.toml`**:

| Key | Description |
|---|---|
| `[[relays]]` | One entry per address, up to 16. Set `server` (canonical `host:port`), `fingerprint` (lowercase SHA-256 hex or `""` for trust on first use), and `enabled` (whether to share). Use top-level `relays = []` for none |
| `relays.tofu` | The host's first-use certificate record for this address. Verify a new certificate independently before changing the pin |
| `autostart` | Windows: start with Windows, or when you sign in when installed just for you (under **Settings → General**). macOS: a record of Open at login; System Settings is what counts, so editing only this line has no effect. Without it, Open at login hasn't been turned on by default yet (see above) |
| `privacy_mode` | Windows, macOS: allow [privacy mode](#privacy-mode), `true` by default. `false` blocks both manual and automatic activation, overriding `privacy_on_start` |
| `privacy_on_start` | Windows, macOS: try to enable privacy mode when remote desktop control begins, `false` by default. Set together with `privacy_mode` under **Share this device** → Privacy mode |
| `privacy_saver` | Windows: `true` for the privacy screen, `false` for physical display isolation. Defaults to the privacy screen on Windows 10 2004 or later and isolation on earlier versions. Saved choices are preserved |
| `usb_keyboard_mouse` | Windows host: `true` by default to prefer USB HID. Set to `false` to skip attaching a virtual keyboard and mouse, including with the privacy screen |
| `privacy_saver_usb` | Windows privacy screen: only applies when `usb_keyboard_mouse` is on. `true` allows USB HID and local input when ready. Defaults to `false` (block local input). Doesn't affect physical display isolation |
| `virtual_display_gpu` | Windows: the GPU that renders the [virtual display](#virtual-display), selected under **Settings → Components**. Omit or leave blank for automatic selection. When editing by hand, put the full DXGI name (case-insensitive) before the first `[[relays]]`, e.g. `virtual_display_gpu = "NVIDIA GeForce RTX 4080"`. Set it to `"default"` to let the driver choose. If the name doesn't match, Airhand logs a warning and lets the driver choose |
| `lock_on_end` | Lock the screen when the remote control ends (see [Host](#host-default)): written when you switch **Lock the screen when remote control ends** in the tray menu or Share this device. Without it Airhand doesn't lock the screen (`false`) |
| `remote_terminal` | Allow the [remote terminal](#remote-terminal): written when you switch **Allow remote terminals** under **Share this device**. Without it, allowed (`true`) |
| `host_view_only` | Allow viewing only. Defaults to `false`. When on, overrides individual permissions such as `remote_terminal` |
| `terminal_shell` | The shell in the [remote terminal](#remote-terminal). On Windows a whole command line (for example `'"C:\Program Files\Git\bin\bash.exe" --login -i'`), on macOS / Linux the shell's path (for example `"/bin/zsh"`). Without it: PowerShell 7 (if installed) or Windows PowerShell on Windows, the signed-in user's own shell on macOS / Linux. Restart Airhand after changing it |
| `prevent_sleep` | macOS: prevent automatic sleeping (see "Lock screen and sleep" under [Host](#host-default)): written when you switch **Prevent automatic sleep** in the menu bar or Settings → General. On a power adapter the Mac then doesn't sleep when idle or with the lid closed. Without it the Mac sleeps as usual (`false`) |
| `pause_awdl` | macOS: pause AirDrop during remote control (see "Periodic stutter over Wi-Fi" under [Host](#host-default)): written when you switch **Pause AirDrop during remote control** in the menu bar or Settings → General. Without it nothing is paused (`false`). Setting it to `true` by hand doesn't install the helper; turn it on in Airhand |
| `update_channel` | The [update](#updates) channel: `"stable"` or `"prerelease"`, written when you switch it in Settings → General → Software updates. Without it, stable |
| `update_proxy` | HTTPS [update proxy](#updates) prefix, e.g. `"https://gh-proxy.org/"`. Empty or omitted means direct GitHub access. Only used by builds with an update public key |
| `check_updates` | Check for updates automatically, written when you switch it in Settings → General → Software updates. Without it, `true` |
| `wayland_mode` | Linux host: `"portal"` (ask each time, default), `"remember"` (save approvals), `"virtual"` / `"virtualremember"` (virtual monitor, ask / remember), or `"wlr"` (native sharing of all screens). Set before the first table and restart after manual edits. Portal tokens are stored in the corresponding pairing entries. Do not share your config file |
| `hw_encoder` | Linux: hardware encoder backend (`"auto"`, `"vaapi"`, `"nvenc"`, or `"software"`). Without it, `"auto"` (prefers the GPU driving the active display). Can also be overridden with `AIRHAND_HW_ENCODER`; restart Airhand after editing |
| `vaapi_device` | Linux: specific VA-API DRM render node (e.g. `"/dev/dri/renderD128"`). Without it, Airhand selects the display-owning non-NVIDIA render node. Can also be overridden with `AIRHAND_VAAPI_DEVICE`; restart Airhand after editing |
| `[relays.code]` | Control code assigned by this relay and its reclaim secret. Never copy them to another address |
| `[relays.host]` | Host identity (`key`), pairing code and pairing status on this relay. Removing the key changes the identity that controllers recognize |
| `[[relays.paired]]` | Controllers paired on this relay (public key, name, pairing time) |

To add a relay by hand, append a new entry. **Do not change an existing entry's address or copy its credentials**. For example:

```toml
[[relays]]
server = "office.example.com:4433"
fingerprint = ""
enabled = false
```

- Quit Airhand before editing the host configuration by hand. For an all-users Windows installation, stop sharing first and edit as administrator. Reopen Airhand to apply your changes.
- Protect both files. Windows uses DPAPI for the host's secrets (SYSTEM in service mode, otherwise the hosting user) and the current user's entire controller profile. On macOS and Linux private directories and files use modes `0700` and `0600`, not encryption. Don't share either file or commit it to source control. See [Security](security.md).
- If a profile cannot be read, check its ownership and permissions. Do not delete it as a troubleshooting step: losing the controller identity or remembered certificates can require pairing and verification again.

## Uninstalling

Removing the program and removing your controller identity are separate steps. **If you plan to reinstall, keep the profile.** To erase your identity, saved devices and trust history, quit all copies and review your own [controller directory](storage.md#desktop). Appearance settings live separately in `preferences/`. Don't delete the whole Airhand folder: it can also hold host or server data.

### Windows

Go to Windows **Settings → Apps → Airhand → Uninstall** and choose:

- **Reinstall later**: keep this computer's control code and pairings. Previously paired devices can reconnect after reinstalling under the same account and scope.
- **Delete this computer's host settings and pairings**: remove this installation's host configuration and privacy image. Pair again after reinstalling.

Both stop sharing, remove the program, service and startup entry, and keep personal device lists and preferences. If detected, Airhand's VDD, system-wide usbip-win2 and this installation's ConPTY add-on can be removed individually. They are kept by default and in silent or passive mode. Leave USB/IP installed if other applications need it.

An in-place upgrade preserves `config.toml`; see [Windows installation](#windows-installation).

### macOS

macOS apps have no uninstaller, and moving the app to the Trash only removes the program itself. Besides the program, Airhand leaves these behind on macOS (in the order they're removed):

| Item | Where | Notes |
|---|---|---|
| Incomplete file transfer | `.airhand-receive-<random ID>` in the selected folder, tracked by `controller/pending-receive-<random ID>` | Cancelling, quitting or uninstalling cleans up partial transfers and keeps completed items. After a forced quit, cleanup runs at the next launch. Reconnect any drive removed during a transfer first. |
| Helper that pauses AirDrop | `/Library/PrivilegedHelperTools/app.airhand.awdl`, `/Library/LaunchDaemons/app.airhand.awdl.plist` | Only there if you turned on **Pause AirDrop during remote control**. Owned by root, so removing it needs an administrator password: uninstalling from the menu asks for it. If `/Library/PrivilegedHelperTools` was created by the install (nothing from other programs is in it), it goes too. The `app.airhand.awdl` entry under System Settings → General → Login Items & Extensions → Allow in the Background is kept by macOS; it usually disappears once the files are gone, sometimes only after a restart |
| Airhand Microphone | Core Audio input device and its tap | Removed on quit. Startup and the uninstall menu also remove this user’s objects after a forced quit. |
| Open at login | System Settings → General → Login Items ("Login Items & Extensions" on some versions of macOS), under both "Open at Login" and "App Background Activity" | Has to be unregistered by Airhand itself: if you delete the app first, a dead Airhand entry stays in both places |
| Permissions | System Settings → Privacy & Security: Screen & System Audio Recording, Accessibility and so on | Can only be cleared while the app is still there; once it's deleted macOS can't find it any more |
| Host configuration | `~/Library/Application Support/Airhand/host/` | Contains this Mac’s control code and host identity. The controller and preferences are separate |
| System caches | `app.airhand.desktop` entries in the system's cache and temporary directories (`getconf DARWIN_USER_CACHE_DIR`, `DARWIN_USER_TEMP_DIR`) | macOS may retain protected cache directories. Airhand's own cache is in `~/Library/Caches/Airhand/` |
| Crash reports | `~/Library/Logs/DiagnosticReports/airhand-*.ips`, `~/Library/Application Support/CrashReporter/airhand_*.plist` | Only there if Airhand has crashed |
| Menu bar icon settings | `~/Library/Preferences/app.airhand.desktop.plist` | macOS stores the icon position and visibility here. If you hid the icon, it may stay hidden after reinstalling |

**Uninstalling from the menu**: choose **Uninstall Airhand…**. Use **Uninstall and Keep Pairings** if you want previously paired devices to reconnect after reinstalling, or **Uninstall and Delete Host Settings** to require new pairings. Both keep personal device lists and preferences. Review the result before emptying the Trash.

**Uninstalling by hand**: if Airhand won't open, or you'd rather do it yourself. The first two steps have to come before the app is deleted, **in this order**.

1. In Airhand's **Settings → General**, turn off **Start at login**, then choose **Quit Airhand** from the menu bar icon's menu.
2. Open Terminal and clear the permissions (only Airhand's):

   ```bash
   tccutil reset All app.airhand.desktop
   ```

   If it says `No such bundle identifier`, check that the current app is still installed. See “Already deleted the app” below.
3. If Airhand was force-quit during a transfer, reconnect the destination drive and reopen the app once to clean up, then quit. Keep completed files.
4. Move `Airhand.app` to the Trash. In Finder, review the items above and remove only those you no longer need. Removing `host/config.toml` loses this Mac's host identity. Do not remove the parent `Airhand` directory.

   If you turned on **Pause AirDrop during remote control**, also remove its helper (this needs an administrator password; on `bootout` it resumes AWDL if it had paused it, then exits; the last line only removes the directory if it's empty):

   ```bash
   sudo launchctl bootout system/app.airhand.awdl
   sudo rm -f /Library/LaunchDaemons/app.airhand.awdl.plist /Library/PrivilegedHelperTools/app.airhand.awdl
   sudo rmdir /Library/PrivilegedHelperTools 2>/dev/null
   ```

**Check**: inspect the paths below and review Login Items and Privacy & Security in System Settings. Protected cache records may remain and `app.airhand.awdl` may need a restart to disappear.

```bash
ls -d ~/Library/Application\ Support/Airhand/host ~/Library/Preferences/app.airhand.desktop.plist /Applications/Airhand.app ~/Applications/Airhand.app 2>/dev/null
ls -d /Library/PrivilegedHelperTools/app.airhand.awdl /Library/LaunchDaemons/app.airhand.awdl.plist 2>/dev/null
find "$(getconf DARWIN_USER_CACHE_DIR)" "$(getconf DARWIN_USER_TEMP_DIR)" -maxdepth 1 -name '*app.airhand.desktop' 2>/dev/null
find ~/Library/Logs/DiagnosticReports ~/Library/Application\ Support/CrashReporter -maxdepth 1 -name 'airhand[-_]*' 2>/dev/null
```

**Already deleted the app** (without steps 1 and 2 first): put Airhand.app back where it was (for example drag it from the downloaded `.dmg` into the Applications folder again), open it, and start again from step 1. macOS still remembers the login item, and turning it off in Settings removes both entries, under "Open at Login" and "App Background Activity". If you'd rather not install it again, remove them by hand: select Airhand under "Open at Login" in Login Items and click "−", do the same in Privacy & Security → Screen & System Audio Recording / Accessibility, then follow steps 3 and 4.

**System records**:
- On macOS 26 and later, the list of apps allowed in the menu bar (System Settings → Menu Bar → Allow in the Menu Bar) may still show Airhand. The system keeps that list in a protected file and offers no way to remove a single app from it; you can only reset the whole list as described below. It's only a record and does nothing if you leave it; if you install Airhand again and had turned it off there before, its icon won't appear in the menu bar until you turn it back on there.

**Resetting the menu bar app list** (optional, macOS 26 and later): the list is the `trackedApplications` entry in `~/Library/Group Containers/group.com.apple.controlcenter/Library/Preferences/group.com.apple.controlcenter.plist`. Once that entry is deleted and you've logged out and back in, the list is empty; apps with a menu bar icon are added again as they run, and deleted apps don't come back. This isn't something Apple provides, it edits the system's own file, and **it clears the choices for every app in the list**: menu bar icons you turned off will show up again, and you'll have to turn them off again in System Settings → Menu Bar.

1. Give Terminal Full Disk Access: turn on Terminal in System Settings → Privacy & Security → Full Disk Access (if it isn't listed, click "+" and add Applications → Utilities → Terminal), then quit Terminal and open it again. The file is in a protected directory and can't be read or changed without this.
2. Quit System Settings, then in Terminal back the file up and delete the entry:

   ```bash
   cd ~/Library/Group\ Containers/group.com.apple.controlcenter/Library/Preferences
   cp group.com.apple.controlcenter.plist ~/group.com.apple.controlcenter.plist.bak
   defaults delete "$PWD/group.com.apple.controlcenter.plist" trackedApplications
   ```

   Delete it with `defaults` rather than editing the file: the system's preferences service still has it cached, and an edited file may get the old contents written back.
3. Log out and back in (or restart), then have a look at System Settings → Menu Bar.
4. Turn Terminal off again under Full Disk Access.

To get the old list back: in a Terminal with Full Disk Access, run `defaults import ~/Library/Group\ Containers/group.com.apple.controlcenter/Library/Preferences/group.com.apple.controlcenter.plist ~/group.com.apple.controlcenter.plist.bak`, then log out and back in.

### Linux

Quit Airhand and use `sudo apt remove airhand` to remove the Debian package. This removes the program, launcher and icons, not personal files. Disable Start at login before uninstalling if you don't want it to resume after reinstallation. Review the [XDG directories](storage.md#desktop) separately, especially `host/` and `controller/`, before removing any data. PipeWire releases the virtual microphone on exit; FUSE clipboard mounts normally unmount then too.

### Android

Uninstall the app in the system: the settings, saved devices and this phone's control code are all in the app's private directory, which the system deletes (see [Android → Where the data is stored](android.md#where-the-data-is-stored)); the accessibility service used for remote control goes with the app.

## Controller

In the native desktop app, enter the other device’s six-digit control code under **Quick connect**, select **Control** and click **Connect** or press Enter. For an existing device, select it under **My devices**. Other actions include **View only**, [Files](#file-manager), [Extend display](#wireless-second-display), [Remote app](#remote-app) and [Terminal](#remote-terminal). Each session opens in its own window. Closing the session window disconnects that session, not sessions on other devices. A [detached terminal](#remote-terminal) can keep running.

To view multiple monitors on one device, use the [display controls](#multiple-displays) in its session window.

**First connection**: enter the host’s pairing code in the session window. For a computer, find it under **Share this device**; for a phone, open the sharing screen. If the saved identity changes, stop and check with the owner independently. Only after verifying the change should you remove a stale device record and pair again.

**View only**: watch and listen without sending input, syncing the clipboard, forwarding peripherals or requesting privacy mode. Use the toolbar to switch from control to viewing. To resume interaction, choose **Take control** and confirm. Input stays off until the host grants access. A host can enforce viewing only. Wayland may require fresh local approval.

**My devices** saves each device by relay address **and** code. Open sessions can still save device details when the main window is closed. Viewing the list does not start a session. Select an entry to rename or remove it and set preferences for future connections. Available status depends on the relay connection and reconnect token; an unknown status does not mean the device is offline. Selecting an offline device can wait for it to return.

Opening the same desktop and mode again focuses the existing session. A view-only request never selects an interactive window. Terminals and remote apps can have separate windows. Paired devices may offer lock, restart, shutdown or Android’s power menu; verify the target before confirming. During a session use the identity panel to compare safety codes with the host.

### Desktop connections and session tools

Set new window defaults in **Settings → Sessions**. Override any of them under **My devices → Controls**. For example, turn clipboard sync off globally and enable it only for a home PC. **Default · Off** tracks future changes; selecting **Off** explicitly does not. **Use all defaults** removes only this group of overrides, not quality, privacy or sound settings.

Quick connect also uses the matching saved device when you enter its code or LAN address. Each new window takes a snapshot. Changing these options in the toolbar does not update the defaults. Terminals, remote apps and extended displays don't use this group of settings.

- **Open in fullscreen** (off by default): enter once when the first control or view-only picture reaches the active window. Exiting, refocusing or reconnecting won't trigger it again.
- **Sync clipboard** (on by default): requires a control grant and a live picture. Use **More** to turn it off for this session. View-only sessions never read or write the clipboard.
- **System shortcuts** (Windows controller): **Off**, **Fullscreen** only or **Focused** (default, including windowed mode). Each display window uses its own fullscreen state. A temporary change under **Keys** does not affect mappings or manual shortcut buttons.
  - While the keyboard button shows **Active**, the remote receives `Alt+Tab`, `Alt+Shift+Tab`, `Alt+F4`, `Alt+Space`, `Win+D/E/R/I/V/Tab/Space`, `Win+Arrow`, `Win+Shift+Left/Right` and `Win+Ctrl+Left/Right`. With Ctrl / ⌘ swapped, `Win+Left/Right` sends `Ctrl+Left/Right` to a Mac. `Win+L` and `Ctrl+Alt+Del` stay local.
  - Esc pauses forwarding; click the picture to resume. Opening a menu or leaving the window releases capture. In **Focused** mode, clicking back into the remote picture from your local desktop restores capture. If **Local** appears, reselect a mode in the keyboard panel to retry. Selecting a mode closes the panel and returns to the picture.
- **macOS controller**: System shortcuts are **Off** by default. Select **Fullscreen** or **Focused** to ask macOS to yield symbolic shortcuts such as ⌘ Space to the remote picture. This is a system group, not the Windows list. Universal Access shortcuts stay local; macOS or application menus may reserve other combinations. If needed, open **Accessibility** from the keyboard panel, grant Airhand access and reselect the mode. Esc pauses capture; click the picture to resume. Manual shortcut buttons need no local Accessibility permission.
- **Linux controller**: System shortcuts default to **Off**. **Fullscreen** or **Focused** requests keyboard capture on X11 or shortcut inhibition for this window on native Wayland. Your desktop may ask permission or retain some keys. **Waiting** is not a grant. If unavailable, use the buttons or select the mode again to retry. Esc pauses capture; click the picture to resume. XWayland cannot take over the compositor's shortcuts.
- In a separate display window, the keyboard icon pauses or resumes capture in that window only. Change the session policy in the main window.
- **Mouse mode**: Auto (default), Desktop or Game. A saved Game preference waits for a click in a controllable picture before locking the mouse. Esc releases it and switches this window to Desktop.

- **Relay servers**: click the name or address at the top right to check status or switch the **Quick connect** relay. Quick connect also has a dropdown when there are alternatives. Switching clears the entered control code without changing saved devices, local sharing or active sessions. On a device page, the menu lists the device's relay separately from the Quick connect selection.
- **Settings → Connections & servers**: also accessible via **Manage relays…** in the top-right menu. To add a relay, enter `host:port`, an optional name and certificate fingerprint. Removing a controller entry retains its trust history and saved devices.
- `--controller` only manages the current user's controller. To change incoming access, run the host and use the sharing controls for that relay. On all-users Windows installations, wait for the service to confirm changes. See [Configuration file](#configuration-file).
- **Fingerprint**: verify the 64 hex digits from the relay log. With no pin, the first certificate is remembered and a different one is refused later. See [Configuration file](#configuration-file).
- **Floating toolbar**: drag the six dots to move the toolbar, or click them to choose an edge. In the session window, the horizontal toolbar shows video resolution, connection type, frame rate and round-trip latency. On the left or right, it shows just frame rate and latency. Unpin the toolbar to collapse it to a short handle when the pointer leaves. Hover over or click the handle to reveal the controls. Pinning, collapsing and moving the toolbar do not resize the picture. F11 toggles fullscreen.
- **Quality & display**: click **Quality** on the toolbar to adjust resolution, frame rate, bitrate, codec and local zoom. Drag to preview the bitrate cap, then release to apply it. Use the arrow keys for finer adjustments. After trying a preset, choose **Custom** to restore your last manual settings for this session. Click a dimmed codec to see why it is unavailable.
- **Keys → Custom shortcuts & mappings**: while controlling a desktop, select **Global** or **This device** and click **Add**. Record or type the keys, e.g. `F8` as the trigger and `Ctrl+Shift+Esc` as the target. Type combinations intercepted by the OS manually. Leave the trigger blank for a button only. Each list supports up to 24 entries. Reorder, edit, disable or pin up to two favorites on a wide horizontal toolbar. Editing an inherited list creates a device override. **Restore global shortcuts** removes that override. Mappings only apply to focused remote control views. Esc and F11 are reserved and cannot be triggers.
- **Network & performance**: click the FPS / latency area (or waveform icon in narrow windows) to see the last 30 seconds of RTT, jitter, incoming media rate and available direct / relay probes. Impaired frames include frames delayed by retransmission or skipped on decode, not the packet loss rate. Expand **Frame details & clock sync** for per-stream timings and counts. Unavailable readings show `—`.
- **More** holds clipboard, device forwarding, OBS output, annotation and other available tools. Close ordinary panels with ×, Esc or a click outside; the dismissing click stays local. Closing **More** or switching windows releases held keys, unlocks the mouse and stops gamepad forwarding. When annotating or forwarding a device, use the stop controls instead.
- **More → Devices & output** shows why a gamepad, microphone or camera is temporarily unavailable. Follow the instructions on the **remote computer**. When the host reports that the device is available again, turn forwarding back on, or select **Retry** where offered. Forwarding never restarts automatically. View-only sessions and unsupported hosts do not show these controls.
- **Windows controllers**: while capture is active, the focused desktop or separate display window forwards Win+D/E/R/Tab, Alt+Tab, Alt+Shift+Tab, Alt+F4 and Alt+Space. To switch local windows, press Esc to pause forwarding before using Alt+Tab. Click the remote picture or refocus it to resume. Forwarding stops on focus loss, in view-only mode or on disconnect. Win alone, Win+L and Ctrl+Alt+Delete stay local.
- For a Windows lock screen requiring Ctrl+Alt+Delete, use the keyboard panel's shortcut rather than pressing the local system keys. This requires an [all-users host](#windows-installation) and an active USB HID keyboard (usbip-win2). Software input and privacy mode blocking local input cannot send it.
- **Network route** in **Settings → Connections & servers → Default network route** is saved on the controller for new connections and reconnects, without interrupting current sessions. **Automatic** (default) compares latency and favors direct when close. **Prefer direct** uses a stable direct path for video and audio even when the relay is faster, falling back if it drops. **Relay only** skips candidate exchange and hole punching entirely. Even on direct, the relay carries a copy of control messages.
- **Direct / Relay** refers to the actual video and audio path. A successful hole punch does not guarantee that media will use it. The [web console](deploy.md#web-console-docker) measures the path from its server, not your browser.

### Browser sessions

In the web console, use **Connect to another device** or **Recent connections**. A remote desktop opens in a tab, not a native session window. The page's recent list is cleared on reload. Pairing uses the web service's identity. You can drag tabs to reorder them, close a tab to disconnect or use the multi-screen overview. Some browser shortcuts remain local.

- Toolbar (like an address bar): remote name, control code, frame rate / bitrate / latency, encoder; displays ([Multiple displays](#multiple-displays)), **Quality**, shortcuts, clipboard (two-way sync / type as keystrokes), sound (mute / A/V sync), microphone (only when the remote computer can take it, see [Microphone](#microphone) below), privacy mode (Windows and Mac hosts only, see [Privacy mode](#privacy-mode) below), mouse (see [Mouse](#mouse) below), view style (fit window / actual size / local zoom), fullscreen, disconnect
- Scroll style: when the picture at actual size exceeds the window, choose one in the View style menu. The setting is saved on this computer and applies to all sessions
  - **Auto scroll** (default): the picture scrolls according to the pointer's relative position in the window
  - **Scrollbar**: scroll with the scrollbars only. Hover over the vertical scrollbar and use the mouse wheel to move up or down; hover over the horizontal scrollbar to move left or right
  - **Edge scroll**: the picture scrolls while the pointer stays near an edge, faster closer to the edge
- **If the Windows lock screen asks you to press Ctrl+Alt+Delete**, choose **Send shortcut → Ctrl + Alt + Del** in the toolbar. On a Windows controller, pressing the keys opens the local security screen even in fullscreen. The host needs [Airhand installed for all users](#windows-installation) and an active USB HID keyboard (requires usbip-win2). The shortcut won't work with software input or while privacy mode blocks local input.
- **Send shortcut → Swap Ctrl and ⌘ Command**: When controlling a Windows desktop from a Mac, turn this on to copy and paste with ⌘C and ⌘V (sent as Ctrl+C and Ctrl+V) and use Control as the Win key. When controlling a Mac, the same switch sends Ctrl+C as ⌘C and the Win key as Control. Menu shortcuts are unchanged. The browser forgets this setting on refresh.
- **Floating toolbar**: in a window or in fullscreen, hover over or tap the short line at the center of the top edge of the picture. Move away to hide the toolbar. Click the pin to keep it visible without resizing the picture; click again to restore auto-hide. Use the position button next to the pin or **Settings → General → Floating toolbar position** to choose the top, bottom, left or right edge. The console remembers both choices across remote desktops and separate display windows. Terminal windows have their own tab strip and status bar.
- In fullscreen the tab bar is hidden. Keyboard Lock requires browser support and can only capture system shortcuts in fullscreen
- **Playing games**: on a native desktop controller, choose **Auto** or **Game** on the toolbar under **Mouse**. See [Mouse](#mouse).
- Network hiccups reconnect automatically. If the user at the host disconnects you, the console says so and doesn't reconnect
- If the remote computer goes offline (shut down, asleep, network gone), the console shows "Waiting for the remote computer to come back" and reconnects as soon as it's back with its old code. It doesn't keep retrying in the meantime, and the server doesn't mistake the reconnects for code guessing
- A phone needs no one to tap anything once you're paired; it shows a notification with your device's name and the safety code when you connect. With a phone, the shortcut menu holds system actions such as Back, Home and notifications

### Video quality

In the native app, edit **Video → Advanced** before connecting. Custom bitrates range from 0.5 to 100 Mbps, with up to three decimal places. Click **Quality** on the toolbar to change only the current session. The web console uses the **Quality & bandwidth** panel. Presets range from Data saver to Original. The resolution cap, frame rate, bitrate, codec and adaptive bitrate can be adjusted separately.

**Desktop, web, Android phones and TVs, iPhones and iPads prefer RIV by default.** An explicit preference takes priority. The native desktop controller falls back to H.264 if the requested codec is unavailable. Web and mobile auto selection uses the first mutually supported format in this order: RIV, AV1, HEVC, H.264. The session shows the actual codec.

**True color 4:4:4**: for small colored text and fine lines, select this option manually in the codec controls. Each pixel has its own color samples, so red strokes don't have to share color with a white background. Compression is still lossy. For best results use native resolution and 1:1 display. Requires a Windows or Linux host and a desktop or web console that can decode AV1 High. No AV1-capable GPU is required. Software encoding usually takes more CPU and bandwidth; switch back to regular AV1, HEVC or H.264 for smoother motion.

**RIV**: Windows, macOS and Linux hosts favor lossless desktop updates and send nothing for unchanged frames. A moving window can be encoded separately, for example when watching a video next to a document. Detection is heuristic and the entire screen can switch to lossy video when the lossless update exceeds its budget. Lossless refers to the picture after scaling and color conversion. The video layer is negotiated separately in AV1, HEVC, H.264 order. Without a shared video codec the session stays lossless (`Lossless`), which may use more bandwidth and reduce frame rates during motion.

Phone hosts send motion as full-screen video without window detection, and try a lossless update once the picture settles if bandwidth and memory allow. All viewers of one phone share the intersection of their video capabilities. Different outer codec requests use a common H.264 stream.

**Desktop stream resolution**: new connections default to **Quality → Resolution → Auto**. When controlling or viewing a single monitor, Airhand adjusts the stream after you finish resizing the window, up to the quality cap (1080p for Balanced). Stitched monitors, extended displays and remote apps don't follow the window. Choose **720p / 1080p / 1440p / 4K** for a fixed cap or **Native** for no cap. The **Original** preset selects **Native**.

**Desktop display zoom**: under **Quality → Display zoom**, choose:

- **Fit** (default): scales the entire picture to fit without changing its aspect ratio.
- **Actual size**: maps each received pixel to one physical pixel. Smaller pictures stay centered. For larger pictures, move the pointer toward a window edge to pan. Move closer to go faster or away to stop. **Auto** keeps the quality cap but stops reducing the stream to fit the window. To request the host's full resolution as well, set **Resolution** to **Native**.

**Browser view style menu**: the following scaling and enhancement settings apply to the web console. Choose **Original** quality and **Fit window (keep stream resolution)** to fit a high-resolution stream in a small window. The browser remembers the selected view style until you refresh or close the page.

- **Fit window** (default): when the window is smaller than the remote screen, the host scales the picture to the displayed size to avoid scaling twice and save bandwidth. If you drag the window border, the resolution changes once you stop.
- **Fit window (keep stream resolution)**: the controller scales the entire picture to fit without stretching or scrollbars. Resizing the window doesn't change the stream resolution. This can use more bandwidth and decoding power than the default. Second display sessions already work this way, so they don't list this option separately.
- **Actual size (1:1)**: each received pixel maps to one local display pixel. If the picture exceeds the window, the scroll styles above apply.
- **Zoom to 50%, 75% or 150%–400%**: shrink or enlarge the picture locally by a fixed factor. Switching zoom levels keeps the center of the visible picture in view. Use the scrollbars if the picture still exceeds the window. As with 1:1, the window doesn't limit the stream resolution.

When the remote screen is larger than the requested resolution, the host scales it on the GPU when possible to keep latency low. CPU scaling is an automatic fallback.

QUIC retransmits lost video packets. If a frame takes too long, the host resumes from a reference frame already at the controller or sends a keyframe.

**Browser enhancement**: Off / Low / Medium / High, off by default. When shrinking to fit the window or displaying at 50% or 75%, the controller automatically uses Lanczos3 resampling to reduce jagged edges on text and thin lines. Turn on Enhance to sharpen text after downscaling. When enlarging to fit the window, Enhance uses Catmull-Rom upscaling before sharpening. At 1:1 and fixed zoom levels above 100%, it sharpens the original picture only. Stronger settings can make compression artifacts more visible, so try Low at low bitrates.

This processing runs locally without changing stream resolution or using more bandwidth. The setting applies to all connections, but overview thumbnails are skipped. If WebGL2 is unavailable, the controller uses the browser's high-quality scaling without sharpening.

### Screen annotations

In a supported **single-display control** session in the native desktop app, open **More → Annotate screen**. You see a local preview as you drag. Only the completed stroke is sent when you release the mouse. Losing focus ends annotation. Switch from stitched mode to one display first.

From the web console, connect to a Windows, macOS or Linux (X11) desktop. Click the pencil **Annotate screen** beside **Quality**. Choose the pen, line, arrow, rectangle or ellipse and drag on the picture. You see a local preview as you drag. Release to show the mark on the host's screen. For arrows, drag from the tail to the point you want to highlight.

- Change the color or stroke width, or move the toolbar to the opposite edge. **Ctrl+Z** (**⌘Z** on Mac) undoes the last stroke. The trash button clears this session's marks.
- Drawing won't send clicks to the host. The person at the host can still use the windows underneath. Marks stay in place when windows move and don't modify files. Each stroke stays on the display it started on, including in separate display windows.
- Click **End annotation** or press **Esc** to clear the marks and resume control. During a drag, the first **Esc** cancels just that stroke. Switching displays, switching to view only or disconnecting also clears the marks.

Annotations aren't available in view only, privacy mode, remote apps or second display sessions. If the pencil is missing, check that the host desktop is supported.

### Mouse

On a **native desktop controller**, open **Mouse** on the remote control toolbar. Hover over a mode to preview what it does.

- **Auto (default)** normally uses the host's cursor shape with local movement. Click the picture to allow automatic locking. If a game hides the cursor while you hold a mouse button (for example, turning the camera with the right button in World of Warcraft), the pointer locks immediately. With no buttons down, it takes about 300 ms of sustained motion while the cursor stays hidden. When the cursor returns, the pointer is released once all buttons are up.
- **Desktop** uses only the local system pointer and absolute positions. Hiding the remote cursor or dragging a window never locks or hides your pointer. Airhand doesn't ask the host to add a cursor, but it can't remove one already embedded in the picture by the host OS.
- **Game** locks the mouse for relative movement and hides the local pointer. The host decides where and when the cursor appears. Use this for Mac or Wayland hosts, or games that don't hide the cursor.

**Esc** or switching windows releases the pointer immediately. **Auto** needs another click on the picture before it can lock again. **Game** exits to **Desktop**. Native Wayland controllers request an in-video cursor in Auto; the local pointer may also be visible. After selecting Game, move the pointer over the picture. The compositor must support pointer constraints and relative pointers.

The **web console** has three modes in its mouse menu:

- **Auto** (default): follows this computer's pointer, so the remote cursor is wherever you point, with no delay. When the remote computer hides its cursor (holding the right button to turn the camera in World of Warcraft, first-person games), the local pointer is locked to the picture and the mouse sends "how far it moved" instead, so it never stops at the edge of the screen; it's freed again when the remote cursor comes back (if a mouse button is held, once you let go, so turning the camera is never cut off halfway)
- **Desktop**: always follows this computer's pointer and never locks it. Use it when a program on the remote computer hides the cursor but shouldn't lock the mouse: videos, drawing, some design software
- **Game**: the local pointer stays locked and the mouse always sends "how far it moved"; the remote computer draws its own cursor into the picture, so what you see is exactly where its cursor is. Turning the camera and clicking the game's interface need no switching, and the pointer is locked only once (the browser's "press Esc to show your cursor" notice appears only then). The cursor arrives with the picture, a round trip behind your hand, and a low frame rate makes it less smooth, so a 60 fps quality setting works better. Also the mode to use when the remote computer is a Mac (it can't report a hidden cursor) or the game doesn't hide the cursor

While the pointer is locked, **hold Esc** (about a second) to free the mouse (in fullscreen the keyboard is locked, so a short Esc still goes to the remote computer, where games need it). In Auto mode it then won't lock by itself until your next click; in Game mode the mouse isn't sent to the remote computer until you click the picture again (a hint at the bottom says so), and that click only locks the pointer, it isn't sent, so nothing gets clicked in the game by accident. **Ctrl+Alt+Shift+M** switches Game mode on and off (off goes back to the mode you had before).

**Show my cursor when the picture has one** (in the mouse menu, on by default): a Windows host draws its cursor straight into the picture while a window is being dragged or resized. On: this computer's cursor stays visible and follows your hand with no delay, next to the (slightly slower) one in the picture. Off: only the one in the picture is shown. Either way the mouse keeps working by position and isn't locked. Not used in Game mode. Applies to all connections and is remembered on this computer.

### Windows virtual display settings

Install Airhand for all users with the [virtual display driver](#virtual-display) on the Windows host. In a session, choose **Virtual display** on the web toolbar, **Virtual display settings** on the main Android phone/tablet menu, or **Virtual display settings** in the iPhone/iPad session menu.

- **Desktop resolution** defaults to the host primary display. **Follow this screen** uses the controller screen’s pixel dimensions and orientation. **Custom** offers scaled presets or manual width and height (320–8192 each, at most 8192 × 4320 pixels total). Video quality limits only affect the stream.
- **Windows display scale** starts as close as possible to the host primary display’s scale before switching, or Windows’ recommendation if the primary scale is unknown. Choose the recommended value or 100%, 125%, 150%, 175% or 200% to resize text and controls independently of local zoom. Available steps depend on Windows and the resolution. Per-display scaling may be unavailable, especially with custom system scaling. Check the actual values reported in the menu.
- Choose **Apply to virtual display**. In a desktop session you can do this before enabling [physical display isolation](#privacy-mode). The same settings apply when filling in for a missing monitor. This does not enable privacy, modify physical displays or change the privacy screen. Active virtual displays try to switch in place. A headless display may briefly disconnect to add a new size. **Airhand won’t remove an isolated display to resize it**: a size missing from the driver’s list takes effect next time you enable isolation in this session. Turning isolation off makes the local desktop visible again.
- The web console remembers the resolution and Windows scale until you refresh or close the page. To reset, choose **Match host primary display** for both settings and apply.
- Viewers and controllers sharing a display cannot make changes. Automatic restore waits for exclusive control and doesn’t turn on privacy mode. A [wireless second display](#wireless-second-display) doesn’t use these desktop preferences. Choose its resolution before connecting; you can adjust Windows scale separately in the session.

#### Multiple virtual displays

Connect to a Windows **Remote desktop** from the **web console**. Physical monitors can stay on and privacy mode isn’t required. The host needs the [virtual display driver](#virtual-display) (MttVDD 26.12.3 or later).

1. Choose **Virtual display → Add virtual display** on the toolbar. Select each display in the list to set its dimensions, Windows scale and position. For example, put a `1080 × 1920` portrait display to the right of a `2560 × 1440` display. You can add 1–4 displays, 320–8192 pixels per side, with a combined limit of 8192 × 4320 pixels.
2. Choose **Apply layout**. Each display is attached to the outer edge of the desktop in list order. With no physical displays the first virtual one becomes primary. These are separate monitors on one Windows desktop, so you can drag windows between them. Use the [display menu](#multiple-displays) to switch, open separate windows or view up to four physical and virtual displays together.
3. To remove one, select it, remove it and apply. **Remove all and use auto** clears the layout and restores the single-display behavior above. Displays are removed when control ends, with a grace period for reconnecting after a network outage. The web console remembers the layout until you refresh the page.

Adding or removing displays or introducing a new size may briefly pause video. For **physical display isolation**, apply the layout before enabling isolation. Changes that require restarting the driver wait until isolation ends; **ending isolation makes physical displays visible again**. Viewers, multiple controllers sharing the desktop and sessions using the privacy screen cannot change the layout. Remove manually added displays before using a wireless second display.

### Wireless second display

Use a phone, tablet or another computer as an extra monitor. The computer's main screen, keyboard and mouse keep working, and each screen can show different windows.

1. **On the host computer**, keep the main monitor on. On Windows install Airhand for all users with the [virtual display driver](#virtual-display). Macs need no extra driver. Linux and mobile hosts don't offer this feature.
2. Choose **Extend display** on the connection page of the phone, tablet, desktop or web console. **Match this screen** uses the controller's pixel dimensions and defaults to **Auto-rotate**. You can also lock it to **Landscape** or **Portrait**. **Custom** offers both orientations at native resolution and smaller sizes with the same aspect ratio, or you can enter a width and height. For example, a `1080 × 2400` phone offers `2400 × 1080`, `1600 × 720` and their portrait equivalents. The resolution limit under Quality affects the video stream, not the size of the display.
3. Under **Second display position**, choose **Left**, **Right** (default), **Above** or **Below** to match where the device sits. If the computer has several monitors, the new display touches the outermost one on that side.
4. Enter the computer's control code or choose **Extend display** from a saved computer's menu. Pair the first time. After a few seconds you may see an empty desktop. Drag a window past the corresponding edge with the computer's mouse. On Windows you can also move a window with `Win + Shift + ←/→`.

**Move or rotate while connected**: use the desktop session tools, the web toolbar or the mobile session menu to change the position or rotate the display. Rotation swaps width and height, not the chosen side. The picture may pause briefly and windows may move. For fine alignment use the host’s display settings.

This session shows only the new display. Controllers using the same resolution can share it. Additional controllers use the existing position. Position and orientation are locked while sharing. The display goes away when the last controller disconnects. To change the long or short edge length, disconnect all second display sessions and connect at the new size. Automatic reconnects use the last confirmed size and position. Privacy mode ends the extension, except for the Windows privacy screen, which requires disconnecting the extension first. **Disconnecting still respects the host's lock-on-end setting**.

### Multiple displays

On a multi-monitor host, click **Displays** on the native toolbar to select a single display or **Stitch displays** to see up to four at once. Under **View in separate window**, open each display, move the windows to different local monitors and press **F11** in each. The session window keeps the stitched view. No additional connection or pairing is needed.

**Dragging between displays**: Hold a remote window's title bar or a desktop icon, drag it into the picture in another window of the same session, then release. Keep the pointer unlocked; select **Mouse → Desktop** if it locks automatically. In the browser, use the toolbar to make the destination window fullscreen. Native Wayland windows cannot determine each other's positions, so drag within a single stitched view instead.

In the browser, choose a monitor or **Show all displays at once** in the display menu. The controller arranges the pictures according to their positions on the host and maps the pointer to the display under it.

- Each display has its own video stream, bitrate control and loss recovery. Quality settings apply to each, so showing two displays can take roughly twice the bandwidth
- Up to 4 displays at once (a phone only has one)
- Plugging displays in and out on the remote computer is followed: a display that goes away disappears, and a new one is added while showing all displays
- In the browser, fullscreen, actual size (1:1, scrollable) and the overview thumbnails all work as usual; Enhance processes each display separately

**Browser pop-outs**: click the button next to a display in the browser’s display menu to move it to a separate window. The main window keeps the remaining displays. Use the pop-out toolbar to enter fullscreen or return the display. Closing the pop-out also returns it.

- No extra connection: it's the same connection, that display's stream is just drawn in another window, so the bandwidth is the same as showing several displays at once
- With a single display shown you can still put another one in its own window (that adds a stream); at least one display stays in the main window
- The mouse and keyboard control the display in whichever window they're in; quality, sound, shortcuts and so on are in the main window's toolbar
- In a browser, allow pop-ups for the site

### Pasting screenshots and images

With clipboard sync on, take a screenshot **to the clipboard** or use **Copy image** after connecting. Between desktop apps (Windows, macOS and Linux/X11), the image transfers as soon as you copy it. Once it arrives, paste it directly into a chat, document or image editor. Copying a PNG in a file manager still copies **the file**, not its pixels.

Images are sent as lossless PNGs (up to 32 MiB encoded, 16,384 pixels per side and 64 MiB of RGBA pixels). The relay's file limit also applies when there is no direct connection. For larger images, save and copy the file instead. The web console and phones receive `clipboard.png` as a file rather than syncing a bitmap.

### File manager

Use a Windows or macOS desktop build with file manager support on both computers. Choose **Files** in **Quick connect** or **My devices**. From a desktop session, choose **Files → Open file manager**. Pair when prompted. The file window uses a separate connection without desktop video, audio or clipboard sync.

1. Browse the local computer on the left and the remote computer on the right. Double-click a folder to open it or use the up arrow to go back. Open a shared folder before transferring anything. The list of shared folders itself is read-only.
2. Open the source and destination folders. Select one or more items and choose **Upload** or **Download**. You can also drag between panes or drop files from Explorer or Finder into the right pane. Each queued transfer keeps the destination selected at submission.
3. Use the folder-plus button to create a folder or select one item and use the pencil to rename it. Renames never replace existing items. Transfers give conflicting names a numbered suffix.
4. The queue runs in order and shows progress, speed, estimated time remaining and a cancel button. Cancelling removes the unfinished item and preserves completed top-level items. With resume support on both computers, keep the window open. Transfers resume only if the same authenticated host, signed-in account and receiver process still have the required checkpoints. Folder creation and rename requests never replay.

**Host permissions**. Under **Share this device → Access & privacy**, turn off **Allow file manager** (on by default) to end file sessions and block new ones. Clipboard transfers have a separate switch. **Allow viewing only** also blocks file sessions. The Windows service uses the signed-in user's permissions. macOS may ask for access to individual folders.

Remote browsing is limited to accessible Desktop, Downloads, Documents, Pictures, Music, Movies and Videos directories in the signed-in user’s home. Hidden items, links and redirected folders may be unavailable.

**Automatic segmentation**. Update both desktop apps to use the existing relay’s advertised stream limit. No relay changes or manual splitting are required. The queue shows the route and segment size. At 50 MiB per stream, the relay carries a 120 MiB file in segments of 50, 50 and 20 MiB. Updated peers use a continuous stream over a direct connection. If it drops, the receiver requests relay-sized segments starting at the last byte offset it reached. The receiver saves one verified file. If the relay also advertises a [batch limit](deploy.md#segmented-large-transfers), the selection must fit that limit. If the relay disables file transfers, use a direct connection. Clipboard pastes retain their original batch limit.

**Resume and verification**. With both apps updated, the receiver retains partial data on the selected disk and checks the source and previously listed subfolders before resuming. If files were added, removed or changed, or a receipt expired, check the destination and select the remaining items again. Hashing can take longer than 30 minutes while the source continues to report progress. After writing each file, it reads the file back and compares its SHA-256 digest with the sender's before publishing it. If the source changes or verification fails, check the source and select it again. Legacy mode uses the previous workflow without automatic resume.

**Retries and adaptive pacing**. On transient connection errors or a busy peer, a transfer can retry up to three times in the same session after delays of 0.5, 1 and 2 seconds. You can retry a failed transfer from the queue. Congestion temporarily slows file writes and the limit lifts as the connection recovers. Reopen the transfer if you close the window, quit either app or pair again. Checkpoints expire after 24 hours and do not survive an app restart.

### Copying and pasting files

New native desktop control windows **default to clipboard sync on**. Toggle it directly in **More → Sync clipboard**. Once control is granted and the picture is live, new copies of text, images and files sync both ways, including copies made in other apps. Switching to a different Airhand window, entering **View only** or disconnecting stops sync. Returning to an interactive session uses that window's switch setting; turning it off keeps it off even on reconnect.

**Toolbar → Files** is available when both computers run Windows or macOS. Click the two-way arrow in a live desktop control session with clipboard sync enabled.

- **Send**. Click **Choose files…** or **Choose folders…** to select one or more local items. On a Windows host, press Ctrl+V in the destination folder in File Explorer. On a Mac host, choose **Receive files to…** from the remote Airhand menu bar and select a folder. File contents start moving when the host reads them.
- **Receive**. Copy files or folders on the remote computer, open **Files**, check the selection and click **Save files to…**. Choose a local folder. Each top-level item appears once complete. Name conflicts get a numbered suffix. Cancelling removes unfinished items and keeps completed ones.
- **Progress and cancellation**. Close the panel to work in the remote desktop and reopen it to check progress, speed and estimated time remaining or to cancel the transfer. Send progress measures bytes sent. Check the remote computer to confirm it saved the files. Empty files and folders have no bytes to track. You can stop sharing them after checking the destination. Avoid copying anything else, switching Airhand windows or turning off clipboard sync during a transfer.

**Paste once**: click the remote text field, then choose **More → Paste once**. It types only the text from your local clipboard, not images or files. It works with sync off and does not change the sync setting.

**Between two remote computers**: use the native app on A to control B and C with sync enabled in both windows. Copy files or folders on B, switch to C and open **More → Clipboard** within two minutes. Verify the source and selection, choose **Copy files here**, then paste in the destination folder on C. Switching windows alone never sends the list to C. Bytes stream on demand from B through A to C without staging full files on A. Each hop enforces its own relay limit. Stay in the destination session, keep both connections open and don't turn off sync or switch to view only until finished. Text and bitmap copies aren't forwarded across sessions.

- Copying only sends a list; the transfer starts when you paste, and the progress bar and Cancel button are the pasting file manager's own. Nothing is transferred if you copy and never paste
- While the two ends have a direct path (see [How it works → Direct path](architecture.md#direct-path)) any size goes. When everything has to go through the relay server, one paste is limited to what the server allows (50 MiB by default, see `AIRHAND_MAX_FILE_SIZE` in the deployment guide), and you're told when it's over
- Files changed after you copied them can't be transferred: copy them again
- Shortcuts and symbolic links inside a folder don't bring along what they point to
- **Web console**: press Ctrl+V (⌘V on a Mac) on the remote screen to paste files copied locally, or drop files and folders on it. When the other side copies files a banner appears above the picture: click **Download** to fetch them (Chrome / Edge let you pick a folder to save into)
- **Android**: files copied on the other side go on the phone's clipboard, so you can paste them in other apps, and the notification can **Save to Downloads** (the only way for folders). To send files from the phone, use **Share → Send to the other device** in a file manager or the gallery, then paste on the other side
- **Receiving on a Mac**: after copying files remotely, choose **Receive files…** in the session tools or use the Airhand menu bar item. Select a folder. Each top-level item appears once complete. Name conflicts get a numbered suffix. Files copied locally on a Mac can be pasted in the other device’s file manager.

See [Known limitations](limitations.md) for the details.

### Play remote sound when connecting

On desktop, go to **Quick connect → Connection preferences → Network & audio** and set **Local audio** to **Play** (default) or **Mute**. For a saved device, select it under **My devices** and open **Device preferences → Network & audio**. The controller saves your choice in `profile.dat`. In the browser, use **Settings → General → Play remote sound when connecting**.

Click the speaker on the desktop toolbar to toggle local playback for the current session, including reconnects. Remote apps still start with sound off. This setting doesn't change the host's speakers or turn on microphone forwarding.

In the **web console**, use **Sound → A/V sync** when watching videos. This delays the picture to match the audio and can make controls feel slower.

### Mute host speakers

On desktop, open **More → Devices & output → Mute host speakers**. On the web, choose **Sound → Mute host speakers**. On a phone or TV, use the session menu. Leave **Play remote sound** on to listen on your device only. Turning off playback or switching tabs won’t turn the host’s speakers back on.

**To mute a specific computer automatically**, open the device's **Controls and privacy** and enable **Mute host speakers** (off by default). On Android phones tap **⋮**; on iPhone or iPad long-press the device. In the web console, use **Recent connections**. Reloading the page clears this preference. It applies to new remote desktop control sessions only, not view-only, remote app, extended display or terminal sessions. Reconnects use the current session’s setting. Toggling mute in a session doesn’t change the saved preference.

Available with Windows 11 (build 20348 or later), macOS and Linux hosts, not in view-only or application sessions or on mobile hosts. It mutes the default output without changing the volume. If several controllers request mute, the original mute state is restored when the last one turns it off or disconnects.

**Sound may play briefly when connecting or reconnecting.** The controller waits for the host to report support before requesting mute. Before playing audio, check that the host mute switch is on and no error is shown. [Device limitations](limitations.md#general)

### Airhand Screen for OBS

On a native **Windows or Linux controller**, you can send the remote picture to OBS on **this computer**:

1. Check the local USB/IP driver: [usbip-win2](#windows-installation) on Windows, or `vhci-hcd` and `uvcvideo` with USB/IP attach permissions on Linux.
2. In a **Control** or **View only** session, wait for the picture. Choose **More → Devices & output → Output to OBS**, then confirm **Start output**.
3. In OBS, add a video capture device and select **Airhand Screen**. When done, choose **Stop output** in Airhand or disconnect.

This local USB/IP device provides **only the first video stream (stream 0)**, not a stitched view. While in use it may require reading frames back from the GPU. **Other local apps with camera access can also read the picture**, even when Airhand is in the background. To send a local webcam in the opposite direction, use [Airhand Camera](#usb-video).

### USB video

On a Windows controller, choose **More → Devices & output → Forward camera** in a live control session. In the web console, use the camera button in a secure browser context with WebCodecs. Allow camera access if prompted. On the host, choose **Airhand Camera** in the app that needs video.

The Windows controller opens the first camera only while the remote app reads the virtual device. Forwarding is off by default and stops when the session loses focus or disconnects. Other applications with camera access on the host may also read the device. Enable the microphone separately for sound.

Install the driver **on the host**: usbip-win2 for Windows, or `vhci-hcd`, `uvcvideo` and USB/IP attach privileges for Linux. The unprivileged `uinput` backend cannot attach cameras.

### Microphone

On desktop click the **microphone** next to the speaker to open **More**, then choose **Devices & output → Forward mic** to send your default recording device to a remote meeting or voice app. The panel shows when a driver is missing or the microphone is in use. Forwarding is off by default. Click the toolbar microphone again to stop, or switch away from the session window. In the web console, use the microphone button. Allow access when the operating system or browser asks.

On [Android phones and tablets](android.md#remote-screen) and [iPhone or iPad](ios.md#remote-screen), open **Media → Audio** in the session menu and allow microphone access when prompted. Backgrounding the app, switching to view only or losing the connection turns forwarding off. Mobile hosts cannot receive a forwarded microphone.

- **Windows hosts** plug in **Airhand Microphone** through the same usbip-win2 driver as [gamepads](#gamepads). Install the driver on the host under [Settings → Components](#local-components). Forwarding requires no administrator rights or sound settings changes. It's plugged in when you first turn on forwarding and is ready about a second later (about 6 s the very first time on a computer, while Windows sets it up). Turning forwarding off or switching to another connection doesn't unplug it, so a meeting app that chose it doesn't switch to the remote computer's own microphone: it just records silence. It's unplugged when you disconnect (30 s after a dropped connection that doesn't come back)
- In programs on the remote computer, choose "Microphone (Airhand Microphone)" as the recording device, or make it the default under Sound settings → Input there, so programs that use the default microphone (such as Windows voice typing, Win+H) hear you directly. Windows remembers it, so the choice sticks the next time it's plugged in
- One controller at a time. If the microphone is busy, wait for the other controller to release it.
- **macOS 14.2+ and Linux with PipeWire** publish **Airhand Microphone** when forwarding starts. Choose it as the input in the remote app. macOS may ask for permission for that app to record system audio. Turning forwarding off or disconnecting removes the device. PipeWire also removes it when Airhand exits. After a forced quit on Mac, reopening Airhand or choosing **Uninstall Airhand…** cleans up any leftover device and tap.

### Privacy mode

Privacy mode hides the desktop locally and by default blocks the host keyboard and mouse while you keep controlling the computer. Linux and mobile hosts don't offer this switch.

**For a specific computer from this controller**, open the device's **Controls and privacy → Privacy on connect** (off by default). On Android tap **⋮**; on iPhone or iPad long-press the device. In the web console, use **Recent connections**. Like the device list, this preference lasts only until you reload the page.

New remote desktop connections will request privacy mode using the host's chosen method. If you turn it off during a session, reconnecting won't request it again, but the next new session will. Turning off this preference doesn't override automatic activation on the host.

On the **Windows or Mac host**, go to **Share this device → Privacy mode**:

- **Manual** (default): accepts per-device requests from the controller. You can also use the toolbar shield → **Privacy mode**. On a phone, tap the thin line at the edge of the picture and choose **Privacy mode**.
- **On desktop connection**: the host tries once when the first remote desktop controller confirms the connection. If you turn it off, joining from another device or reconnecting within the 30-second grace period won't turn it back on. Disconnect all remote desktop sessions normally and the next connection will try again.
- **Disallow**: turns privacy mode off immediately and prevents controllers from turning it on. Switching between manual and automatic leaves the current state unchanged.

View only, wireless display, remote app and remote terminal sessions don't trigger automatic activation. It won't disconnect an existing wireless display. **Automatic activation can fail**: a missing driver, missing permission or the desktop state may leave the screen visible without preventing the connection. Wait until the controller reports that privacy mode is on before doing anything sensitive.

On the **Windows host**, choose **Share this device → Privacy method**. Changes apply the next time you turn privacy mode on, without restarting Airhand:

- **Privacy screen** (default on Windows 10 2004 or later, no driver required): enable it on the unlocked desktop. A black window covers each monitor while you keep seeing the original desktop, without switching displays or changing resolution, refresh rate or layout. Disconnect any wireless display extensions first. **The lock screen and UAC secure desktop aren't covered**. The pointer and some system windows may also be visible. If Windows can't exclude the cover from capture, Airhand reports a failure rather than switching to a virtual display.
- **Physical display isolation** (default on earlier versions of Windows) requires Airhand installed for all users with the [virtual display driver](#virtual-display). The desktop moves to a virtual display. Local monitors lose their signal, hiding even the lock screen, UAC prompts and pointer. Switching takes a few seconds and may move windows.
- With **Prefer USB HID keyboard and mouse** enabled (requires usbip-win2) and Privacy screen selected, you can check **Allow USB HID keyboard and mouse with the privacy screen**. Windows input hooks can't tell virtual USB devices from local hardware. Once USB is ready, **the screen stays covered but the local keyboard and mouse also work**, and controllers see a warning. While USB is unavailable, waiting for reconnect or on the secure desktop, Airhand blocks local input and uses software input instead. Leave this unchecked if local input must stay blocked.
- With Privacy screen selected, use **Choose image** (PNG, JPEG or WebP, up to 32 MB). The image is centered and scaled to fit, with black behind transparent areas and in the margins. **Remove image** restores plain black. Airhand saves a local copy as `privacy.png` next to the host's `config.toml`, shared across accounts for all-users installations. A missing or corrupt image falls back to black. Windows removes the windows and input hooks if Airhand quits or crashes.

**Mac hosts** require Accessibility permission for Airhand; otherwise the switch is disabled. You keep seeing and controlling the Mac's own displays, unchanged. At the Mac they go fully black (the backlight stays on), with a black window over each of them as well. The keyboard, mouse and trackpad (media keys and gestures included) are blocked. For what it can't block, see [Known limitations](limitations.md#macos).

**On both systems**:

- One switch per computer: several connected controllers see the same state, and any of them can turn it off
- **Turns off by itself** when the remote control ends (right away when you disconnect; after 30 seconds if your connection dropped and didn't come back). By default the remote monitors come back without Airhand locking the screen. If **Lock the screen when remote control ends** is on at the remote computer, Airhand locks the screen first (see [Host](#host-default)). When a connection drops and comes back, the console asks for privacy mode as part of reconnecting, so the remote screen doesn't show in between
- If the controller goes away without disconnecting (Airhand swiped away on the phone, for example), the remote computer notices the connection is gone after about 10 seconds. Then a key press or a click at the remote computer ends it right away instead of after 30 seconds; a press before it noticed counts too
- Someone at the remote computer can end it by disconnecting that computer from the network and pressing a key once the session has dropped, or by restarting it (on Windows Airhand restores the monitors when it starts; on a Mac they come back as soon as Airhand quits)

### Gamepads

Gamepads connected to the computer or phone you control from (Xbox, PlayStation, Switch Pro, the built-in pad of a handheld…) are plugged into the remote computer as wired **Xbox 360 controllers**: games see a real USB gamepad (XInput, DirectInput, Windows.Gaming.Input, SDL, Steam, evdev), and when a game makes it vibrate, your gamepad vibrates. Availability depends on the controller and host.

- **Windows hosts** (x64 Windows 10 1903 or later): install [usbip-win2](https://github.com/vadimgrn/usbip-win2) under [Settings → Components](#local-components). Installing or removing this shared system driver requires administrator approval and may briefly disconnect USB devices. Restarting Windows afterwards is recommended. Using the driver does not require administrator rights.
- **Linux hosts** use the kernel's `vhci-hcd` when Airhand runs as root, otherwise `uinput`: Airhand needs access to `/dev/uinput`. Steam's controller rules (`steam-devices`) already grant it to the user at the seat; otherwise add a udev rule:
  ```bash
  echo 'KERNEL=="uinput", SUBSYSTEM=="misc", TAG+="uaccess", OPTIONS+="static_node=uinput"' | sudo tee /etc/udev/rules.d/60-airhand-uinput.rules
  sudo udevadm control --reload && sudo udevadm trigger --name-match=uinput
  ```
- **macOS, Android and iOS hosts** can't take gamepads (macOS has no way for an app to plug in a virtual gamepad)
- **Native desktop controllers**: choose **More → Devices & output → Forward gamepad**. Windows uses XInput, macOS uses GameController and Linux uses SDL2. Esc or losing focus stops forwarding
- **Web console**: press a gamepad button first so the browser can detect it. The toolbar lists devices and forwards them to the active tab
- **Android**: menu → **Keyboard & input** → **Gamepads**. On a TV, gamepads are sent too (play the computer's games on the TV); press **Select + Start** on the gamepad to open the menu, where the gamepad navigates as usual
- **iPhone / iPad**: menu → **Gamepads**
- **On-screen gamepad** (Android, iPhone / iPad): game keys can have gamepad buttons and sticks (the Gamepad (Xbox) template is a whole Xbox 360 controller). They count as one more gamepad of the phone: plugged in with its own number the first time you press one, unplugged when you turn game keys off or switch to a layout without them. When a game makes it vibrate, the phone vibrates (not if Vibrate on press is off in the layout). The switch above covers it too. See [Android → Game keys](android.md#game-keys)
- Up to four gamepads per controller. Buttons map by position (A at the bottom, as on an Xbox pad), whatever the labels on yours. When a gamepad is unplugged here, the remote one is unplugged too. If the connection drops, the remote gamepads stay plugged for 30 seconds so a reconnect doesn't make the game see them disconnect; disconnecting unplugs them right away

### Remote app

From the desktop or web console, control **one already-open window** on a Windows host. The host needs Windows 10 (1903 or later) or 11 with Windows Graphics Capture support. Both installation types work. Sign in to Windows and unlock the host desktop first. Window capture runs as the signed-in user even with an all-users installation.

1. Select **Remote app** when connecting by code or opening a saved Windows device. Enter the pairing code when prompted.
2. Search by window title and select a result. If needed, open the app on the host and select **Refresh**.
3. The native session has its own window. Click the picture or use **Activate** before typing. Use **Restore** for a minimized app or **Choose window** to switch. If supported, **Resize remote window to this viewport** requests an actual size change on the host.
4. In the browser, **Open in a new window** uses a pop-up. If blocked, the session stays in a tab. Disconnect the Airhand session to leave the program running; clicking **× inside the remote app** may close it on the host.

An app session starts without streaming the desktop. It sends the list of window titles and sizes, then captures only the selected window, even if covered. You can restore a minimized remote window. Closing it, locking Windows or reconnecting requires a fresh selection, never a fallback to the desktop. Separate menus, dialogs and new windows aren't part of the picture; try selecting a titled dialog separately. Capture-protected windows may be unavailable or black.

**This is a viewing mode, not an access restriction.** The app still runs on the remote PC and shares its mouse, keyboard and foreground focus. If Windows denies activation, ask the host user to bring the window forward. System audio, clipboard sync and virtual peripherals are off for app sessions. Only pair with controllers you trust to access the whole device.

### Remote terminal

Choose **Terminal** when connecting by code or opening a saved computer. The native desktop app opens a separate, tabbed terminal window. No screen capture or video encoding is needed, so command-line sessions use little bandwidth and do not wake the remote display.

- The terminal runs as the **signed-in user** on the remote computer, just like a terminal they open themselves (same `PATH`, home directory and settings): PowerShell 7 (if installed) or Windows PowerShell on Windows, their usual shell on macOS / Linux (as a login shell, so `~/.zprofile` and `~/.bash_profile` are read). To use another shell, set `terminal_shell` in the remote `config.toml` (see [Configuration file](#configuration-file)). When Airhand is installed for all users on Windows, the host is a system service (SYSTEM): it starts a helper process as the signed-in user to run the terminal, so it can't open one while nobody is signed in
- Authentication is the same as for remote control. Turning off **Allow remote terminals** under **Share this device** on the host ends existing terminals and refuses new ones
- **Desktop tabs**: click **+ New terminal** or press Ctrl+Shift+T (also Ctrl+Shift+N) for up to eight tabs per window. Click a tab or use Ctrl+Tab / Ctrl+Shift+Tab to cycle. A green dot marks new output. Double-click a tab or press Ctrl+Shift+R to rename it for this window. Switching preserves each shell and scroll position. On macOS use ⌘ instead of Ctrl for creating, renaming, resizing text and ending terminals
- **Terminal input**: when the desktop terminal has focus, Tab and Shift+Tab go to the remote program for completion or reverse navigation. In rename and confirmation dialogs, Tab moves focus locally. F11 alone toggles fullscreen; combinations such as Ctrl+F11 go to the remote program
- **Copy and paste**: drag to select in the native terminal and copy with Ctrl+Shift+C or ⌘C on macOS. Ctrl+C still interrupts. Hold Shift to select or scroll local history when a program handles the mouse. Paste with **Paste**, Ctrl+Shift+V or ⌘V on macOS. In the web console, Ctrl+V (⌘V) or right-click pastes
- **Disconnect without stopping work**: close the window or click **Disconnect** at the top right. All programs keep running. Reopen Terminal from the same controller to resume a single detached terminal automatically. If there are several, pick one by number, resume all if they fit, or start a new one. Use **Resume** in the tab strip to return to the remaining ones. Network drops trigger automatic reconnection for each tab. The host keeps the latest 1 MiB of output per terminal in memory; older output can't be replayed
- **View and adjust**: click the connection status at the bottom to verify the safety code. Use the font buttons or Ctrl with `+`, `-` or `0` to enlarge, shrink or reset the text. Click **Latest** or press Shift+End to return from scrollback
- **End just the current terminal**: choose **End terminal** at the bottom right or press Ctrl+Shift+E. Check the terminal number before confirming with Ctrl+Shift+Enter, or cancel with Esc. The final output stays available until you choose **Close tab** or press Ctrl+Shift+W
- **View on the host**: under **Share this device → Local terminals**, find a connected or background terminal by device, endpoint and number. The tray menu also links to **Local terminals** while shells are running. **View output** is read-only and does not resize the terminal. Closing the viewer keeps programs running
- **Other ways to end a terminal**: exit the shell with `exit`, or choose **End terminal** in the host viewer and confirm. Disconnecting all controllers on the host, changing its control code, turning off remote terminals or quitting Airhand on the host also ends the terminals. They don't survive a host restart
- A phone can't host a terminal, but it can open one on a computer, as described below
- With a lot of output (say, `cat` on a big file) the remote side only sends as much as the console has shown, so nothing piles up and Ctrl+C takes effect right away

**From a phone (Android / iOS)**: on the Remote tab, tap **Terminal** before entering the control code. In My devices, tapping a computer's name opens its desktop. For a terminal, tap the terminal icon next to the computer or choose **More → Open terminal**. The terminal opens in a native full-screen view:

- Tap **+** to open an independent shell (up to 8 per computer). Tap a tab to switch, hold it to rename, or use Ctrl+Tab / Ctrl+Shift+Tab on a physical keyboard. A green dot means new output. Switching keeps each tab's running programs and scroll position
- Tap the terminal to bring up the keyboard; Chinese and other input methods work as usual (the text being composed shows above the key bar). The key bar has Esc, Tab, ⇧Tab, Ctrl, Alt, the arrows, ^C, Home / End, PgUp / PgDn, a few symbols and F1–F12; Ctrl and Alt apply to the next key, tap twice to lock (Ctrl then `c` on the keyboard is Ctrl+C). A hardware keyboard works directly
- The keyboard doesn't resize the terminal: it covers the bottom and the terminal shifts up so the line with the cursor stays visible above it. Programs like claude or codex don't redraw every time the keyboard comes and goes
- Swipe, use an external mouse wheel or scroll with two fingers on a trackpad to see earlier output. Programs that request mouse input (such as Pi in fullscreen mode) receive wheel events; other full-screen programs receive arrow keys. Pinch to change the text size (remembered), long-press (or **Copy text** in the menu) for a page with the recent output where you can select part of it or copy it all. Paste is on the key bar and in the menu
- Back keeps the connection open. Use the home cards to switch computers. **Disconnect and keep all terminals** in the menu or **Disconnect** on the home card detaches all tabs on that computer. They resume automatically next time. **End terminal** ends only the selected tab

## Language

The desktop app and tray support **English** and **Simplified Chinese**. Choose the language and theme (light, dark or system) or enable **Reduce motion** in **Settings → General**. The native app saves these choices in [preferences/settings.json](storage.md#desktop) for each user, even on all-users Windows installations.

Notices and errors from the other computer or the server are sent as message types, not text, so they always appear in **your** language. Logs (client and server) are always in English.
