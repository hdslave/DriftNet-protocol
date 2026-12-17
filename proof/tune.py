#!/usr/bin/env python3
"""Find the smallest repeatably clean receiver buffer with a running 16-track (or stereo) sender."""
import argparse
from pathlib import Path
import re
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]


def check(log, status, seconds, device_frames=None, stereo=False):
    packets = re.findall(r"packets=\[(\d+), (\d+)\]", log)
    tag, width = ("M4 ", 57) if stereo else ("M1 ", 28)
    meters = [line.split() for line in log.splitlines() if line.startswith(tag)]
    if not packets or not meters:
        return "no complete receiver report"
    if status:
        return "receiver error or discontinuity"
    if device_frames is not None:
        periods = {int(row[8]) for row in meters if len(row) == width and row[8] != "0"}
        periods.update(map(int, re.findall(r"quantum=(\d+)f", log)))
        if periods != {device_frames}:
            return f"requested {device_frames} frames, observed {sorted(periods)}"
    # Permit startup and one pending pair at the end of the timed window.
    if min(map(int, packets[-1])) < seconds * 1000 - 100:
        return "short stream"
    if stereo:
        flows = re.findall(r"stereo: layout=(\w+) tracks_9_16_packets=\d+ missing_frames=(\d+)", log)
        if not flows or flows[-1][0] not in ("lr", "native"):
            return "sender used the mono track layout (STEREO TRACKS off?)"
        if int(flows[-1][1]):
            return "tracks 9-16 lost packets"
    active = set()
    for row in meters:
        if len(row) != width:
            return "incomplete meter snapshot"
        # Stereo peaks are L/R pairs per track, then the buses and the input.
        for i, value in enumerate(row[12:12 + (32 if stereo else 16)]):
            if float(value) > 0:
                active.add(i // 2 + 1 if stereo else i + 1)
    silent = sorted(set(range(1, 17)) - active)
    if silent:
        return f"no measurable signal on tracks {silent}"
    return None


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--seconds", type=int, default=60)
    p.add_argument("--repeat", type=int, default=2)
    p.add_argument("--latencies", type=int, nargs="+", default=[5, 4, 3, 2])
    p.add_argument("--group", default="0.0.0.0")
    p.add_argument("--port", type=int, default=5004)
    p.add_argument("--interface", default="0.0.0.0")
    p.add_argument("--device")
    p.add_argument("--stereo", action="store_true",
                   help="16 true stereo tracks, buses and the dry input (STEREO TRACKS on)")
    p.add_argument("--device-frames", type=int,
                   help="request a shared CoreAudio buffer size (can affect other apps)")
    args = p.parse_args()
    if args.seconds < 1 or args.repeat < 1 or not all(2 <= ms <= 100 for ms in args.latencies):
        p.error("use positive durations and repeats, and buffers from 2 to 100 ms")
    if args.device_frames is not None and not 32 <= args.device_frames <= 1024:
        p.error("use a device period of 32 to 1024 frames")
    root = ROOT / "proof/out"
    root.mkdir(exist_ok=True)
    run = Path(tempfile.mkdtemp(dir=root, prefix="tune-"))
    print(f"Silent CoreAudio trials, logs in {run}", flush=True)
    # The app runs with a bounded meter queue and a time-constrained worker.
    # Use the same scheduling path and keep logging off that worker.
    cmd = [ROOT / "rx/target/release/driftnet-rx", "--split", "--live", "--silent", "--meters",
           "--seconds", str(args.seconds), "--group", args.group, "--interface", args.interface,
           "--port", str(args.port)]
    if args.stereo:
        cmd += ["--buses", "--stereo"]
    if args.device:
        cmd += ["--device", args.device]
    if args.device_frames is not None:
        cmd += ["--device-frames", str(args.device_frames)]
    clean = set(args.latencies)
    normal = set(args.latencies)
    for trial in range(1, args.repeat + 1):
        for ms in args.latencies:
            path = run / f"{trial}-{ms}ms.log"
            with path.open("w") as log:
                result = subprocess.run(cmd + ["--latency-ms", str(ms)], stdout=log, stderr=subprocess.STDOUT,
                                        timeout=args.seconds + 10)
            report = path.read_text()
            reason = check(report, result.returncode, args.seconds, args.device_frames, args.stereo)
            periods = re.findall(r"quantum=(\d+)f", report)
            peak = re.findall(r"peak_ppm=(\d+)", report)
            corrections = re.findall(r"catchup_ms=(\d+)", report)
            caught_up = int(corrections[-1]) if corrections else None
            if caught_up != 0:
                normal.discard(ms)
            detail = "unknown" if caught_up is None else f"{caught_up} ms"
            print(f"Trial {trial}, {ms} ms  {reason or 'continuous'}  "
                  f"device {periods[-1] if periods else '?'} frames  "
                  f"peak correction {peak[-1] if peak else '?'} ppm  "
                  f"extra correction {detail}", flush=True)
            if reason:
                clean.discard(ms)
                if not re.search(r"playout: out=[1-9]", report):
                    raise SystemExit(f"No playout. Check the running sender and {path}")
    if not clean:
        raise SystemExit("No setting passed every trial. Check the logs before increasing the buffer.")
    if clean & normal:
        print(f"Lowest continuous setting with normal clock correction  --latency-ms {min(clean & normal)}")
    else:
        print(f"Lowest continuous setting  --latency-ms {min(clean)}")
        raise SystemExit("No setting verified with normal clock correction. Check clock rates and scheduling.")


if __name__ == "__main__":
    main()
