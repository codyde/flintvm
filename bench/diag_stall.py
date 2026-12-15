#!/usr/bin/env python3
"""Sample 20 restores -> first-reply wall times, with and without --no-reseed.
Used to characterise the rare ~1 s first-reply stall; note that a *cold* page
cache dominates the first restore of a series, so compare only after a warmup."""
import socket
import struct
import subprocess
import sys
import time
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
VMM = REPO / "target" / "release" / "flintvm-vmm"
STORE = Path.home() / "flint" / "work" / "bench" / "store"
WORK = Path("/tmp/flint-stall-probe")
WORK.mkdir(parents=True, exist_ok=True)
PING = struct.pack(">I", len(b'{"op":"ping"}')) + b'{"op":"ping"}'


def one(i, extra):
    uds = WORK / f"v{i}.sock"
    uds.unlink(missing_ok=True)
    log = WORK / f"l{i}.log"
    with open(log, "wb") as lf:
        p = subprocess.Popen(
            [str(VMM), "--restore", "bench", "--store", str(STORE), "--vsock-uds", str(uds), *extra],
            stdin=subprocess.DEVNULL, stdout=lf, stderr=subprocess.STDOUT)
    t0 = time.monotonic()
    wall = None
    while time.monotonic() - t0 < 10:
        s = socket.socket(socket.AF_UNIX)
        s.settimeout(0.5)
        try:
            s.connect(str(uds))
            s.sendall(b"CONNECT 5252\n")
            line = b""
            while not line.endswith(b"\n"):
                ch = s.recv(1)
                if not ch:
                    raise EOFError
                line += ch
            s.sendall(PING)
            hdr = s.recv(4)
            if not hdr:
                raise EOFError
            n = struct.unpack(">I", hdr)[0]
            body = b""
            while len(body) < n:
                body += s.recv(n - len(body))
            wall = (time.monotonic() - t0) * 1000
            break
        except (OSError, EOFError):
            pass
        finally:
            s.close()
        time.sleep(0.001)
    p.terminate()
    try:
        p.wait(timeout=5)
    except subprocess.TimeoutExpired:
        p.kill()
    uds.unlink(missing_ok=True)
    return wall


def main():
    for label, extra in (("default", []), ("--no-reseed", ["--no-reseed"])):
        walls = [one(i, extra) for i in range(20)]
        bad = [w for w in walls if w and w > 200]
        med = sorted(w for w in walls if w)[len(walls) // 2]
        print(f"{label:12s} wall ms: {[None if w is None else round(w,1) for w in walls]}")
        print(f"{label:12s} median={med and round(med,1)}  >200ms: {len(bad)}/{len(walls)}")


if __name__ == "__main__":
    main()
