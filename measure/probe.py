"""How long this machine itself makes a small program wait, once a second:
for one 4 KB write to reach the disk, and to wake up from a 1 ms sleep."""
import json, os, signal, sys, time
rows = []
def finish(*_):
    for name, i in (("disk", 1), ("wake", 2)):
        v = sorted(r[i] for r in rows)
        if v:
            q = lambda p: round(1000 * v[min(len(v) - 1, int(p * len(v)))], 2)
            print("PROBE", sys.argv[1], name, json.dumps({"n": len(v), "p50_ms": q(.5), "p95_ms": q(.95), "p99_ms": q(.99), "max_ms": q(1), "over_25_ms": sum(x > .025 for x in v)}), flush=True)
    sys.exit()
signal.signal(signal.SIGTERM, finish)
f = os.open("/var/tmp/probe.bin", os.O_WRONLY | os.O_CREAT)
while True:
    a = time.monotonic(); os.pwrite(f, os.urandom(4096), 0); os.fdatasync(f)
    b = time.monotonic(); time.sleep(0.001)
    c = time.monotonic(); rows.append((time.time(), b - a, c - b - 0.001)); time.sleep(1)
