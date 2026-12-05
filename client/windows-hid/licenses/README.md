# Third-party software in the Windows HID component

Airhand's own code is covered by the repository's MIT license. That license does not replace the terms of the following bundled components.

| Component | Source / version | Terms and included notice |
|---|---|---|
| HIDMaestro.Core.dll, including its embedded driver and payloads | [HIDMaestro 2.4.2](https://github.com/hifihedgehog/HIDMaestro/releases/tag/v2.4.2), commit `17f87c8c9124943d4c3ca96e86848c240f4d2036` | `HIDMaestro.LICENSE.txt` (MIT), preserved verbatim |
| usbip-win2 and DsHidMini material embedded in HIDMaestro | Versions and source URLs listed by upstream | `THIRD-PARTY-NOTICES.txt` (BSD 2-Clause / BSD 3-Clause), preserved verbatim. Airhand selects UMDF2 explicitly and does not activate USB/IP, but the unmodified DLL still contains these payloads |
| Microsoft.Windows.SDK.NET.dll | Windows SDK for .NET projection, file version 10.0.26100.55 (assembly version 10.0.26100.38), shipped in the pinned HIDMaestro release | `Windows-SDK-LICENSE.rtf`, from the Microsoft.Windows.SDK.NET.Ref package's [license URL](https://aka.ms/WinSDKLicenseURL); Microsoft Windows SDK license terms, not Airhand's MIT license |
| WinRT.Runtime.dll | [C#/WinRT 2.2.0](https://github.com/microsoft/CsWinRT/tree/2.2.0.241111.1), shipped in the pinned HIDMaestro release | `CsWinRT-LICENSE.txt` (MIT) |
| Self-contained .NET runtime | Version selected by the .NET 10 SDK at publish time | `dotnet-LICENSE.TXT` (MIT) and `dotnet-THIRD-PARTY-NOTICES.TXT`, copied at build time from the exact runtime package used for this binary |

SDK download checksums are in `client/windows-hid/sdk.json`. The original DLLs are downloaded at build time and are not modified or checked into Git. Upstream source and license links identify the corresponding source; no Git submodule is required for this binary SDK integration. The Windows installer ships this entire directory under `hid/licenses/`.
