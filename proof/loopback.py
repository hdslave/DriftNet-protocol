#!/usr/bin/env python3
"""Exercise 16, 22 or 40 channels on loopback with a file, a timer or silent CoreAudio."""
import argparse
import os
import pathlib
import subprocess
import tempfile
import time

root = pathlib.Path(__file__).resolve().parents[1]
parser = argparse.ArgumentParser()
parser.add_argument("--seconds", type=int, default=15)
parser.add_argument("--latencies", type=int, nargs="+", default=[5, 4, 3, 2])
mode = parser.add_mutually_exclusive_group()
mode.add_argument("--file", action="store_true", help="bit-exact capture instead of playout")
mode.add_argument("--coreaudio", action="store_true", help="run the real device callback with silent output")
parser.add_argument("--v0", action="store_true")
parser.add_argument("--buses", action="store_true", help="add the six-channel bus flow (22 channels)")
parser.add_argument("--vban", action="store_true", help="Emberline TRACKS on one VBAN socket")
parser.add_argument("--native", action="store_true", help="as --stereo, at the SP-16's own 44.1 kHz")
parser.add_argument("--stereo", action="store_true", help="16 true stereo tracks, buses and the dry input (40 channels)")
parser.add_argument("--repair", action="store_true", help="with --stereo or --native, send and use repair packets")
parser.add_argument("--drop", type=int, default=0, metavar="TICKS", help="with them, lose one packet every TICKS ticks")
args = parser.parse_args()
if args.vban and (args.v0 or args.repair or args.drop):
    parser.error("VBAN cannot use v0, RTP repair or RTP loss injection")
args.native |= args.vban
args.stereo |= args.native
base = root / "proof/out"
base.mkdir(exist_ok=True)
fail = False
for ms in args.latencies:
    run = pathlib.Path(tempfile.mkdtemp(dir=base, prefix=f"{ms}ms-"))
    print(run, flush=True)
    port = str(20000 + os.getpid() % 20000)
    ready = run / "ready"
    capture = run / "cap.raw"
    ref = run / "ref.raw"
    cmd = [root / "rx/target/release/driftnet-rx", "--group", "127.0.0.1",
           "--port", port, "--latency-ms", str(ms), "--seconds", str(args.seconds + int(args.file))]
    tx = [root / "tx/driftnet-tx", "-g", "127.0.0.1", "-p", port,
          "-d", str(args.seconds + int(not args.file))]
    if not args.v0:
        cmd += ["--split"]
        tx += ["-s"]
    if args.buses or args.stereo:
        cmd += ["--buses"]
        tx += ["-B"]
    if args.stereo:
        cmd += ["--stereo"]
        tx += ["-N" if args.native else "-S"]
        if args.vban:
            cmd += ["--vban"]
            tx += ["-V"]
        if args.repair:
            cmd += ["--repair"]
            tx += ["-P"]
        if args.drop:
            tx += ["-X", str(args.drop)]
    if args.file:
        cmd += ["-o", capture]
        tx += ["-r", ref]
    else:
        cmd += ["--live", "--silent"] if args.coreaudio else ["--null"]
    with (run / "rx.log").open("w") as log, (run / "tx.log").open("w") as txlog:
        with subprocess.Popen(cmd, stderr=log, env=dict(os.environ, DRIFTNET_READY_FILE=str(ready))) as rx:
            deadline = time.monotonic() + 5
            while not ready.exists() and time.monotonic() < deadline and rx.poll() is None:
                time.sleep(0.002)
            if not ready.exists():
                rx.terminate()
                raise SystemExit((run / "rx.log").read_text() or "receiver failed to start")
            subprocess.run(tx, stderr=txlog, check=True, timeout=args.seconds+10)
            rc = rx.wait(timeout=5)
    print((run / "rx.log").read_text(), (run / "tx.log").read_text(), flush=True)
    if args.file:
        subprocess.run(["python3", root / "proof/verify.py", ref, capture], check=True)
    fail |= rc != 0
raise SystemExit(int(fail))
