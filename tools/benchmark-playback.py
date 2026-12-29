"""Windows GPUI loopback, H.264 720p30. See docs/native-playback.md.

Capture = ready synthetic YUV frame immediately before OpenH264. End = return
from submitting to the native swap chain, with or without CPU readback.
Not input-to-photon. No machine credentials, real input or real capture.
Only aggregate metrics go to artifacts/benchmarks/playback-*.json.
"""
import argparse
import ctypes as C
from ctypes import wintypes as W
import json
import math
import os
from pathlib import Path
import re
from statistics import mean
import subprocess
import tempfile
import threading
import time

from artifacts import ROOT, artifact_dir

HOST = ROOT / "target/release/examples/synthetic_host.exe"
CAPTION_DIP = 34  # desktop/src/ui.rs: CAPTION
PATHS = {"G": "GPU", "R": "readback", "M": "GPU+mirror"}
USER = C.WinDLL("user32", use_last_error=True)
VISIT = C.WINFUNCTYPE(W.BOOL, W.HWND, W.LPARAM)
USER.SetProcessDpiAwarenessContext(C.c_void_p(-4))
USER.PostMessageW.argtypes = (W.HWND, W.UINT, W.WPARAM, W.LPARAM)
USER.GetWindowThreadProcessId.argtypes = (W.HWND, C.POINTER(W.DWORD))
USER.GetDpiForWindow.argtypes = (W.HWND,)
USER.EnumChildWindows.argtypes = (W.HWND, VISIT, W.LPARAM)
USER.IsWindowVisible.argtypes = (W.HWND,)
USER.GetWindowTextW.argtypes = (W.HWND, W.LPWSTR, C.c_int)
USER.GetClassNameW.argtypes = (W.HWND, W.LPWSTR, C.c_int)
USER.GetClientRect.argtypes = (W.HWND, C.POINTER(W.RECT))
USER.GetWindowRect.argtypes = (W.HWND, C.POINTER(W.RECT))
USER.SetWindowPos.argtypes = (W.HWND, W.HWND, C.c_int, C.c_int, C.c_int, C.c_int, W.UINT)


def owned(hwnd, child):
    pid = W.DWORD()
    USER.GetWindowThreadProcessId(hwnd, C.byref(pid))
    return child.poll() is None and pid.value == child.pid


def find_window(child, parent=None, exclude=None):
    result = []

    @VISIT
    def visit(hwnd, _):
        if hwnd != exclude and owned(hwnd, child) and USER.IsWindowVisible(hwnd):
            name = C.create_unicode_buffer(256)
            if parent:
                USER.GetClassNameW(hwnd, name, 256)
                match = name.value == "AirhandVideoPresenter"
            else:
                USER.GetWindowTextW(hwnd, name, 256)
                match = "Airhand" in name.value
            if match:
                result.append(hwnd)
        return True

    USER.EnumChildWindows(parent, visit, 0)
    return next(iter(result), None)


def submit(hwnd, child, digits):
    assert re.fullmatch(r"\d{6}", digits)
    for msg, key, flags in ([(0x102, ord(d), 1) for d in digits] +
                            [(0x100, 13, 0x001C0001), (0x101, 13, 0xC01C0001)]):
        if not owned(hwnd, child) or not USER.PostMessageW(hwnd, msg, key, flags):
            raise RuntimeError("test window unavailable")
        time.sleep(0.025)


def size(hwnd, client=True):
    r = W.RECT()
    get = USER.GetClientRect if client else USER.GetWindowRect
    if not get(hwnd, C.byref(r)):
        raise RuntimeError("cannot query window size")
    return r.right - r.left, r.bottom - r.top


def wait_for(condition, name, timeout=10):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        result = condition()
        if result:
            return result
        time.sleep(0.04)
    raise RuntimeError(f"timeout: {name}")


