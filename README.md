<p align="center"><img src="assets/icon.svg" width="96" alt="Airhand"></p>

<h1 align="center">Airhand</h1>

<p align="center"><b>High-performance, low-latency remote desktop</b><br>QUIC transport · hardware encoding and decoding · up to 120 fps<br>Windows · macOS · Linux · Android · iOS · browser</p>

<p align="center"><b>English</b> · <a href="README.zh-CN.md">简体中文</a></p>

---

Airhand is a **high-performance, low-latency** remote desktop: the screen is encoded on the GPU (AV1 / HEVC / H.264) at up to 120 fps and sent over QUIC; when the network slows down it skips to the latest frame instead of letting lag pile up; and the mouse pointer is drawn locally, so it moves without delay.

The same program is both the **host** (the device being controlled) and the **controller** (the device you control it from). On a LAN, enter the host's **IP:port** or scan its QR code on a phone. No Internet or relay required. Across networks, use a 6-digit **control code** with your own **relay server**.

Join the [Airhand Discord community](https://discord.gg/HJrPpkHB92) to share tips, ask questions or report issues.

> [!IMPORTANT]
> **Before installing [Airhand 0.6](https://github.com/sqlpxc/airhand/releases), we recommend [backing up your data](docs/storage.md) and [uninstalling the previous version](docs/usage.md#uninstalling).** On Android and iOS, deleting the app also removes your settings, saved devices and control codes.
>
> Test 0.6 release candidates in a separate environment. They don't support migrating older settings.

> [!NOTE]
> [Protocol v10](docs/development.md#protocol-versions) is still in development. Build the relay, clients and web service from the same revision.

## Performance

Every stage from capture to display is built for low latency:

- **Hardware encoding and decoding**: the host encodes on the GPU (Windows Media Foundation NVENC / Quick Sync / AMF, macOS VideoToolbox, Linux GStreamer VA-API / NVENC, Android MediaCodec) in low-latency mode without B-frames. The native desktop player uses Media Foundation, VideoToolbox or GStreamer, with software fallbacks. Browsers use WebCodecs
- **Video codecs**: desktop, web, Android (including TV) and iOS controllers prefer **RIV** by default. You can also select another mutually supported format. [Video quality](docs/usage.md#video-quality)
- **[RIV Hybrid](https://github.com/sqlpxc/riv)**: desktop hosts can encode motion in a separate AV1, HEVC or H.264 window while keeping nearby text lossless. Phone hosts reuse the system video encoder and can refine still images losslessly within budget
- **No lag build-up**: the host limits the bytes in flight (≈ bitrate × (RTT + 50 ms)) and skips to the latest frame on a slow network; the bitrate follows the measured queueing delay and bandwidth on every acknowledgement, backing off within a few hundred milliseconds and recovering gradually
- **Direct path**: bidirectional hole punching and IPv4 / IPv6 mapping discovery. Choose Auto, Prefer direct or Relay only. Session statistics show the current media path. If the direct path drops, the relay takes over
- **QUIC + BBR**: BBR congestion control is steadier than Cubic on lossy networks such as Wi-Fi or long-distance links; control messages, audio and video are queued separately, so mouse input and pings never wait behind a large frame; the relay only forwards bytes and never parses the video
- **Loss doesn't stall the picture**: each frame travels on its own QUIC stream, so a lost packet only holds up that frame. A frame that keeps not arriving is abandoned (no more retransmitting stale data) and the encoder continues from a long-term reference frame the controller already has (reference invalidation) instead of sending a large keyframe (Windows H.264, NVIDIA AV1; other encoders send a keyframe)
- **Native playback**: each display has its own decoder. On supported hardware, frames stay on the GPU through presentation with D3D11, Metal or X11 GLMemory. [Playback paths and measurements](docs/native-playback.md)
- **Game input**: native Windows, macOS and Linux controllers can lock the pointer for relative motion on request. Windows controllers also forward selected system shortcuts automatically while an interactive remote desktop has focus. Esc or focus loss releases capture. [Details](docs/usage.md#mouse)
- **Low bandwidth**: once the screen stops changing and the last frame has been refined, an idle desktop uses almost no video bandwidth

See [How it works → Video](docs/architecture.md#video) for details.

## Features

- **Windows system service**: the lock screen, the sign-in screen and UAC prompts can be seen and controlled, and the computer can be reached after boot, before anyone signs in
- **Works with the monitor off** (Windows): when the host's monitor is switched off (or there's none), a virtual display fills in automatically; while a controller is connected the screen doesn't turn off and the computer doesn't sleep. On a Mac the same goes for a closed laptop lid (on a power adapter) or a Mac mini with no display
- **Smooth on a Mac's Wi-Fi** (macOS): AirDrop's Wi-Fi peer-to-peer link (AWDL) keeps borrowing a Mac's wireless card, which makes remote control over Wi-Fi stutter now and then. The controller says so when it happens, and an option in the menu pauses AWDL while a remote session runs on Wi-Fi (as host or controller) and resumes it afterwards
- **[Wireless second display](docs/usage.md#wireless-second-display)** (Windows, macOS): drag windows onto a phone, tablet or another computer while continuing to use the main screen. This extends the desktop rather than mirroring it
- **[Privacy mode](docs/usage.md#privacy-mode)** (Windows, macOS): hides the desktop locally and by default blocks the host keyboard and mouse until you disconnect, optionally locking the screen first. Windows 10 2004 and later default to a privacy screen that preserves your monitor layout and supports a custom image. Physical display isolation is also available
- **Fixed control codes**: they survive restarts, upgrades and even server restarts until you change them yourself
- **[Share through multiple relays](docs/usage.md#configuration-file)**: a computer, [Android phone](docs/android.md#phone-share-screen-be-controlled) or [iPhone/iPad](docs/ios.md#share) can be online on both home and office relays. Each has its own codes and pairings. Stop sharing on one without interrupting the other
- **Native desktop app**: manage sharing and saved devices in the GPUI main window, or run as a controller without sharing this computer. Each session opens in its own window. You can also open [one monitor in a separate window](docs/usage.md#multiple-displays) within the same session. Closing the main window doesn't stop open sessions from saving device details
- **Web console**: run the controller in Docker and use it from a browser, with tabs for several sessions and an overview of their screens. Nothing to install on the computer you control from
- **View only**: watch and listen without sending input or syncing the clipboard. Choose this when connecting; hosts can also enforce view-only access. [Details](docs/usage.md#controller)
- **Remote app**: choose an open window on a Windows host and control it in its own local window from the desktop or web console, without streaming the desktop. [Details](docs/usage.md#remote-app)
- **[File transfers](docs/usage.md#file-manager)** (Windows and macOS). Open the two-pane file manager from Quick connect or a saved device. Drag files and folders between computers without streaming the desktop or syncing the clipboard. Hosts can turn this off in sharing settings.
- **Remote terminal**: when you only want to run command-line programs such as `claude`, `codex` or `pi` on the other computer, open just a terminal there instead of the screen (Windows / macOS / Linux hosts, running as the signed-in user), from the desktop app or from a phone (Android / iOS): next to no bandwidth, and after a dropped connection you get the same terminal back with its programs still running. [Details](docs/usage.md#remote-terminal)
- **Android**: control computers and phones from a phone as a trackpad or touchscreen, or share your own screen to get help (a device needs the pairing code shown on the phone the first time, and you're notified whenever one connects); watch on a TV with the remote
- **iPhone / iPad**: the same remote control as on Android (trackpad / touch gestures, keyboard, mouse with pointer lock on iPad, game controls), or share the screen through the system screen broadcast (view only: iOS doesn't let apps be controlled)
- **Audio**: listen to the host's system sound over Opus. On desktop, control local playback and [mute the host speakers](docs/usage.md#mute-host-speakers) independently. Forward your microphone to meeting apps and voice typing on Windows, macOS 14.2+ and Linux (PipeWire) hosts. Choose **Airhand Microphone** in the remote app. [Details](docs/usage.md#microphone)
- **[Airhand Screen for OBS](docs/usage.md#airhand-screen-for-obs)**: manually enable the output in the native Windows or Linux session tools. Only stream 0 is available as a local USB/IP video device. It requires a driver and may involve GPU readback while in use
- **USB video**: forward a webcam from a Windows controller or the web console to the host as **Airhand Camera**. [Details](docs/usage.md#usb-video)
- **USB keyboard and mouse** (Windows): hosts with usbip-win2 use [airhand-dock](https://github.com/sqlpxc/airhand-dock) to plug in a virtual USB keyboard and mouse. Ordinary remote control still works without the driver. [Details](docs/usage.md#windows-installation)
- **Gamepads**: Windows, macOS, Linux, browser, Android and iOS controllers can forward gamepads to Windows and Linux hosts as wired Xbox 360 controllers with vibration through [airhand-dock](https://github.com/sqlpxc/airhand-dock). Install usbip-win2 on Windows hosts under [Settings → Components](docs/usage.md#local-components). [Details](docs/usage.md#gamepads)
- **Session tools**: native desktop control sessions sync new clipboard contents both ways by default. Transfer files and folders on paste, including between remote computers without staging them on the controller. Switch monitors or view up to four together, send shortcuts and adjust video quality
- **Secure by default**: sessions are end-to-end encrypted, so the relay server can't see the screen or keystrokes; the first connection needs the pairing code shown on the other computer’s sharing panel (it never goes through the server), and its identity is recognized afterwards; TLS 1.3 with certificate pinning, brute-force protection for control codes; the host always sees who is connected and can disconnect them with one click
- **Separate identities**: the host keeps its control code and pairings in `config.toml`. Each user's controller identity, trusted relays and saved devices live in `profile.dat`. See [configuration](docs/usage.md#configuration-file) and [uninstalling](docs/usage.md#uninstalling)
- **Automatic updates**: released builds check GitHub Releases for new versions, on the stable (default) or pre-release channel; computers download, verify and install them with one click (Windows, macOS, Linux), Android hands them to the system installer, iOS opens the download page. [Details](docs/usage.md#updates)
- **English and Chinese**: follows the system language; notices from the other computer and the server also appear in **your** language

## Platforms

| Platform | Host | Controller | Notes |
|---|:-:|:-:|---|
| Windows 10 / 11 | ✅ | ✅ | Standalone controller or installed app; installing for all users runs the host as a system service |
| macOS 13+ | ✅ | ✅ | The host needs the Screen & System Audio Recording and Accessibility permissions |
| Linux | ✅ | ✅ | [X11 and Wayland](docs/usage.md#host-default), optional login startup, portal approval recovery and separate headless desktops; GStreamer VA-API / NVENC with OpenH264 fallback |
| Android 7+ phones / tablets | ✅ | ✅ | Can only be watched until the accessibility service is turned on; the controller connects to one device at a time |
| Android TV / Google TV | — | View only | Operated entirely with the remote |
| iOS / iPadOS 17+ | View only | ✅ | Sharing uses the system screen broadcast; iOS doesn't allow controlling the device |
| Browser (web console) | — | ✅ | Chrome / Edge, Safari 16.4+, Firefox 130+ |

See [Known limitations](docs/limitations.md) for platform-specific caveats.

## How it works

**LAN**: the controller opens a single QUIC connection to the address shown by the host (UDP 4434 by default). Pairing, input, media, clipboard and files use that connection; there is no relay or relay fallback. The diagram below describes **control-code connections** instead:

```mermaid
flowchart LR
    host["Host<br>Windows / macOS / Linux / Android / iOS"]
    relay["Relay server<br>airhand-server (Docker)"]
    ctrl["Controller<br>desktop console / web console / Android / iOS"]
    host <-->|"QUIC · UDP 4433"| relay
    relay <-->|"QUIC · UDP 4433"| ctrl
    host -. "direct (when possible)" .- ctrl
```

The host connects to the relay server and gets a 6-digit control code; the controller uses that code to find it. The server only registers codes, pairs sessions and forwards bytes; sessions are end-to-end encrypted, so it can't see their content. Both the host and the controller connect out to the server, so neither needs an open port or a public IP. Once a session starts, the two ends also try to punch a direct path. If it works and its latency is comparable to or lower than the relay's, video and audio bypass the server. See [How it works](docs/architecture.md) for details.

## Quick start

### On a LAN (no deployment)

1. Enable **LAN sharing** on the host's sharing panel. Start an uninstalled desktop build with `airhand --host`. On mobile start screen capture or a system broadcast.
2. Enter the displayed address on the controller, e.g. `192.168.1.20:4434` or `[fd00::20]:4434`. On Tailscale or a similar virtual network, choose its CGNAT address, e.g. `100.101.102.103:4434`. Android phones and iPhones/iPads can also scan the QR code in LAN mode.
3. Enter the **LAN** pairing code the first time. The QR code contains only the address. See [LAN connections](docs/usage.md#lan-connections).

### Across networks with a control code

You need:

- A machine both sides can reach, with Docker and **UDP 4433** open
- Stable Rust, a C/C++ toolchain, CMake and Perl for the native desktop app. See [Building](docs/building.md#requirements) for platform and packaging tools

### 1. Deploy the relay server

```bash
git clone https://github.com/sqlpxc/airhand.git
cd airhand
docker compose up -d
docker compose logs airhand | grep fingerprint   # note the certificate's SHA-256 fingerprint
```

Keep `data/` private, back it up and preserve it across [upgrades](docs/deploy.md#images-and-upgrades). It holds the certificate, private key and control-code database. Clients pinned to this certificate will reject a replacement.

### 2. Build the client

From the repository root, build the native desktop app with the relay address and fingerprint from step 1. No web frontend build is needed.

Windows (PowerShell):

```powershell
$env:AIRHAND_SERVER    = "relay.example.com:4433"
$env:AIRHAND_SERVER_FP = "<fingerprint from step 1>"
cargo build --locked --release --manifest-path desktop/Cargo.toml
```

macOS / Linux:

```bash
export AIRHAND_SERVER=relay.example.com:4433
export AIRHAND_SERVER_FP="<fingerprint from step 1>"
cargo build --locked --release --manifest-path desktop/Cargo.toml
```

The executable is `desktop/target/release/airhand.exe` on Windows or `desktop/target/release/airhand` on macOS and Linux. **Uninstalled builds default to `--controller`**: no host starts. Use `--host` explicitly for in-process sharing as the signed-in user.

For a persistent host and tray, run the [native packaging command](docs/building.md#build) after compiling: `node packaging/windows/build.mjs` on Windows, `bash packaging/macos/build.sh` on macOS or `bash packaging/linux/build.sh` on Linux. Install the package from `dist/`. The installed app starts with hosting enabled; `--background` is for tray autostart. For the Android APK, see [Building → Android](docs/building.md#android-apk).

### 3. Connect

1. On the computer **to be controlled**, open the installed app or run the executable with `--host`. On Windows, control of the lock screen and UAC prompts requires an all-users installation. On macOS grant the requested permissions.
2. On the host, open **Share this device** to find its 6-digit **control code**. Share the **pairing code** only with someone you trust.
3. On **your** computer, launch Airhand with `--controller` to connect without starting a host. Use the same relay, enter the control code under **Quick connect**, select **Control** and click **Connect** or press Enter. Enter the pairing code in the session window when asked.

The full guide is in [Usage](docs/usage.md).

### Without installing a client: the web console

All browsers share the web console's controller identity. Restrict network access and set `AIRHAND_WEB_PASSWORD` in `web/.env` before exposing the port. From the repository root on a machine with Docker:

```bash
cd web
export AIRHAND_SERVER=relay.example.com:4433 AIRHAND_SERVER_FP="<fingerprint>"
docker compose up -d
```

The web console stores its data separately in `web/data/`. Open `http://localhost:8080` on that machine, or `https://<its address>:8080` from other computers. For `web/.env`, HTTPS and reverse proxies, see [Deployment → Web console](docs/deploy.md#web-console-docker).

## Documentation

| Document | Contents |
|---|---|
| [Usage](docs/usage.md) | Host, Windows installation, configuration file, uninstalling, console, quality, language |
| [Storage and backups](docs/storage.md) | Keeping codes and pairings when reinstalling, backing up devices and services |
| [Deployment](docs/deploy.md) | Relay server settings, web console, reverse proxies |
| [Android](docs/android.md) | Controlling from a phone, sharing the phone, gestures, TVs |
| [iOS](docs/ios.md) | iPhone / iPad: controlling, sharing the screen, building the IPA |
| [Building](docs/building.md) | Per-platform requirements and packages, signing, APK |
| [How it works](docs/architecture.md) | Architecture, source layout, Windows service, video and audio pipelines, files on disk |
| [Security](docs/security.md) | Encryption and pinning, brute-force protection, control codes and resume tokens |
| [Known limitations](docs/limitations.md) | Known issues by platform |
| [Development](docs/development.md) | Tests, debugging tools, project conventions |

## Security notes

- Everything runs over TLS 1.3 (QUIC), and clients verify the server by its certificate fingerprint. A client built without a fingerprint remembers the server's certificate on its first connection and refuses a different one later, so only that first connection is unprotected; pin the fingerprint for releases
- **End-to-end encryption**: the picture, sound, keyboard and mouse input and the clipboard are encrypted between the host and the controller, so the relay server can neither read nor alter them; it only knows who connected to whom, when, and how much traffic flowed. The web console is where end-to-end encryption ends, so the machine running it can see the picture
- **Control code + pairing code**: the server knows every control code, so the first connection also needs the pairing code shown in the host's Airhand window. It never goes through the server, and pairing pauses after five failed attempts. The host then remembers that controller. On Windows, the **all-users** host runs as SYSTEM, giving remote control administrator privileges. Only pair with people you trust

See [Security](docs/security.md) for details.

## Contributing

| Directory | Contents |
|---|---|
| `crates/` | Shared protocol (`airhand-proto`), transport and sessions (`airhand-link`), mobile core (`airhand-mobile`), native terminal (`airhand-terminal`) and storage paths (`airhand-paths`) |
| [`server/`](server/README.md) | Relay server |
| [`desktop/`](desktop/README.md#english) | Native GPUI app, session windows and tray. The app and its five private crates share one Cargo workspace and `desktop/Cargo.lock` |
| `desktop/host/` | Desktop hosting and Windows service. `airhand-host --serve` is a separate foreground host for interactive Windows/Linux terminals |
| `desktop/profile/` | Per-user controller identity, saved devices, relay trust and session defaults |
| `desktop/player/`, `desktop/clipboard/`, `desktop/updater/` | Native playback and peripheral capture, system clipboard integration, and update checks and installation |
| [`web/`](web/README.md) | Rust controller service (`airhand-web`), browser WebSocket protocol and Docker deployment |
| `web/ui/` | React and TypeScript browser console (`airhand-web-ui`) |
| `packaging/`, `assets/` | Native installers, shared branding and licenses |
| `tools/` | Development artifacts, [native playback benchmark](docs/native-playback.md) and Linux integration tests |
| `android/` | Android app (Kotlin + Jetpack Compose) and its JNI wrapper of the phone core |
| `ios/` | iOS / iPadOS app (SwiftUI + UIKit), screen broadcast extension and the C ABI wrapper of the phone core |

How to run the tests, the debugging tools and the project conventions (PR titles, protocol versions, UI strings…) are in [Development](docs/development.md).

## License

[MIT](LICENSE)
