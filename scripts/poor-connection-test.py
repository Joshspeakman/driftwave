#!/usr/bin/env python3
"""How the headless player rides out a poor connection: seven cases, 90 s each, run side by side.

A local live MP3 source (scripts/poor-connection-server.py) holds data back the way a bad link does: it arrives late,
in a burst, unless the connection is gone. For each case: when the first sound came, each dropout (when, how long,
and whether a reconnect happened during it), and the total silence.

Usage: scripts/poor-connection-test.py [player]   (default: the release driftwave-player in CARGO_TARGET_DIR, or
~/ProjectBuilds/shortwave-macos/rust-target). Needs ffmpeg for the tone. Silent, as every test run.
Numbers on the Mac, 2026-12-03 (1.5 s start and 20 s read wait -> 5 s start, growing, 8 s), in the commit
"A bigger cushion for poor connections". The first sound here waits for the whole start cushion because this source
sends 4 s on connect; real stations send more, and start about as soon as before.
"""
import concurrent.futures as cf, json, os, subprocess, sys, tempfile, time

HERE = os.path.dirname(os.path.abspath(__file__))
target = os.environ.get("CARGO_TARGET_DIR", os.path.expanduser("~/ProjectBuilds/shortwave-macos/rust-target"))
exe = "driftwave-player.exe" if os.name == "nt" else "driftwave-player"
PLAYER = sys.argv[1] if len(sys.argv) > 1 else os.path.join(target, "release", exe)
RUN = 90.0
CASES = [
    ("good connection", ["--mode", "none"]),
    ("3 s stalls every 12 s", ["--mode", "stalls", "--period", "12", "--stall", "3"]),
    ("7 s stalls every 20 s", ["--mode", "stalls", "--period", "20", "--stall", "7"]),
    ("12% less than the bitrate", ["--mode", "slow", "--rate", "14000"]),
    ("8 s blackout", ["--mode", "blackout", "--at", "20", "--stall", "8"]),
    ("25 s blackout", ["--mode", "blackout", "--at", "20", "--stall", "25"]),
    ("connection reset", ["--mode", "reset", "--at", "20"]),
    ("dead connection", ["--mode", "dead", "--at", "20"]),
]


def one(i, name, opts, media):
    port = 8790 + i
    srv = subprocess.Popen([sys.executable, "-I", os.path.join(HERE, "poor-connection-server.py"), "--media", media, "--port", str(port)] + opts,
                           stdout=subprocess.PIPE, text=True)
    srv.stdout.readline()
    t0 = time.time()
    p = subprocess.Popen([PLAYER, "-playURL", f"http://127.0.0.1:{port}/live", "-quitAfter", str(RUN), "-noProbe"], stderr=subprocess.PIPE, text=True)
    first, gaps, cur = None, [], None
    for line in p.stderr:
        t = time.time() - t0
        if "state playing" in line:
            if first is None:
                first = t
            elif cur:
                gaps.append((cur[0], t - cur[0], cur[1]))
                cur = None
        elif "state loading" in line and first is not None:
            cur = [t, "underrun"]
        elif "reconnecting" in line and cur:
            cur[1] = "reconnect"
    p.wait()
    srv.terminate()
    if cur:
        gaps.append((cur[0], RUN - cur[0], cur[1] + ", to the end"))
    return name, first, gaps


def main():
    if not os.path.exists(PLAYER):
        sys.exit(f"no player at {PLAYER}: cargo build --release -p driftwave-audio --bin driftwave-player")
    with tempfile.TemporaryDirectory() as d:
        media = os.path.join(d, "tone.mp3")
        subprocess.run(["ffmpeg", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=44100:duration=60",
                        "-c:a", "libmp3lame", "-b:a", "128k", "-ac", "2", media], check=True)
        with cf.ThreadPoolExecutor(len(CASES)) as ex:
            results = list(ex.map(lambda a: one(a[0], *a[1], media), enumerate(CASES)))
    print(f"{'case':28} {'first sound':>11}  dropouts  silence  longest")
    for name, first, gaps in results:
        f = f"{first:.1f} s" if first is not None else "never"
        print(f"{name:28} {f:>11}  {len(gaps):8}  {sum(g[1] for g in gaps):5.1f} s  {max((g[1] for g in gaps), default=0):5.1f} s"
              + (f"  ({', '.join(sorted({g[2] for g in gaps}))})" if gaps else ""))


if __name__ == "__main__":
    main()