def run_session(seconds, readback, encoder_cpu, mirror=False):
    children, threads = [], []
    meta, encoded, frames = {}, {}, []
    with tempfile.TemporaryDirectory(prefix="airhand-bench-") as tmp:
        relay = Path(tmp) / "relay"
        relay.mkdir()
        # Do not let developer data/profile overrides reach the test children.
        base_env = {k: v for k, v in os.environ.items() if not k.startswith("AIRHAND_")}

        def start(path, args, env, read):
            p = subprocess.Popen([ROOT / path, *args], cwd=tmp, stdin=subprocess.DEVNULL,
                                 stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                 env={**base_env, **env}, text=True, encoding="utf8", errors="replace")
            children.append(p)

            def consume():
                with p.stdout:
                    for line in p.stdout:
                        read(re.sub(r"\x1b\[[0-9;]*m", "", line))

            thread = threading.Thread(target=consume, daemon=True)
            threads.append(thread)
            thread.start()
            return p

        def signal(line):
            if m := re.search(r"server started on udp://(127\.0\.0\.1:\d+)", line):
                meta["addr"] = m[1]
            if m := re.search(r'(control|pairing) code "?(\d{6})', line):
                meta[m[1]] = m[2]
            if m := re.search(r"bench capture_us=(\d+) encoded_us=(\d+)", line):
                encoded[int(m[1])] = int(m[2])

        def trace(line):
            if "loopback mirror frame" in line:
                meta["mirrored"] = meta.get("mirrored", 0) + 1
                return
            if "airhand_frames" not in line or "presented_us=" not in line:
                return
            row = {k: int(v) for k, v in re.findall(r"(\w+)=(\d+)", line)}
            row["gpu"] = "gpu=true" in line
            frames.append(row)

        try:
            start("target/release/airhand-server.exe", [], {
                "AIRHAND_LISTEN": "127.0.0.1:0", "RUST_LOG": "info",
                "AIRHAND_RELAY_DATA_DIR": str(relay), "AIRHAND_DB": str(relay / "relay.db"),
                "AIRHAND_CERT": str(relay / "cert.pem"), "AIRHAND_KEY": str(relay / "key.pem"),
            }, signal)
            addr = wait_for(lambda: meta.get("addr"), "local relay")
            host_env = {} if encoder_cpu is None else {"AIRHAND_BENCH_ENCODER_CPU": str(encoder_cpu)}
            start(HOST, [
                "--server", addr, "--secs", str(seconds + 35), "--bench-qpc"
            ], host_env, signal)
            wait_for(lambda: meta.keys() >= {"control", "pairing"}, "synthetic host")
            exe = "desktop/target/perf/airhand.exe"
            if b"AIRHAND_QPC_BENCH_V1" not in (ROOT / exe).read_bytes():
                raise RuntimeError("rebuild the native client with --profile perf --features loopback-bench")
            app = start(exe, ["--controller"], {
                "AIRHAND_TEST_PROFILE": str(Path(tmp) / "desktop"), "AIRHAND_SERVER": addr,
                "AIRHAND_FRAME_TRACE": "1", "AIRHAND_VIDEO_READBACK": str(int(readback)), "AIRHAND_QPC_BENCH_V1": "1",
                "AIRHAND_BENCH_MIRROR": str(int(mirror)),
                "RUST_LOG": "airhand_frames=info",
            }, trace)
            hub = wait_for(lambda: find_window(app), "GPUI hub")
            time.sleep(0.65)
            submit(hub, app, meta["control"])
            session = wait_for(lambda: find_window(app, exclude=hub), "GPUI session")
            time.sleep(0.8)
            w, h = size(session)
            ow, oh = size(session, False)
            # Only the integrated window caption occupies client pixels.
            caption = math.floor(USER.GetDpiForWindow(session) * CAPTION_DIP / 96 + 0.5)
            if not owned(session, app) or not USER.SetWindowPos(
                    session, None, 0, 0, ow-w+1280, oh-h+720+caption, 0x16):
                raise RuntimeError("cannot size native video window")
            submit(session, app, meta["pairing"])
            surface = wait_for(lambda: find_window(app, session), "native video")
            wait_for(lambda: frames, "frame trace (build with --features loopback-bench)")
            if size(surface) != (1280, 720):
                raise RuntimeError(f"unexpected output size {size(surface)}")
            time.sleep(seconds)
            if app.poll() is not None or not USER.IsWindowVisible(surface):
                raise RuntimeError("playback interrupted")
        finally:
            for child in reversed(children):
                if child.poll() is None:
                    child.kill()
                child.wait(timeout=5)
            for thread in threads:
                thread.join(timeout=1)
    if mirror:
        n = meta.get("mirrored", 0)
        print("Secondary images:", n, "main presents:", len(frames), flush=True)
        if n < len(frames) * 0.8:
            raise RuntimeError("mirror missing or too slow (rebuild with --features loopback-bench)")
    for row in frames:
        row["encoded_us"] = encoded[row["capture_us"]]
        if row["gpu"] == readback or row["stream"] != 0:
            raise RuntimeError("unexpected native presentation path")
    return frames


