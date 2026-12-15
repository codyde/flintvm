#!/usr/bin/env python3
"""When does a restored guest start accepting? CONNECT at a fixed delay after
Popen, without any earlier connection that could mask readiness."""
import socket
import subprocess
import sys
import time
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
VMM = REPO / "target" / "release" / "flintvm-vmm"
STORE = Path.home() / "flint" / "work" / "bench" / "store"
WORK = Path("/tmp/flint-delay-probe")
WORK.mkdir(parents=True, exist_ok=True)


def conn_ok(uds, timeout=5.0):
    t0 = time.monotonic()
    s = socket.socket(socket.AF_UNIX)
    s.settimeout(timeout)
    s.connect(str(uds))
    tc = time.monotonic()
    s.sendall(b"CONNECT 5252\n")
    line = b""
    while not line.endswith(b"\n"):
        ch = s.recv(1)
        if not ch:
            raise EOFError
        line += ch
    to = time.monotonic()
    s.close()
    return (tc - t0) * 1000, (to - tc) * 1000


def main():
    delays = [float(x) for x in (sys.argv[1:] or ["0.05", "0.10", "0.15", "0.20", "0.30", "0.50", "1.0"])]
    for delay in delays:
        uds = WORK / f"v{delay}.sock"
        uds.unlink(missing_ok=True)
        log = WORK / f"l{delay}.log"
        with open(log, "wb") as lf:
            p = subprocess.Popen(
                [str(VMM), "--restore", "bench", "--store", str(STORE), "--vsock-uds", str(uds)],
                stdin=subprocess.DEVNULL, stdout=lf, stderr=subprocess.STDOUT)
        t0 = time.monotonic()
        time.sleep(delay)
        try:
            c, ok = conn_ok(uds)
            print(f"connect at +{delay*1000:4.0f} ms: connect={c:6.1f} OK={ok:7.1f} ms")
        except Exception as e:
            print(f"connect at +{delay*1000:4.0f} ms: {e!r}")
        p.terminate()
        try:
            p.wait(timeout=5)
        except subprocess.TimeoutExpired:
            p.kill()
        uds.unlink(missing_ok=True)


if __name__ == "__main__":
    main()
