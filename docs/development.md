# Development

[← Back to README](../README.md) · [简体中文](development.zh-CN.md)

## Local files

Standard Cargo builds in this checkout keep relay and web state in `data/relay/` and `data/web/`, independent of debug or release. These contain **private keys**, not build outputs. Use separate absolute `AIRHAND_RELAY_DATA_DIR` and `AIRHAND_WEB_DATA_DIR` paths for isolated runs. [Per-file overrides](storage.md#relay-and-web-console) win; clear inherited overrides before testing.

Build dependencies go in `target/airhand-cache/`, packages in `dist/`. `python tools/artifacts.py` prepares `artifacts/{screenshots,benchmarks,reports,logs}/`. Review artifacts for private information before sharing.

`python tools/clean-test-data.py` previews old database test fixtures in `target/test-tmp` and system temp. After stopping the tests, add `--apply --tests-stopped` to delete only recognized fixtures older than a day. The tool skips unknown files and never scans service data directories.

## Tests

The `core.yml`, `web.yml`, `desktop.yml` and `mobile.yml` workflows in `.github/workflows/` cover the shared protocol and relay, web console, three desktop platforms and mobile apps. They run on relevant pull requests or by manual dispatch. Desktop checks compile release test targets; `bash tools/linux-test.sh --ci` runs only isolated D-Bus, Xvfb and software GL cases. Mobile checks exercise Android JNI exports and JVM calls, iOS simulator tests and an unsigned device build. Verify system shortcuts, game input, hardware decoding and actual upgrades on target machines.

These are commands to run, not a record of platforms tested. The app and its five private crates share the `desktop/` workspace and `desktop/Cargo.lock`. A root `cargo test` covers the shared crates and relay, **not** the desktop or web workspace. See [build requirements](building.md#requirements). Use a dedicated test machine or account for integration tests: some capture the desktop, inject input, replace the clipboard, play or mute sound, or attach devices.

```bash
# From the repository root: desktop connection policy, codec negotiation and device backups
cargo test --locked -p airhand-link --lib controller::policy::tests
cargo test --locked --manifest-path desktop/Cargo.toml -p airhand-profile --lib tests::backup::

# Desktop workspace
cargo test --locked --manifest-path desktop/Cargo.toml --workspace --exclude airhand-host
cargo test --locked --manifest-path desktop/Cargo.toml -p airhand-host --lib
cargo test --locked --manifest-path desktop/Cargo.toml -p airhand-updater --features runtime
```

**Packaging checks** from the repository root:

- `node --test .github/scripts/set-version.test.mjs` checks version propagation. To read the current desktop version without changing it, run `node .github/scripts/set-version.mjs --print`.
- On Windows, `node packaging/windows/test.mjs` runs isolated installer checks with fake application commands. It does not run Setup, install drivers or exercise the real service. See [Windows installer validation](../packaging/windows/README.md#validation) for the separate VM checklist.
- On a Debian build machine, `python3 .github/scripts/check-packaging.py` checks release metadata, shell syntax and package fixtures. This requires the packaging tools and PyYAML. It does not test the GPUI app, macOS permissions or actual system upgrades.

For the commands below, change to the directory indicated by each comment. Run ignored tests individually on the required OS. Check the number of tests run: a name filter with no matches can exit successfully.

```bash
# repository root: paths, protocol, link, mobile core, terminal and relay (debug builds check lock order, see server/src/broker/lock.rs)
cargo test --locked
# The relay only uses airhand-link's wire and udp modules, without the default client feature.
cargo test --locked -p airhand-link --no-default-features

# Brokerless loopback: one frame in flight, host queue to decrypted controller delivery.
# Excludes capture, codecs and display.
cargo test --locked --release -p airhand-link --lib -- --ignored --exact lan::tests::lan_video_bench --nocapture
# Briefly listen on ephemeral UDP ports on a trusted private network. No relay or screen capture.
cargo test --locked -p airhand-mobile --test multi_relay -- --ignored --exact e2e_mobile_lan_pair_and_reconnect
cargo test --locked --manifest-path desktop/Cargo.toml -p airhand-host --lib -- --ignored --exact e2e::e2e_lan_only_host

# crates/airhand-proto/fuzz/ covers the signaling handshake, signaling messages and session headers (nightly and cargo-fuzz)
cargo +nightly fuzz run signal    # also hello, session_header

# web/: web console (WebSocket protocol, password, HTTPS certificate)
cargo test --locked

# web/ui/: browser UI (jitter buffer and A/V sync simulations, H.264 conversion, UI strings)
npm ci
npm test

# desktop/host/: host (encoders incl. hardware probing, Opus packing, format conversion…)
# with ffmpeg installed, ltr_recovery_decodes_without_the_lost_frames also uses it to check that frames
# recovered from a long-term reference decode bit-identically to the stream without loss
cargo test --lib
# what each hardware encoder reports about long-term reference frames (for investigating new GPUs)
cargo test --lib ltr_probe -- --ignored --nocapture
# audio loopback capture (needs an audio output device; plays a 1.5 s test tone at -60 dBFS, barely audible)
cargo test --lib loopback_captures_tone -- --ignored --nocapture
# Temporarily mute the default output. Run separately: restore after the last session; capture a tone while muted (Windows 11 / Linux)
cargo test --lib mute_until_last_session_leaves -- --ignored
cargo test --lib muted_output_still_captures_tone -- --ignored --nocapture
# Windows: two sessions share one USB keyboard and mouse through usbip-win2 until the last one ends (sends no input)
cargo test --lib plugs_one_keyboard_and_mouse -- --ignored --nocapture
# Windows: the controller's microphone into a USB microphone plugged through airhand-dock (needs usbip-win2), recorded back
# as a 1 kHz tone; still plugged after it's turned off, unplugged when the session ends. AIRHAND_TEST_MIC_SERIAL=<new serial>
# makes it a microphone this computer has never seen (Windows sets it up the first time)
cargo test --lib mic_reaches_airhand_microphone -- --ignored --nocapture
# a virtual Xbox 360 gamepad plugged and unplugged through airhand-dock (Windows: needs usbip-win2; Linux: root or access to /dev/uinput)
cargo test --lib plugs_a_virtual_gamepad -- --ignored --nocapture
# macOS 14.2+ / Linux with PipeWire and pactl: crash recovery, disconnect and uninstall during forwarding
cargo test --lib native_mic_cleanup -- --ignored --nocapture
# Windows: list the current displays, which ones are virtual, and the main monitor's mode (read-only, changes nothing)
cargo test --lib list_displays -- --ignored --nocapture
# Unlocked Windows 10 2004+: check black and custom covers over a test window. DXGI and hit testing see the window underneath. No input blocking
cargo test --lib privacy_screen_is_not_captured -- --ignored --nocapture
# macOS privacy mode: blank the main display for a second, read back black and restored; the capture doesn't change
# while it's blank (needs Screen Recording). The local screen goes black briefly
cargo test --lib blanks_and_restores -- --ignored --nocapture
cargo test --lib gamma_is_not_captured -- --ignored --nocapture

# The phone core shared by Android and iOS (crates/airhand-mobile: in-flight control, keyframes, audio fan-out, command format) runs in the root cargo test
# ios/: Swift unit tests (protocol fixture, Annex-B, AV1, Opus, jitter buffer, gestures); end-to-end tests in the simulator are in docs/ios.md#testing
xcodebuild -project Airhand.xcodeproj -scheme Airhand -sdk iphonesimulator -destination 'platform=iOS Simulator,name=iPhone 17' test
# android/: gestures (trackpad / touch / multi-touch / pass-through), keyboard, control codes, strings (every Rust problem / notice / system action has English and Chinese text)
./gradlew testDebugUnitTest -Pairhand.abis=x86_64
```

Testing the Android host doesn't need a second phone: `android/native` has a protocol-level controller that connects to the phone's code from a computer, counts frames / audio, and can tap and type. Each run is a new controller identity, so pass the pairing code from the phone's Share screen tab:

```bash
# android/native/ (an app in the emulator reaches a server on this computer at 10.0.2.2:4433)
cargo run --example probe -- <phone's control code> 8 --tap 0.5,0.5 --text hello --audio --pairing <pairing code>
# multi-touch and system actions: pinch out, open quick settings
cargo run --example probe -- <phone's control code> 6 --pinch --action QuickSettings --pairing <pairing code>
```

On macOS the screen / audio capture tests (`sck_capture`, `loopback_captures_tone`, video and audio in the end-to-end test) and the input injection test (`mac_move_to_center`) need the Screen & System Audio Recording and Accessibility permissions for the terminal that runs them (System Settings → Privacy & Security). Without them `sck_capture`, `loopback_captures_tone` and `mac_move_to_center` skip themselves; the end-to-end test checks that the host reports the missing permission (rather than a capture failure) and then skips the video and audio checks (clipboard, ping, disconnect and the rest are still checked).

End to end (a real server, a real host with screen capture and encoding, and a protocol-level controller):

```bash
# repository root: use a dedicated loopback relay with test data
export AIRHAND_SERVER=127.0.0.1:4433 AIRHAND_SERVER_FP=
cargo build -p airhand-server
test_dir=$(mktemp -d) || exit 1
env -u AIRHAND_DB -u AIRHAND_CERT -u AIRHAND_KEY \
  AIRHAND_LISTEN=127.0.0.1:4433 AIRHAND_RELAY_DATA_DIR="$test_dir/relay" ./target/debug/airhand-server &

# From the same shell
cd desktop/host
cargo test --lib e2e_roundtrip -- --ignored --nocapture   # video frame streams / codec switching / clipboard / audio / ping / disconnect
cargo test --lib e2e_reconnect -- --ignored --nocapture   # getting the code back after a server restart, changing the code
cargo test --lib e2e_two_relays -- --ignored --nocapture  # two loopback brokers, independent disable/restore, code changes and removal; no capture
cargo test --lib e2e_multi_display -- --ignored --nocapture  # showing two displays at once, then one (skipped with a single display)
cargo test --lib e2e_mic -- --ignored --nocapture         # record a 1 kHz tone from the OS device (Swift on Mac, pipewire-pulse and parec on Linux, usbip-win2 on Windows)
cargo test --lib e2e_camera -- --ignored --nocapture      # Windows + usbip-win2 + FFmpeg: synthetic JPEG → relay → host → Airhand Camera
cargo test --lib e2e_terminal -- --ignored --nocapture    # remote terminal: refused when turned off, then run a command and exit
```

The clipboard file tests use this computer's real clipboard and replace what's on it, so they're skipped by default too (run them one at a time):

```bash
# desktop/clipboard/ — also replaces clipboard contents (use xvfb-run -a on Linux for a private clipboard)
cargo test --lib system_clipboard_roundtrips_a_bitmap -- --ignored
cargo test --lib clipfiles -- --ignored --test-threads=1
# Windows: puts virtual files on the clipboard, then has Explorer really paste them into a temporary folder (explorer_pastes_the_virtual_files)
# Linux: needs FUSE and X11 (WSLg works); mounts, reads the files and checks text/uri-list on the clipboard
```

### DualSense vibration diagnostics

Run from the repository root. The Mac test compiles the actual audio callback and HID code. The default run needs no device. Before using `--device`, turn off passthrough and place one standard USB DualSense on a table. It will vibrate briefly.

```sh
clang -std=gnu11 -fobjc-arc -fblocks desktop/tests/dualsense-playback.m \
  -framework Foundation -framework CoreFoundation -framework CoreAudio -framework AudioToolbox \
  -framework AudioUnit -framework AVFoundation -framework IOKit -o /tmp/airhand-ds-test
/tmp/airhand-ds-test
/tmp/airhand-ds-test --device
```

The hardware test sends legacy or enhanced rumble, stops it, then plays haptics directly on ch2 or ch3. Compare the acceleration delta RMS against the resting readings. Both HID and both PCM stages should rise clearly above rest. This test bypasses Windows and the network.

On a controlling Windows PC, turn off passthrough and place one wired DualSense on a table. The first test checks feature reports and briefly vibrates the pad. Compare acceleration at rest with both rumble modes and both PCM channels. Run the second test only with microphone consent. It opens the controller microphone for about 300 ms, counts frames and discards the audio.

```powershell
cargo test --manifest-path desktop/Cargo.toml windows_wired_haptics -- --ignored --nocapture
cargo test --manifest-path desktop/Cargo.toml windows_wired_microphone -- --ignored --nocapture
```

For remote tests, enable native passthrough on the controlling computer and keep the session focused. Run the following commands on the Windows host. With [uv](https://docs.astral.sh/uv/) installed, run the first two commands with Steam and games closed. The third only observes the controller render endpoint. Trigger a Steam identification pulse or in-game effect during that run.

```powershell
uv run tools/probe-dualsense.py hid
uv run tools/probe-dualsense.py pcm
uv run tools/probe-dualsense.py watch
```

`hid` tests both motors in legacy and enhanced modes. `pcm` clears emulated rumble and plays ch0–3 in order, first headset or speaker, then haptics. `watch` reports active audio sessions and the endpoint peak for 30 seconds. It cannot identify individual channels or HID reports.

## Debugging tools

```bash
# Repository root: controller only. No new host or service.
RUST_LOG=debug cargo run --locked --manifest-path desktop/Cargo.toml -- --controller
# Explicitly share the current desktop in-process (ordinary user; do not run alongside another host)
cargo run --locked --manifest-path desktop/Cargo.toml -- --host
# Browser A/V sync measurement (the host plays a white flash + short beep; see script)
node web/ui/scripts/measure-avsync.mjs <control-code> [pairing-code]

# Alternative host for testing on the same machine: interactive terminal, no GUI
# (mute the controller, otherwise the played-back audio is captured again and echoes)
cargo run --locked --release --manifest-path desktop/Cargo.toml -p airhand-host -- --serve   # Windows/Linux: codes, rotate <host:port>, disconnect, quit
# Encoder benchmark (captures the real screen and compares the encoders)
cargo run --locked --release --manifest-path desktop/Cargo.toml -p airhand-host --example encode_bench
# macOS: log of the helper that pauses AirDrop during remote control (desktop/host/src/awdl/helper.c, runs as root).
# In desktop/host/, cargo test --lib awdl checks the protocol as an ordinary user.
log stream --predicate 'subsystem == "app.airhand.awdl"' --level debug

# macOS login item (#194): run the packaged Airhand.app from Applications, then leave only the menu bar icon.
# Look for bursts of reads every ~2 seconds: there should be none. Repeat with Share this device open and idle.
sudo fs_usage -w -f filesys -t 30 backgroundtaskmanagementd | grep -F 'Contents/MacOS/airhand'
```

Turn off Airhand under Open at Login in macOS System Settings. Switch back to the host settings in Airhand and check that the switch turns off and stays off after restarting Airhand. Test login items with the packaged app in Applications, not a binary from `cargo run`.

Use release builds when judging smoothness or A/V sync: if the host falls back to CPU scaling, a debug build can take about 0.5 s per frame to shrink 4K to 1080p.

**Native playback**: distinguish packets received, frames decoded and frames submitted for display. Check scaling, cursor alignment, fullscreen, multi-display layouts and reconnects on the target system; don't infer macOS or Linux GPU results from the [Windows playback benchmark](native-playback.md).

To test desktop or mobile controllers without capturing a real screen, start a local test relay and run `crates/airhand-mobile/examples/synthetic_host.rs` from the **repository root**:

```bash
cargo run --locked --release -p airhand-mobile --features synthetic-host --example synthetic_host -- --server 127.0.0.1:4433
```

For a debug `--controller` run, set `AIRHAND_TEST_PROFILE` to the absolute path of a new private directory and `AIRHAND_SERVER` to a loopback address and port. This isolates desktop files. Test profiles cannot share a desktop and do not isolate system devices.

## Debugging the Windows service

Test both window capture paths and the terminal helper from an unlocked desktop (PowerShell, repository root). These tests launch the actual helpers with the current user's token without registering or stopping a service. The capture tests use only their own windows and cover occlusion, same-size updates, resizing, mismatched window identity and exit:

```powershell
# Download, extract and verify in a temporary directory without executing packages
cargo test --locked --manifest-path desktop/Cargo.toml --bin airhand verify_official_packages_without_installing -- --ignored
# Set AIRHAND_TEST_CONPTY to an installed terminal add-on directory
cargo test --locked --manifest-path desktop/Cargo.toml -p airhand-host --lib optional_conpty_forwards_tui_requests -- --ignored
cargo build --locked --manifest-path desktop/Cargo.toml -p airhand-host --bin airhand-host
$env:AIRHAND_TEST_EXE = (Resolve-Path .\desktop\target\debug\airhand-host.exe).Path
cargo test --locked --manifest-path desktop/Cargo.toml -p airhand-host --lib -- window_capture_ terminal_helper_runs_a_shell --ignored --test-threads=1
```

To verify the service itself, sign in on an all-users installation and open two test windows. Start a remote app session, switch windows, lock and unlock, select again and disconnect. `--agent` should run as SYSTEM, `--capture-window` as the signed-in user and exit when capture stops. A desktop session should still show the lock screen.

An uninstalled `desktop\target\debug\airhand.exe` defaults to `--controller`. `--host` exercises a user process, **not** the SYSTEM service. To exercise the service lifecycle, use an isolated Windows test system and the [native installer](building.md#windows-notes) built with `node packaging/windows/build.mjs`. Never register a service from a user-writable build directory.

The service and the host log with `OutputDebugString`: run Sysinternals DebugView as administrator and enable Capture → Capture Global Win32. For a different log level, add `AIRHAND_LOG=debug` to the multi-string value `Environment` under `HKLM\SYSTEM\CurrentControlSet\Services\Airhand` and restart the service.

To test Windows Fast Startup (#105), enable it on an all-users installation and turn off **Start with Windows** in Airhand. Shut down from the Start menu (not Restart) and power back on, once with Airhand still in the tray and once after choosing **Quit Airhand**. A paired device should be unable to connect both before and after sign-in, and `Get-Service Airhand` should show `Stopped` after sign-in. Open Airhand manually and check that the device can connect even when the screen is locked. Turn **Start with Windows** back on and repeat the shutdown and power-on; connecting before sign-in should work again.

## Web console

From the repository root, build the React UI (`airhand-web-ui`) and start the Rust service (`airhand-web`). Run the service in `web/` so its default `AIRHAND_WEB_ROOT` (`ui/dist`) resolves correctly. That root must contain public static files only, no links or private data:

```bash
(cd web/ui && npm ci && npm run build)
cd web && AIRHAND_WEB_LISTEN=127.0.0.1:8080 cargo run --locked
```

Open `http://localhost:8080` (default relay `127.0.0.1:4433`). For live UI changes, run `npm run dev` in `web/ui/` in a second terminal and open `http://localhost:1420`. Vite proxies `/ws` to the service. For [Docker](deploy.md#web-console-docker), run Compose in `web/`; the image builds both parts.

`web/src/protocol.rs` implements the browser-only WebSocket protocol. `web/ui/src/lib/browser.ts` connects to the same-origin service and handles clipboard sync. Browser preferences live in `store.ts` and `theme.ts`. The native app calls `airhand-link` directly from `desktop/src/controller.rs`.

## Linux / WSL

In a logged-in Wayland desktop, run `cargo test --lib wayland_capture -- --ignored --nocapture` from `desktop/host/` and approve a monitor in the system dialog. The test prints the granted devices and first frame size without sending input. With the local relay running, use `cargo test --lib e2e_roundtrip -- --ignored --nocapture` on the same desktop to check authorization, encoding and delivery (clipboard checks are skipped on Wayland). With a separate controller, check that cancelling does not trigger repeated prompts, pointer coordinates work on scaled displays and stopping sharing from the desktop disconnects the controller.

`cargo test --lib portal_restore -- --ignored` uses a private `dbus-daemon` and mock portal to check persistence options and token rotation. `cargo test --lib wlr_headless -- --ignored` requires `sway` and `swaymsg`. It checks dual monitors, scaling, view-only access, keyboard and pointer input and layout changes on its own headless desktop without controlling your current desktop.

`bash tools/linux-test.sh` runs selected unit, X11, audio, end-to-end and browser tests. Check the script for prerequisites and conditional skips. Xvfb isolates the X11 windows and input, **not** the system audio devices. It needs `xvfb` and `x11-apps`. This is not a packaged-app or native GPU presentation test.

On Windows you can use WSL2 (tested on Ubuntu 24.04; WSLg ships with PulseAudio):

```bash
# Copy the repository to WSL's own disk first (building under /mnt/c or /mnt/d is much slower)
rsync -a --exclude target --exclude node_modules --exclude .env --exclude /data/ \
  --exclude /web/data/ --exclude /artifacts/ --exclude /dist/ /mnt/<drive>/<path-to>/airhand/ ~/airhand/
cd ~/airhand && bash tools/linux-test.sh
```

- To try the native controller under WSLg with working graphics drivers, run `cargo run --locked --manifest-path desktop/Cargo.toml -- --controller`. Validate Linux GPU paths separately on the target desktop
- Isolated tests: `cd desktop/host && xvfb-run -a cargo test --lib x11_ -- --ignored --test-threads=1`
- WSL2 uses NAT networking by default: Windows programs reach a server inside WSL through WSL's IP (`ip addr show eth0`), e.g. `AIRHAND_SERVER=172.30.x.x:4433`

## Conventions

### PR titles

PRs are squash-merged and the PR title becomes the commit title on main and the line in the release notes. Titles follow [Conventional Commits](https://www.conventionalcommits.org/), which `.github/workflows/pr-title.yml` checks, and are written in English where possible.

```text
type(scope): subject

fix(macos): keep the picture sharp after closing the lid
feat(android): copy crash logs from settings
feat(android,ios): add a privacy mode switch
feat(proto)!: bump SIGNAL_VERSION to 11
ci: build all platforms when a tag is pushed
```

- **Type**: `feat` (new feature), `fix` (bug fix), `perf`, `refactor`, `docs`, `test`, `build`, `ci`, `chore`, `style`, `revert`
- **Scope** (optional, several separated by commas):

  | Scope | Area |
  |---|---|
  | `windows`, `macos`, `linux` | Desktop code specific to that OS (host or controller) |
  | `android`, `ios` | The Android / iOS app |
  | `desktop` | Native GPUI app (`desktop/`), tray and packaging |
  | `host`, `player`, `profile` | Desktop hosting, native playback and per-user controller profiles |
  | `terminal` | Remote terminal and shared native terminal core |
  | `paths` | Storage locations and file permissions (`crates/airhand-paths`) |
  | `web` | Browser UI (`web/ui/`) and web console service (`web/`) |
  | `server` | Relay server (`server/`) |
  | `proto`, `link`, `mobile` | `crates/airhand-proto`, `crates/airhand-link`, `crates/airhand-mobile` |
  | `clipboard`, `privacy`, `audio`, `video`, `input`, `update` | Features across platforms: clipboard and file copying, privacy mode, sound and microphone, capture / encoding / display, keyboard / mouse / touch, auto-update |
  | `deps` | Dependency updates |

- **Subject**: what changes for the user, not how; imperative, lowercase unless it starts with a name (`fix(windows): HDR capture …`), no trailing period
- **Breaking changes** (e.g. a protocol version bump) add `!` before the colon
- When merging someone else's PR, the title can be fixed before clicking *Squash and merge*; editing it re-runs the check

### Protocol versions

There are two version numbers (`crates/airhand-proto/src/lib.rs`). Each must match exactly; there are no version ranges or protocol capability bits:

- `SIGNAL_VERSION` (10): the client and relay each report one version in `ClientHello` / `ServerHello`. The relay does not process further requests if it differs.
- `SESSION_VERSION` (1): the host and controller check it in the authenticated end-to-end handshake. The relay does not see it; a mismatch prevents admission.

The wire format can change during v10 development. Build the relay, desktop, Android, iOS and web service from the same revision. See [Protocol evolution](architecture.md#protocol-evolution) for encoding rules.

Relay latency benchmark (local loopback over real QUIC, excluding media encode and decode):

```bash
cargo test --release -p airhand-server relay_video_bench -- --ignored --nocapture
```

### One protocol, four implementations

`crates/airhand-proto/tests/v10.rs` pins the current v10 wire bytes for handshakes, stream headers, control messages and media headers.

The Rust side, the web console (TypeScript), Android (Kotlin) and iOS (Swift) all speak the same formats: media packets (`crates/airhand-proto/src/media.rs`), input events, UI commands and connect options (`airhand_link::controller::Command`, `ConnectOptions`). The web and mobile JSON exchanged with Rust is camelCase: field names, enum values (`"h264"`, `"android"`, `"quickSettings"`), and a field naming the variant of tagged unions (`cmd` for commands, `type` for events and input, `kind` for problems and notices). `crates/airhand-link/tests/protocol.json` holds samples of each, generated by a Rust test; `npm test` (`tests/protocol.test.ts`), `./gradlew testDebugUnitTest` (`ProtocolTest`) and iOS's `xcodebuild test` (`ios/Tests/ProtocolTests.swift`) check their parsers and builders against the same file. After changing a format, regenerate it with `AIRHAND_UPDATE_FIXTURES=1 cargo test -p airhand-link --test protocol`, then make the other three pass.

`web/ui/tests/protocol-contract.ts` contains literals generated by the same Rust test. `satisfies` checks every field against the actual TypeScript types, and `npm test` runs `tsc` first. A type annotation on `JSON.parse()` cannot replace this check because its `any` result bypasses validation.

### Messages are types, not text

Anything the user may see that crosses the network or comes from the Rust side is an enum (`ConnectError`, `Notice`, `ByeReason`, `Problem`…). The UI turns it into text in the user's language:

- Native desktop and tray strings are maintained with the Rust UI in `desktop/src/`
- Browser strings live in `web/ui/src/locales/zh.ts` (the full list of keys) and `en.ts`. Run `npm test` in `web/ui/` to check its `Problem` / `NoticeView` coverage, not the native UI
- Android strings live in `android/app/src/main/res/values/strings.xml` (English, the default) and `values-zh/strings.xml`; `Messages.kt` maps the types to them. `./gradlew testDebugUnitTest` (`MessagesTest`) fails if a Rust `Problem` / `NoticeView` has no Android string, a string for a variant with `detail` doesn't show it, or the two languages differ in keys or placeholders
- Logs and internal errors are English

### Icon

Use `assets/icon.svg` as the single source, including for the web UI. Don't copy it into `web/ui/public/`. Update `icon.ico`, `icon.icns`, `32x32.png`, `64x64.png`, `128x128.png`, `256x256.png` and `512x512.png` together in `assets/icons/`. The tray and the Linux package share `assets/icons/32x32.png`. Check the packaged app and tray icon on each target OS.
