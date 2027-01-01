# /// script
# requires-python = ">=3.10"
# dependencies = [
#   "hidapi==0.16.0",
#   "sounddevice==0.5.6",
#   "pycaw==20260927; sys_platform == 'win32'",
#   "comtypes; sys_platform == 'win32'",
#   "psutil; sys_platform == 'win32'",
# ]
# ///
"""Windows: uv run probe-dualsense.py {hid,pcm,watch}. No changes to audio defaults."""
import argparse
import math
import struct
import sys
import time
from contextlib import contextmanager


def only(devices, kind):
    if len(devices) != 1:
        raise SystemExit(f"Expected one {kind}, found {len(devices)}. Check USB passthrough.")
    return devices[0]


def controller(name):
    return any(part in (name or "").lower() for part in ("wireless controller", "dualsense"))


def report(mode=None, left=0, right=0):
    packet = bytearray(48)
    packet[0] = 2
    if mode:
        packet[1] = 3 if mode == "legacy" else 2
        packet[39] = 4 if mode == "enhanced" else 0
        packet[3:5] = bytes([right, left])
    return bytes(packet)


@contextmanager
def pad():
    import hid
    devices = [d for d in hid.enumerate(0x054C, 0x0CE6)
               if d["usage_page"] == 1 and d["usage"] == 5 and b"mi_03" in d["path"].lower()]
    dev = hid.device()
    dev.open_path(only(devices, "USB DualSense gamepad")["path"])

    def send(packet):
        if dev.write(packet) != len(packet):
            raise OSError("Incomplete HID write")

    try:
        yield send
    finally:
        try:
            send(report())
        finally:
            dev.close()


def motors(send):
    for mode in ("legacy", "enhanced"):
        for side in ("left", "right"):
            print(mode, side, flush=True)
            send(report(mode, **{side: 125}))
            time.sleep(0.4)
            send(report(mode))
            time.sleep(0.85)


def tone(channel):
    # 48 kHz interleaved float32, short ramps on both ends.
    count = 19200
    pcm = bytearray(count * 16)
    freq, gain = (440, 0.04) if channel < 2 else (100, 0.24)
    for i in range(count):
        amplitude = min(1, i / 480, (count - 1 - i) / 480) * gain
        sample = amplitude * math.sin(math.tau * freq * i / 48000)
        struct.pack_into("<f", pcm, 16 * i + 4 * channel, sample)
    return pcm


def audio(send):
    import sounddevice as sd
    outputs = [d for d in sd.query_devices() if controller(d["name"])
               and d["max_output_channels"] == 4
               and sd.query_hostapis(d["hostapi"])["name"] == "Windows WASAPI"]
    output = only(outputs, "four-channel WASAPI controller output")
    print(output["name"], flush=True)
    send(report())  # Clear inherited emulated rumble before testing PCM.
    time.sleep(0.3)
    with sd.RawOutputStream(device=output["index"], samplerate=48000, channels=4,
                            dtype="float32", extra_settings=sd.WasapiSettings()) as stream:
        for channel in range(4):
            print("ch", channel, "speaker/headset" if channel < 2 else "haptics", flush=True)
            stream.write(tone(channel))
            stream.write(bytes(48000 * 16))  # One second silence between channels.


def watch():
    import comtypes
    import psutil
    from pycaw.api.audiopolicy import IAudioSessionControl2
    from pycaw.api.endpointvolume import IAudioEndpointVolume, IAudioMeterInformation
    from pycaw.constants import DEVICE_STATE, EDataFlow
    from pycaw.utils import AudioUtilities

    devices = AudioUtilities.GetAllDevices(EDataFlow.eRender.value, DEVICE_STATE.ACTIVE.value)
    dev = only([d for d in devices if controller(d.FriendlyName)], "controller render endpoint")
    vol_info = ""
    try:
        endpoint_vol = dev._dev.Activate(IAudioEndpointVolume._iid_, comtypes.CLSCTX_ALL, None)
        endpoint_vol = endpoint_vol.QueryInterface(IAudioEndpointVolume)
        muted = bool(endpoint_vol.GetMute())
        level = endpoint_vol.GetMasterVolumeLevelScalar()
        vol_info = f" (volume={level:.0%}, muted={muted})"
    except comtypes.COMError:
        vol_info = " (volume=unavailable)"
    print(f"{dev.FriendlyName}{vol_info} 30 seconds, endpoint peak and active audio sessions", flush=True)
    meter = dev._dev.Activate(IAudioMeterInformation._iid_, comtypes.CLSCTX_ALL, None)
    meter = meter.QueryInterface(IAudioMeterInformation)
    manager = dev.AudioSessionManager
    for second in range(30):
        peak = 0
        active = set()
        end = time.monotonic() + 1
        while time.monotonic() < end:
            peak = max(peak, meter.GetPeakValue())
            sessions = manager.GetSessionEnumerator()
            for i in range(sessions.GetCount()):
                try:
                    session = sessions.GetSession(i).QueryInterface(IAudioSessionControl2)
                    if session.GetState() == 1:
                        pid = session.GetProcessId()
                        active.add(psutil.Process(pid).name() if pid else "system")
                except (comtypes.COMError, psutil.Error):
                    continue  # Sessions can vanish between enumeration and lookup.
            time.sleep(0.025)
        print(f"{second + 1:2d}s peak={peak:.6f} active={sorted(active)}", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("test", choices=["hid", "pcm", "watch"])
    args = parser.parse_args()
    if sys.platform != "win32":
        parser.error("Run on the Windows host with native USB passthrough enabled.")
    if args.test == "watch":
        watch()
    else:
        with pad() as send:
            (motors if args.test == "hid" else audio)(send)