def analyze(frames, seconds):
    # Drop the first 1 s including layout and decoder bootstrap, and the
    # partial final second. Do not filter latency outliers or reorder frames.
    start = frames[0]["capture_us"] + 1_000_000
    end = start + (seconds-2)*1_000_000
    frames = [r for r in frames if start <= r["capture_us"] < end]
    if len(frames) < 2 or frames[-1]["capture_us"] < end - 250_000:
        raise RuntimeError("incomplete run")
    spans = {"encode": [], "post_encode": [], "end_to_end": [], "render_queue": []}
    for row in frames:
        a, b, c = row["capture_us"], row["encoded_us"], row["presented_us"]
        if not (a <= b <= c):
            raise RuntimeError("non-monotonic frame trace")
        spans["encode"].append((b-a)/1000)
        spans["post_encode"].append((c-b)/1000)
        spans["end_to_end"].append((c-a)/1000)
        spans["render_queue"].append(row["render_queue_us"]/1000)
    missing = frames[-1]["seq"] - frames[0]["seq"] + 1 - len(frames)
    fps = (len(frames)-1) * 1e6 / (frames[-1]["presented_us"] - frames[0]["presented_us"])
    return spans, missing, fps


def summarize(spans):
    return {key: {"n": len(data), "mean": round(mean(data), 3),
                  "p95": round(sorted(data)[math.ceil(0.95 * len(data))-1], 3)}
            for key, data in spans.items()}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--secs", type=int, default=10, choices=range(4, 31))
    parser.add_argument("--order", default="RGGR", help="G=GPU, R=CPU readback, M=GPU with a mirror (default: RGGR)")
    parser.add_argument("--encoder-cpu", type=int, choices=range(64), metavar="0..63",
                        help="optional diagnostic: pin only the synthetic host's encoding thread")
    parser.add_argument("--gate", action="store_true", help="fail on higher GPU mean/P95, more gaps, or >1%% lower FPS")
    args = parser.parse_args()
    if not re.fullmatch("[GRM]{1,16}", args.order):
        parser.error("--order expects 1–16 letters G, R or M")
    if args.gate and ("M" in args.order or args.order.count("G") != args.order.count("R")):
        parser.error("--gate only compares equal numbers of GPU and readback runs")
    if args.encoder_cpu is not None:
        print("Synthetic encoder logical CPU:", args.encoder_cpu, flush=True)
    pooled, gaps, rates = {}, {}, {}
    for label in args.order:
        run = run_session(args.secs, readback=label == "R", encoder_cpu=args.encoder_cpu, mirror=label == "M")
        spans, missing, fps = analyze(run, args.secs)
        for key, data in spans.items():
            pooled.setdefault(label, {}).setdefault(key, []).extend(data)
        gaps[label] = gaps.get(label, 0) + missing
        rates.setdefault(label, []).append(fps)
        print(PATHS[label], summarize(spans), "gaps", missing, "fps", round(fps, 2), flush=True)
    results = {label: summarize(data) for label, data in pooled.items()}
    summary = {}
    for label, report in results.items():
        print("combined", PATHS[label], report, "gaps", gaps[label], "fps", round(mean(rates[label]), 2))
        summary[PATHS[label]] = {"latency_ms": report, "gaps": gaps[label], "fps": mean(rates[label])}
    stamp = time.strftime("%Y%m%d-%H%M%SZ", time.gmtime())
    with tempfile.NamedTemporaryFile("w", encoding="utf-8", dir=artifact_dir("benchmarks"),
                                     prefix=f"playback-{stamp}-", suffix=".json", delete=False) as output:
        json.dump({"options": vars(args), "results": summary}, output, indent=2)
        output.write("\n")
    print("Summary:", Path(output.name).relative_to(ROOT))
    if {"G", "R"} <= results.keys():
        changes = {}
        for stage in ("end_to_end", "post_encode"):
            for metric in ("mean", "p95"):
                changes[f"{stage}_{metric}"] = 100 * (1 - results["G"][stage][metric] / results["R"][stage][metric])
        print("GPU latency reduction vs readback (%)", {k: round(v, 1) for k, v in changes.items()})
        if args.gate and (min(changes.values()) < 0 or mean(rates["G"]) < mean(rates["R"]) * 0.99
                          or gaps["G"] > gaps["R"]):
            raise SystemExit("regression detected")


if __name__ == "__main__":
    main()
