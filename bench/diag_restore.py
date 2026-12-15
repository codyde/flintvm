#!/usr/bin/env python3
"""Diagnose the stages of a restore: process start -> VMM running event ->
vsock CONNECT accepted -> OK -> first agent pong.

    python3 bench/diag_restore.py [--n 10] [--snapshot bench] [--store DIR]

Everything is printed per attempt (ms since Popen) plus the medians, so a fixed
delay (reactor tick, agent readiness, retry backoff) is visible instead of being
hidden inside one "restore takes N ms" number.
"""

import argparse
import json
import socket
import statistics
import struct
import subprocess
import sys
import threading
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parent
VMM = REPO / "target" / "release" / "flintvm-vmm"
STORE = Path.home() / "flint" / "work" / "bench" / "store"
WORK = Path("/tmp/flint-restore-diag")
PING = struct.pack(">I", len(b'{"op":"ping"}')) + b'{"op":"ping"}'


def read_frame(s, deadline):
    hdr = b""
    while len(hdr) < 4:
        left = deadline - time.monotonic()
        if left <= 0:
            raise TimeoutError("header")
        s.settimeout(left)
        hdr += s.recv(4 - len(hdr))
    n = struct.unpack(">I", hdr)[0]
    body = b""
    while len(body) < n:
        left = deadline - time.monotonic()
        if left <= 0:
            raise TimeoutError("body")
        s.settimeout(left)
        body += s.recv(n - len(body))
    return json.loads(body)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--n", type=int, default=10)
    ap.add_argument("--snapshot", default="bench")
    ap.add_argument("--store", default=str(STORE))
    ap.add_argument("--vmm", default=str(VMM))
    args = ap.parse_args()
    WORK.mkdir(parents=True, exist_ok=True)
    rows = []
    for i in range(args.n):
        uds = WORK / f"v{i}.sock"
        ctl = WORK / f"c{i}.sock"
        log = WORK / f"log{i}.txt"
        for f in (uds, ctl):
            f.unlink(missing_ok=True)
        t0 = time.monotonic()
        with open(log, "wb") as logf:
            p = subprocess.Popen(
                [args.vmm, "--restore", args.snapshot, "--store", args.store,
                 "--vsock-uds", str(uds), "--control-sock", str(ctl)],
                stdin=subprocess.DEVNULL, stdout=logf, stderr=subprocess.STDOUT,
                start_new_session=True,
            )
        ev = {"running": None, "restore_line": None}

        def tail():
            try:
                with open(log, "rb") as fh:
                    for raw in fh:
                        line = raw.decode(errors="replace").strip()
                        now = time.monotonic()
                        if '"event":"running"' in line and ev["running"] is None:
                            ev["running"] = now
                        if "Restore-time" in line and ev["restore_line"] is None:
                            ev["restore_line"] = (now, line)
            except OSError:
                pass

        th = threading.Thread(target=tail, daemon=True)
        th.start()
        attempts = 0
        stage = {}
        deadline = t0 + 15
        while time.monotonic() < deadline:
            attempts += 1
            s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            s.settimeout(3.0)
            try:
                s.connect(str(uds))
            except OSError:
                s.close()
                time.sleep(0.0005)
                continue
            stage["connect"] = time.monotonic()
            try:
                s.sendall(b"CONNECT 5252\n")
                line = b""
                while not line.endswith(b"\n"):
                    ch = s.recv(1)
                    if not ch:
                        raise EOFError("closed before OK")
                    line += ch
                stage["ok"] = time.monotonic()
                payload = PING
                s.sendall(payload)
                # Short per-attempt deadline: a ping that the VMM drops while the
                # guest is still coming up must be retried on a new connection, not
                # hold this one for the global budget.
                reply = read_frame(s, min(t0 + 15, time.monotonic() + 2.0))
                stage["pong"] = time.monotonic()
                stage["reply"] = reply
            except (OSError, EOFError, TimeoutError, ValueError) as e:
                stage.setdefault("errors", []).append((round((time.monotonic() - t0) * 1000, 2), repr(e)))
            finally:
                s.close()
            if "pong" in stage:
                break
        try:
            p.wait(timeout=10)
        except subprocess.TimeoutExpired:
            p.kill()
        th.join(timeout=1)
        ms = lambda k: round((stage[k] - t0) * 1000, 2) if k in stage else None
        row = {
            "i": i,
            "running_event": round((ev["running"] - t0) * 1000, 2) if ev["running"] else None,
            "vmm_restore_time": ev["restore_line"][1].split("=")[-1].strip() if ev["restore_line"] else None,
            "connect": ms("connect"),
            "ok": ms("ok"),
            "pong": ms("pong"),
            "attempts": attempts,
            "failed_attempts": len(stage.get("errors", [])),
            "errors": stage.get("errors", [])[:3],
            "guest_uptime": (stage.get("reply") or {}).get("uptime_ms"),
        }
        rows.append(row)
        print(json.dumps(row))
        for f in (uds, ctl):
            f.unlink(missing_ok=True)
        print(f"  log: {log}")

    def med(key):
        vals = [r[key] for r in rows if r.get(key) is not None]
        return round(statistics.median(vals), 2) if vals else None

    print("\nmedians (ms since Popen):")
    for k in ("running_event", "connect", "ok", "pong"):
        print(f"  {k:14s} {med(k)}")
    print(f"  failed attempts {med('failed_attempts')}")


if __name__ == "__main__":
    main()
