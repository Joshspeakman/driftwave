#!/usr/bin/env python3
"""Checks a capture of what Driftwave sent to the output (DRIFTWAVE_OUTPUT_WAV) against the tone that was played.

usage: tone-check.py capture.wav --left 440 --right 660 --sound 12 [--gap 2] [--edge 0.08] [--noisy]

Passes when each channel has its pitch (within 1 Hz), the sound lasts --sound seconds (within 0.3), there is exactly
one silence of --gap seconds inside it (a pause) or none, and the waveform makes no jump anywhere but at the very
start and end of the sound (--edge seconds; lossy codecs ring there). A jump is a second difference more than three
times a clean sine's largest: a click, a dropped block or a bad join. --noisy skips that for a codec whose own
noise is that rough (ADPCM's four bits a sample). With --gap, a silence under 0.1 s is allowed besides the pause: a
seek empties the queue and the new place takes a moment to arrive. No modules beyond Python's own.
"""
import argparse, array, math, struct, sys

p = argparse.ArgumentParser()
p.add_argument("capture")
p.add_argument("--left", type=float, required=True)
p.add_argument("--right", type=float, required=True)
p.add_argument("--sound", type=float, required=True)
p.add_argument("--gap", type=float, default=0.0)
p.add_argument("--edge", type=float, default=0.08)
p.add_argument("--noisy", action="store_true")
a = p.parse_args()

b = open(a.capture, "rb").read()
ch = struct.unpack("<H", b[22:24])[0]
rate = struct.unpack("<I", b[24:28])[0]
x = array.array("f")
x.frombytes(b[44:44 + (len(b) - 44) // 4 * 4])
n = len(x) // ch
loud = [i for i in range(n) if abs(x[i * ch]) > 1e-4 or abs(x[i * ch + ch - 1]) > 1e-4]
problems = []
if not loud:
    print("FAIL the capture is silent")
    sys.exit(1)
first, last = loud[0], loud[-1]
gaps = []
prev = first
for i in loud[1:]:
    if i - prev > rate * 0.005:
        gaps.append((prev, i))
    prev = i
sound = (last - first + 1) / rate
if abs(sound - a.sound) > 0.3:
    problems.append(f"the sound lasts {sound:.2f}s, not {a.sound:.2f}s")
if a.gap > 0:
    long = [g for g in gaps if (g[1] - g[0]) / rate >= 0.1]
    if len(long) != 1 or abs((long[0][1] - long[0][0]) / rate - a.gap) > 0.3:
        problems.append(f"expected one {a.gap:.1f}s silence, found {[round((e - s) / rate, 2) for s, e in gaps]}")
elif gaps:
    problems.append(f"silences inside the sound: {[round((e - s) / rate, 2) for s, e in gaps]}")
# Where a jump is expected: the ends of the sound, and either side of a pause (the fade is a ramp, not a jump, but a
# lossy codec's own ringing at a seek's join is allowed the same margin).
edges = [first, last] + [v for g in gaps for v in g]
for c, want in ((0, a.left), (ch - 1, a.right)):
    y = x[c::ch][first:last + 1]
    amp = max(abs(v) for v in y)
    lo, hi = int(len(y) * 0.1), int(len(y) * 0.9)
    cross = [i for i in range(lo, hi) if y[i - 1] < 0 <= y[i]]
    spans = sorted(cross[i + 1] - cross[i] for i in range(len(cross) - 1))
    period = spans[len(spans) // 2] if spans else 0
    near = [s for s in spans if abs(s - period) <= 2]
    hz = rate / (sum(near) / len(near)) if near else 0
    if abs(hz - want) > 1.0:
        problems.append(f"channel {c}: {hz:.1f} Hz, not {want:.0f} Hz")
    clean = amp * (2 * math.pi * want / rate) ** 2
    bad = []
    for i in range(1, len(y) - 1):
        if not a.noisy and abs(y[i + 1] - 2 * y[i] + y[i - 1]) > 3 * clean:
            at = first + i
            if all(abs(at - e) > a.edge * rate for e in edges):
                bad.append(round(i / rate, 3))
    if bad:
        problems.append(f"channel {c}: {len(bad)} jumps inside the sound, first at {bad[0]}s")
if problems:
    print("FAIL " + "; ".join(problems))
    sys.exit(1)
print(f"ok {sound:.2f}s at {rate} Hz")
