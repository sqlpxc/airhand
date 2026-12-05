# Windows HID mouse component

This component supplies optional HID mouse reports for applications, including some Unity engine games, that do not accept the existing SendInput mouse path. User instructions and outstanding device support are in [HID mouse input](../../docs/hid-mouse.md).

`Program.cs` owns the driver check, explicitly requested installation, two UMDF2 mouse collections and their button state. The relative collection carries buttons and wheel reports; the absolute collection carries position. This keeps a drag held while Auto switches between absolute and relative movement. Input-idle time never releases an intentional hold. EOF disposes devices, and the UMDF2 driver releases held buttons if the consumer dies.

The Rust session communicates over inherited JSON-lines pipes (`--stdio-v1`), with a versioned greeting and bounded response times. It does not open a network port. Keyboard input continues through Airhand's existing path. The SDK stays pinned to 2.4.2, including the internal read-only installation checks and deployment mutex used through reflection. Recheck these contracts when updating the SDK; an older or incomplete installation must require explicit installation consent before `HMContext` or device creation can cause a repair.

## Build and tests

On Windows x64 with the .NET 10 SDK:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File client/windows-hid/build.ps1
powershell -NoProfile -ExecutionPolicy Bypass -File client/windows-hid/test.ps1
```

The build downloads the official release once, checks its archive and DLL SHA-256 values, and publishes a self-contained executable plus [license notices](licenses/README.md). It does not install a driver or trust certificate. `vendor/`, `bin/`, `obj/` and `publish/` are generated and ignored. Cargo also builds this component when compiling the Windows desktop app; the user does not need .NET installed.

`test.ps1` checks read-only probing, protocol version, failed input before enable, invalid commands/JSON, oversized input, recovery to Off, EOF and bundled notices. It never requests installation or creates a device and runs in PR CI. Protocol fixtures and frontend tests live in Airhand's existing test suites.

With HIDMaestro already installed, run the interactive integration test from an **elevated** PowerShell in the desktop session:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File client/windows-hid/verify.ps1
```

It opens its own window, checks absolute positioning before clicking, tests a long hold across relative/absolute movement, explicit release, and forced consumer exit. It restores the cursor position and writes `obj/live-result.json`. It sends real mouse input and is not run in unattended CI. Debug Airhand hosts run in the tray process and also need elevation to use HID; a release all-users installation uses the host service.

## Updating HIDMaestro

1. Review the tagged upstream source, release notes and license changes. Update `sdk.json` with the release URL, commit, archive SHA-256 and hashes of each redistributed file. Never take binaries from an unpinned branch.
2. Replace the two verbatim HIDMaestro notices in `licenses/`; refresh the projection licenses if the bundled Windows SDK / C#/WinRT version changes. The build verifies the tracked HIDMaestro notices against the pinned archive. The .NET notices follow the runtime pack automatically.
3. Run Airhand's root Rust tests, desktop input tests, frontend tests, the component build and driver-free checks. Verify an NSIS package contains the executable and **all** notices; use the documented relay build variables when producing a usable test package.
4. On a disposable Windows machine, check missing / incomplete / old driver installation, explicit consent, policy rejection and ordinary-user guidance. Run `verify.ps1`, real remote clicks/drags, mode switching and disconnects. Check coexistence with other HIDMaestro consumers; do not remove a shared driver or trust certificate during Airhand uninstall.
5. Compare upstream's [S69_Kbm_Descriptors](https://github.com/hifihedgehog/HIDMaestro/blob/17f87c8c9124943d4c3ca96e86848c240f4d2036/test/probes/kbm_offline_check/Program.cs) and [S70_Kbm_Raw_Input](https://github.com/hifihedgehog/HIDMaestro/blob/17f87c8c9124943d4c3ca96e86848c240f4d2036/test/probes/kbm_live_check/Program.cs). Build/run those from the matching upstream checkout using its instructions. The full [regression battery](https://github.com/hifihedgehog/HIDMaestro/blob/17f87c8c9124943d4c3ca96e86848c240f4d2036/test/regression/regression_battery.ps1) includes installs, removals and unrelated devices; do not run it as part of Airhand's ordinary tests. Upstream tests are referenced, not copied or claimed as Airhand test results.

Use Airhand's [existing contribution conventions](../../docs/development.md#conventions), including English Conventional Commit PR titles, bilingual UI strings and generated protocol fixtures. The pinned HIDMaestro source has no separate CONTRIBUTING, CLA or DCO file; when proposing a change upstream, follow that repository's current issue/PR instructions. Airhand does not patch the upstream SDK or import its full test tree.
