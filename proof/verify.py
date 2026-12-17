#!/usr/bin/env python3
"""DriftNet proof gate: the capture must equal the transmitted reference byte for byte."""
import sys

ref = open(sys.argv[1], "rb").read()
cap = open(sys.argv[2], "rb").read()
print("ref %d bytes, cap %d bytes" % (len(ref), len(cap)))
if not ref or not cap:
    print("FAIL: empty input")
    sys.exit(1)
if len(cap) != len(ref):
    print("FAIL: length mismatch")
    sys.exit(1)
if cap == ref:
    print("PASS: %d bytes identical" % len(cap))
else:
    i = next(i for i, (a, b) in enumerate(zip(ref, cap)) if a != b)
    print("FAIL: first diff at byte %d (frame %d ch %d)" % (i, i // 64, (i % 64) // 4))
    sys.exit(1)
