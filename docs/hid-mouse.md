# HID mouse input (Beta)

[Usage](usage.md#mouse) · [简体中文](hid-mouse.zh-CN.md)

Some Unity engine games do not respond to Airhand's traditional SendInput mouse events. The optional **HID mouse input · Beta** switch sends mouse reports through [HIDMaestro](https://github.com/hifihedgehog/HIDMaestro) on the remote Windows x64 computer. Several days of manual use have confirmed smooth clicks and drags in the tested games; compatibility still depends on each game.

## Turn it on

Open **Mouse** in the session toolbar and enable **HID mouse input · Beta**. This is independent of **Auto / Desktop / Game**: the mode still decides pointer locking and absolute / relative movement, while the HID switch chooses how the host executes mouse input.

The switch defaults to off at the start of each connection. Off uses the existing SendInput path. Keyboard input keeps its existing path in either case. Older hosts and hosts on other platforms cannot enable HID.

## Driver and permissions

The check runs on the **remote computer**. If the driver is missing, older than the bundled SDK or incomplete, the menu offers **Install HIDMaestro…**. Airhand only installs after the user confirms that it will install a UMDF2 driver and trust its locally generated signing certificate in the machine certificate stores. Installation may require accepting UAC on that computer. If Windows signing policy rejects it, the menu shows the error; Airhand does not change boot policy, enable test signing or install USB/IP.

Creating the mouse also requires administrator privileges. A release build installed **for all users** uses the elevated host service. A per-user or debug build needs Airhand to run as administrator on the host. Installing the driver alone does not elevate a running Airhand process; follow the menu's guidance and reconnect.

HIDMaestro is shared with other programs. Uninstalling Airhand does not remove that shared driver or its certificate automatically.

## Current scope

- Windows x64 host, primary display only. Attempting input on a secondary display stops HID with a visible error.
- Five mouse buttons, relative and absolute movement, vertical and horizontal wheel input. Fractional wheel steps accumulate until they reach a complete detent.
- Held buttons remain held during long drags and Auto's relative / absolute movement changes. Switches, queue overflow and disconnects release input; consumer termination is covered by the UMDF2 driver's release mechanism.
- HID and privacy mode exclude each other across all connected controllers. Privacy's local-input blocker cannot currently distinguish this HID mouse from local hardware.
- A runtime failure stops HID mouse input and reports the error. Turn the switch off to resume traditional mouse input.

Build details, SDK provenance, upstream regression scenarios and the contributor checklist are in [the component README](../client/windows-hid/README.md). Redistribution terms are listed in [third-party notices](../client/windows-hid/licenses/README.md).

## Planned support

These items are unfinished; the current switch only enables the mouse support described above.

- [ ] Privacy mode: accept Airhand HID input while continuing to block local keyboard and mouse input.
- [ ] Game controllers: controller forwarding, mapping, lifecycle and button/axis release; consider output feedback separately.
- [ ] HID keyboard: modifiers, key rollover, release on disconnect and layout/text-input behavior.
- [ ] Multiple displays: absolute coordinates, negative monitor origins, scaling, display changes and detached windows.
- [ ] Secure desktop: UAC / lock screen and session changes in the service deployment.
- [ ] Broader deployment: signing-policy coverage, ARM64 backend evaluation and an assigned product VID/PID before leaving Beta.
