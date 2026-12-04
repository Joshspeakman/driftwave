#!/usr/bin/env python3
"""A live Icecast-like MP3 source with a bad connection, for measuring Driftwave's buffering.

The stream has a live position (16,000 bytes a second, 128 kbps, from START). A new connection gets a burst of the
last --burst bytes, then live data as it's made. Each connection has a queue: data is made into it in real time,
and the impairment decides when it's sent, so late data arrives as a catch-up burst, as it does over TCP; nothing
is lost unless the connection closes. Like Icecast, a client whose queue passes --queue-limit is dropped.

Modes (--mode):
  none       a good connection
  stalls     every --period s, nothing is sent for --stall s (then it all comes at once)
  slow       at most --rate bytes a second (below the stream's 16,000)
  blackout   once, --at s after START, nothing for --stall s on any connection open then
  reset      once, --at s after START, every open connection is closed (RST)
  dead       once, --at s after START, every open connection goes silent for good (no close, as a connection lost
             to a Wi-Fi roam or a NAT timeout); new connections work
Usage: poor-connection-server.py --media tone.mp3 --port 8790 --mode stalls (scripts/poor-connection-test.py runs it)
"""
import argparse, socket, struct, threading, time

ap = argparse.ArgumentParser()
ap.add_argument("--media", required=True)
ap.add_argument("--port", type=int, default=8790)
ap.add_argument("--mode", default="none", choices=["none", "stalls", "slow", "blackout", "reset", "dead"])
ap.add_argument("--period", type=float, default=12.0)
ap.add_argument("--stall", type=float, default=3.0)
ap.add_argument("--rate", type=float, default=14000.0)
ap.add_argument("--at", type=float, default=20.0)
ap.add_argument("--burst", type=int, default=65536)
ap.add_argument("--queue-limit", type=int, default=524288)
args = ap.parse_args()

BPS = 16000
DATA = open(args.media, "rb").read()
START = time.time()
lock = threading.Lock()
conns = []


def live_pos():
    return int((time.time() - START) * BPS)


def bytes_between(a, b):
    out = bytearray()
    while a < b:
        i = a % len(DATA)
        n = min(b - a, len(DATA) - i)
        out += DATA[i:i + n]
        a += n
    return bytes(out)


def blocked(now):
    """True while this mode sends nothing."""
    t = now - START
    if args.mode == "stalls":
        return (t % args.period) >= args.period - args.stall
    if args.mode == "blackout":
        return args.at <= t < args.at + args.stall
    return False


def serve(c, addr):
    born = time.time()
    try:
        req = b""
        while b"\r\n\r\n" not in req:
            d = c.recv(4096)
            if not d:
                return
            req += d
        c.sendall(b"HTTP/1.0 200 OK\r\nContent-Type: audio/mpeg\r\nicy-br: 128\r\nicy-name: Impaired\r\n\r\n")
        made = max(0, live_pos() - args.burst)
        queue = bytearray()
        sent_window = []  # (time, bytes) for the slow cap
        with lock:
            conns.append(c)
        while True:
            now = time.time()
            p = live_pos()
            if p > made:
                queue += bytes_between(made, p)
                made = p
            if len(queue) > args.queue_limit:
                print(f"{now - START:7.2f} dropping {addr} (queue {len(queue)})", flush=True)
                return
            if args.mode == "dead" and born < START + args.at <= now:
                time.sleep(0.2)
                continue
            if queue and not blocked(now):
                budget = len(queue)
                if args.mode == "slow":
                    sent_window = [(t, n) for t, n in sent_window if now - t < 1.0]
                    budget = max(0, int(args.rate) - sum(n for _, n in sent_window))
                    budget = min(budget, len(queue), 4096)
                if budget:
                    c.sendall(bytes(queue[:budget]))
                    del queue[:budget]
                    sent_window.append((now, budget))
            time.sleep(0.02)
    except (BrokenPipeError, ConnectionResetError, OSError):
        pass
    finally:
        with lock:
            if c in conns:
                conns.remove(c)
        try:
            c.close()
        except OSError:
            pass


def resetter():
    if args.mode != "reset":
        return
    time.sleep(max(0, START + args.at - time.time()))
    with lock:
        for c in list(conns):
            c.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
            c.close()
            conns.remove(c)
    print(f"{time.time() - START:7.2f} reset every connection", flush=True)


s = socket.socket()
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(("127.0.0.1", args.port))
s.listen(8)
threading.Thread(target=resetter, daemon=True).start()
print(f"ready on {args.port} mode {args.mode}", flush=True)
while True:
    c, a = s.accept()
    print(f"{time.time() - START:7.2f} connection from {a}", flush=True)
    threading.Thread(target=serve, args=(c, a), daemon=True).start()
