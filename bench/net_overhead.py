#!/usr/bin/env python3
"""Measure the egress policy's cost on the real gateway (M1).

Boots one VM, serves a 50 MiB blob from host loopback (10.0.2.2 from the guest)
and alternates `full` and `allow:10.0.2.2/32` downloads, reporting the best and
median throughput of each mode plus tiny-GET latency. Waits (optionally) for a
quiet host first, because a shared Mac swings these numbers by 3x.

    python3 bench/net_overhead.py --wait-quiet 600

The policy is checked per connection, not per packet, so the expected delta is
inside run-to-run noise; this script exists to show that with numbers instead of
assertions.
"""

import argparse
import http.server
import os
import shutil
import statistics
import subprocess
import sys
import threading
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from net_policy_e2e import Vm, loadavg, foreign_vmms, serve_dir  # noqa: E402

REPO = Path(__file__).resolve().parent.parent
WORK = Path("/tmp/flint-overhead")


def download(vm, url, timeout=120):
    t0 = time.monotonic() * 1000
    code, out, err = vm.exec(["sh", "-c", f"wget -qO /dev/null {url}"], timeout=timeout)
    dt = time.monotonic() * 1000 - t0
    return (50 * 1024) / (dt / 1000.0) / 1024.0 if code == 0 and dt > 0 else None  # MiB/s


def tiny(vm, url, n=20):
    t0 = time.monotonic() * 1000
    code, out, err = vm.exec(
        ["sh", "-c", f"for i in $(seq {n}); do wget -qO /dev/null {url} || exit 1; done"]
    )
    dt = time.monotonic() * 1000 - t0
    return dt / n if code == 0 else None


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--rounds", type=int, default=6)
    ap.add_argument("--wait-quiet", type=int, default=0,
                    help="seconds to wait for load<8 and no foreign VMMs")
    ap.add_argument("--force", action="store_true")
    a = ap.parse_args()

    if a.wait_quiet and not a.force:
        t0 = time.monotonic()
        while True:
            load, vmms = loadavg(), foreign_vmms()
            if load < 8 and vmms == 0:
                break
            if time.monotonic() - t0 > a.wait_quiet:
                print(f"no quiet window after {a.wait_quiet}s (load {load:.1f}, {vmms} VMMs)")
                break
            time.sleep(15)

    www = WORK / "www"
    shutil.rmtree(www, ignore_errors=True)
    www.mkdir(parents=True)
    (www / "tiny.txt").write_text("tiny")
    (www / "blob.bin").write_bytes(os.urandom(50 * 1024 * 1024))
    srv, port = serve_dir(str(www))

    load, vmms = loadavg(), foreign_vmms()
    clean = load < 8 and vmms == 0
    print(f"environment: load {load:.2f}, {vmms} flint-vmm processes -> "
          f"{'CLEAN' if clean else 'DIRTY'}")

    vm = Vm("overhead", policy="allow:10.0.2.2/32")
    try:
        blob = f"http://10.0.2.2:{port}/blob.bin"
        t = f"http://10.0.2.2:{port}/tiny.txt"
        vm.exec(["sh", "-c", "wget -qO /dev/null " + t])  # warm up

        res = {"full": {"bw": [], "lat": []}, "allow": {"bw": [], "lat": []}}
        for r in range(a.rounds):
            order = ("full", "allow") if r % 2 == 0 else ("allow", "full")
            for mode in order:
                vm.control({"op": "net_policy",
                            "spec": "full" if mode == "full" else "allow:10.0.2.2/32"})
                bw = download(vm, blob)
                lat = tiny(vm, t)
                if bw:
                    res[mode]["bw"].append(bw)
                if lat:
                    res[mode]["lat"].append(lat)
                print(f"  round {r + 1} {mode:5s} " +
                      (f"{bw:7.1f} MiB/s" if bw else "   failed   ") +
                      (f"  {lat:6.2f} ms/get" if lat else ""))
    finally:
        vm.stop()
        srv.shutdown()

    print()
    full_bw, allow_bw = max(res["full"]["bw"]), max(res["allow"]["bw"])
    full_med, allow_med = statistics.median(res["full"]["bw"]), statistics.median(res["allow"]["bw"])
    full_lat, allow_lat = statistics.median(res["full"]["lat"]), statistics.median(res["allow"]["lat"])
    print(f"50 MiB download : full {full_bw:7.1f} best / {full_med:7.1f} median MiB/s")
    print(f"                : allow {allow_bw:7.1f} best / {allow_med:7.1f} median MiB/s")
    print(f"allow vs full   : {(allow_bw / full_bw - 1) * 100:+.1f}% best, "
          f"{(allow_med / full_med - 1) * 100:+.1f}% median")
    print(f"tiny GET        : full {full_lat:.2f} ms, allow {allow_lat:.2f} ms "
          f"({allow_lat - full_lat:+.2f} ms)")
    print(f"load {loadavg()[0]:.2f}, {foreign_vmms()} VMMs at the end")


if __name__ == "__main__":
    main()
