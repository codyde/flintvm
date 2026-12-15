#!/usr/bin/env python3
"""Is the ~200 ms host->guest CONNECT latency restore-specific or a fixed
per-connection cost? Measure CONNECT->OK after a deliberate delay, on a restored
guest and on a freshly booted guest.
"""

import socket
import struct
import subprocess
import sys
import time
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
VMM = REPO / "target" / "release" / "flintvm-vmm"
ASSETS = Path.home() / "flint" / "assets"
BENCH = Path.home() / "flint" / "work" / "bench"
STORE = BENCH / "store"
ROOTFS = BENCH / "rootfs" / "alpine-agent.ext4"
WORK = Path("/tmp/flint-cxdiag")
PING = struct.pack(">I", len(b'{"op":"ping"}')) + b'{"op":"ping"}'


def conn_ok(uds, timeout=5.0):
    t0 = time.monotonic()
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(timeout)
    s.connect(str(uds))
    t_conn = time.monotonic()
    s.sendall(b"CONNECT 5252\n")
    line = b""
    while not line.endswith(b"\n"):
        ch = s.recv(1)
        if not ch:
            raise EOFError("closed")
        line += ch
    t_ok = time.monotonic()
    s.sendall(PING)
    hdr = s.recv(4)
    n = struct.unpack(">I", hdr)[0]
    body = b""
    while len(body) < n:
        body += s.recv(n - len(body))
    t_pong = time.monotonic()
    s.close()
    return (t_conn - t0) * 1000, (t_ok - t_conn) * 1000, (t_pong - t_ok) * 1000


def ping_wait(uds, t0, deadline=10.0):
    while time.monotonic() - t0 < deadline:
        try:
            c, ok, pong = conn_ok(uds, timeout=2.0)
            if c > 0:
                return time.monotonic() - t0
        except (OSError, EOFError):
            pass
        time.sleep(0.001)
    return None


def run(tag, restore, delay):
    WORK.mkdir(parents=True, exist_ok=True)
    uds = WORK / f"{tag}.sock"
    uds.unlink(missing_ok=True)
    args = [VMM]
    if restore:
        args += ["--restore", "bench", "--store", str(STORE)]
    else:
        args += ["--mem", "512", "--smp", "1", "--store", str(STORE),
                 "--append", "init=/sbin/flint-agent flint.hostname=diag",
                 str(ASSETS / "vmlinux-flint"), str(ROOTFS)]
    args += ["--vsock-uds", str(uds)]
    log = WORK / f"{tag}.log"
    with open(log, "wb") as lf:
        p = subprocess.Popen(args, stdin=subprocess.DEVNULL, stdout=lf,
                             stderr=subprocess.STDOUT, start_new_session=True)
    t0 = time.monotonic()
    ready = ping_wait(uds, t0)
    time.sleep(delay)
    try:
        c, ok, pong = conn_ok(uds)
        print(f"{tag:22s} first-ready={ready and round(ready*1000,1)} ms  "
              f"after +{delay:4.2f}s: connect={c:6.1f} OK={ok:7.1f} pong={pong:5.1f} ms")
    except Exception as e:
        print(f"{tag}: second connect failed: {e!r}")
    finally:
        p.terminate()
        try:
            p.wait(timeout=5)
        except subprocess.TimeoutExpired:
            p.kill()
        uds.unlink(missing_ok=True)


def main():
    for d in (0.0, 0.3, 1.0, 3.0):
        run(f"restore+d{d}", True, d)
    for d in (0.0, 0.3, 1.0, 3.0):
        run(f"boot+d{d}", False, d)


if __name__ == "__main__":
    main()
