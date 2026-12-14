#!/usr/bin/env python3
"""Kernel boot / snapshot / restore / vsock-ping bench for flint-vmm.

  kerntest.py cold    <vmm> <kernel> <disk> <workdir>
  kerntest.py restore <vmm> <store> <workdir> <snapshot> <n>

cold: boots, times FLINT_READY and the first successful host->guest vsock
ping on port 1024, takes a snapshot via the control socket, prints timings,
then kills the VM. restore: restores the snapshot n times, timing each
restore-to-ping and checking the control socket reports a running VM.
"""
import json
import os
import socket
import subprocess
import sys
import time


def now_ms():
    return time.time() * 1000.0


def read_log(path):
    try:
        with open(path, "rb") as f:
            return f.read().decode(errors="replace")
    except FileNotFoundError:
        return ""


def wait_for(fn, timeout=30.0, interval=0.01):
    deadline = time.time() + timeout
    while time.time() < deadline:
        value = fn()
        if value:
            return value
        time.sleep(interval)
    return None


def vsock_ping(path, port=1024, timeout=5.0):
    """Firecracker hybrid-vsock handshake then a line ping."""
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(timeout)
    try:
        s.connect(path)
        s.sendall(f"CONNECT {port}\n".encode())
        ok = b""
        while b"\n" not in ok:
            chunk = s.recv(128)
            if not chunk:
                return None
            ok += chunk
        if not ok.startswith(b"OK "):
            return None
        s.sendall(b"ping\n")
        resp = b""
        while b"\n" not in resp and len(resp) < 64:
            chunk = s.recv(64)
            if not chunk:
                break
            resp += chunk
        return resp.decode(errors="replace").strip()
    except (OSError, socket.timeout):
        return None
    finally:
        s.close()


def control(path, request, timeout=10.0):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(timeout)
    try:
        s.connect(path)
        s.sendall((json.dumps(request) + "\n").encode())
        line = b""
        while b"\n" not in line:
            chunk = s.recv(4096)
            if not chunk:
                break
            line += chunk
        return json.loads(line.decode())
    finally:
        s.close()


def start(vmm, args, workdir, tag):
    out = open(os.path.join(workdir, f"{tag}.vmm.log"), "wb")
    t0 = now_ms()
    proc = subprocess.Popen(
        [vmm, *args],
        stdin=subprocess.DEVNULL,
        stdout=out,
        stderr=subprocess.STDOUT,
        cwd=workdir,
    )
    return proc, out, t0


def cold(vmm, kernel, disk, workdir):
    os.makedirs(workdir, exist_ok=True)
    store = os.path.join(workdir, "store")
    console = os.path.join(workdir, "console.log")
    vsock = os.path.join(workdir, "vsock.sock")
    ctl = os.path.join(workdir, "control.sock")
    for p in (console, vsock, ctl):
        try:
            os.unlink(p)
        except FileNotFoundError:
            pass
    args = [
        "--mem", "512",
        "--smp", "1",
        "--store", store,
        "--name", "kernel-bench",
        "--vsock-uds", vsock,
        "--control-sock", ctl,
        "--console-log", console,
        "--append", "init=/sbin/flint-init",
        kernel,
        disk,
    ]
    proc, out, t0 = start(vmm, args, workdir, "cold")

    ready = wait_for(lambda: "FLINT_READY" in read_log(console), timeout=40)
    t_ready = now_ms()

    ping = None
    t_ping = None
    def try_ping():
        nonlocal ping, t_ping
        ping = vsock_ping(vsock)
        if ping:
            t_ping = now_ms()
        return ping
    wait_for(try_ping, timeout=20)

    snap_result = None
    t_snap = None
    if ping:
        try:
            r = control(ctl, {"op": "snapshot", "name": "s"})
            snap_result = r
            t_snap = now_ms()
        except Exception as e:
            snap_result = {"error": str(e)}

    info = None
    try:
        info = control(ctl, {"op": "info"})
    except Exception as e:
        info = {"error": str(e)}

    print(f"cold: ready={bool(ready)} boot_to_ready_ms={t_ready - t0:.1f}")
    print(f"cold: ping={ping!r} boot_to_ping_ms={(t_ping - t0) if t_ping else float('nan'):.1f}")
    snapshot_ok = bool(snap_result and snap_result.get("ok"))
    snapshot_ms = snap_result.get("ms") if snapshot_ok else None
    print(f"cold: snapshot_ok={snapshot_ok} snapshot_ms={snapshot_ms}")
    print(f"cold: info={json.dumps(info)}")
    bootlog = read_log(console)
    for line in bootlog.splitlines():
        if "Linux version" in line:
            print(f"cold: version={line.split('Linux version ', 1)[1][:90].strip()}")
            break
    vmgen = [l for l in bootlog.splitlines() if "vmgen" in l.lower()]
    print(f"cold: vmgen_log_lines={len(vmgen)}")
    try:
        proc.terminate()
        proc.wait(timeout=5)
    except Exception:
        proc.kill()
    out.close()
    return 0 if ping and snap_result and snap_result.get("ok") else 1


def restore(vmm, store, workdir, snap, count):
    os.makedirs(workdir, exist_ok=True)
    results = []
    for i in range(count):
        console = os.path.join(workdir, f"r{i}.console.log")
        vsock = os.path.join(workdir, f"r{i}.vsock.sock")
        ctl = os.path.join(workdir, f"r{i}.control.sock")
        for p in (console, vsock, ctl):
            try:
                os.unlink(p)
            except FileNotFoundError:
                pass
        args = [
            "--restore", snap,
            "--store", store,
            "--name", f"bench-r{i}",
            "--vsock-uds", vsock,
            "--control-sock", ctl,
            "--console-log", console,
        ]
        proc, out, t0 = start(vmm, args, workdir, f"r{i}")
        got_info = wait_for(lambda: try_control(ctl), timeout=30)
        t_info = now_ms()
        ping = wait_for(lambda: vsock_ping(vsock), timeout=10)
        t_ping = now_ms()
        ok = bool(got_info and ping)
        results.append((t_info - t0, t_ping - t0, got_info, ping))
        print(
            f"restore {i + 1}: info_ms={t_info - t0:.1f} ping_ms={t_ping - t0:.1f} "
            f"info={json.dumps(got_info)} ping={ping!r}"
        )
        try:
            proc.terminate()
            proc.wait(timeout=5)
        except Exception:
            proc.kill()
        out.close()
    ok_count = sum(1 for r in results if r[2] and r[3])
    pings = [r[1] for r in results if r[3]]
    print(f"restored: {ok_count}/{count} ok, ping_ms min={min(pings):.1f} max={max(pings):.1f} mean={sum(pings)/len(pings):.1f}")
    return 0 if ok_count == count else 1


def try_control(path):
    try:
        if not os.path.exists(path):
            return None
        r = control(path, {"op": "info"}, timeout=2)
        return r if r.get("ok") else None
    except Exception:
        return None


def main():
    if len(sys.argv) < 2:
        print(__doc__)
        return 2
    mode = sys.argv[1]
    if mode == "cold":
        return cold(*sys.argv[2:6])
    if mode == "restore":
        return restore(sys.argv[2], sys.argv[3], sys.argv[4], sys.argv[5], int(sys.argv[6]))
    print(__doc__)
    return 2


if __name__ == "__main__":
    sys.exit(main())
