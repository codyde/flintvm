#!/usr/bin/env python3
"""Multi-vCPU snapshot/restore/fork stress test (runs on the macOS HVF testbed).

Directly drives flint-vmm (same harness helpers as bench/bench.py) for 1..4 vCPU
guests, in busy (one pinned spinner per vCPU) and idle (WFI) states:

  snapshot -> restore + 2 concurrent forks -> verify each clone -> stop

Each clone must report the right `nproc`, show every CPU's /proc/stat non-idle
counters advancing, run `sleep` with the virtual timer working, and reach the
network. Also checks PSCI CPU_OFF (offline CPU) capture/restore/CPU_ON.

Every VMM, socket, control op and agent op has a timeout; the script always stops
the VMs it started.
"""

import argparse
import base64
import json
import os
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import threading
import time
import types
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parent
sys.path.insert(0, str(REPO / "bench"))
import bench as B  # noqa: E402

SPIN_RS = r"""
use std::time::{Duration, Instant};

unsafe extern "C" {
    fn sched_setaffinity(pid: i32, cpusetsize: usize, mask: *const u64) -> i32;
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let cpu: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    let secs: f64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(0.0);
    let mut mask = [0u64; 16];
    if cpu < 1024 {
        mask[cpu / 64] |= 1u64 << (cpu % 64);
        unsafe { sched_setaffinity(0, std::mem::size_of_val(&mask), mask.as_ptr()) };
    }
    let start = Instant::now();
    let mut acc: u64 = 0;
    loop {
        for _ in 0..100_000 {
            acc = acc.wrapping_add(1);
            std::hint::spin_loop();
        }
        if secs > 0.0 && start.elapsed() >= Duration::from_secs_f64(secs) {
            break;
        }
        if acc == u64::MAX {
            std::hint::black_box(acc);
        }
    }
}
"""


def build_spin_helper(work):
    work.mkdir(parents=True, exist_ok=True)
    src = work / "guest_spin.rs"
    out = work / "guest_spin_a64"
    if not src.exists() or src.read_text() != SPIN_RS:
        src.write_text(SPIN_RS)
        out.unlink(missing_ok=True)
    if not out.exists():
        cmd = [
            "rustc",
            "--target",
            "aarch64-unknown-linux-musl",
            "-C",
            "link-self-contained=yes",
            "-C",
            "target-feature=+crt-static",
            "-C",
            "linker=rust-lld",
            "-C",
            "strip=symbols",
            "-O",
            "-o",
            str(out),
            str(src),
        ]
        r = subprocess.run(cmd, capture_output=True, text=True, timeout=120)
        if r.returncode != 0:
            sys.exit("could not build guest spin helper:\n" + r.stdout + r.stderr)
    return out.read_bytes()


def connect_agent(uds, timeout):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(timeout)
    try:
        s.connect(str(uds))
        s.sendall(b"CONNECT 5252\n")
        line = b""
        while not line.endswith(b"\n"):
            ch = s.recv(1)
            if not ch:
                raise EOFError("closed during CONNECT")
            line += ch
            if len(line) > 128:
                raise ValueError("bad CONNECT reply")
        if not line.startswith(b"OK "):
            raise ValueError(f"CONNECT refused: {line!r}")
        return s
    except BaseException:
        s.close()
        raise


def send_frame(s, obj):
    payload = json.dumps(obj).encode()
    s.sendall(len(payload).to_bytes(4, "big") + payload)


def agent_exec(uds, argv, timeout=10.0):
    deadline = time.monotonic() + timeout
    s = connect_agent(uds, timeout)
    try:
        send_frame(s, {"op": "exec", "argv": argv})
        out, err = [], []
        while True:
            f = B.read_frame(s, deadline)
            k = f.get("kind")
            if k == "stdout":
                out.append(base64.b64decode(f["data"]))
            elif k == "stderr":
                err.append(base64.b64decode(f["data"]))
            elif k == "exit":
                return (
                    f.get("code"),
                    b"".join(out).decode(errors="replace"),
                    b"".join(err).decode(errors="replace"),
                )
            elif k == "error":
                return -1, "", str(f)
            elif k == "started":
                continue
            else:
                raise ValueError(f"unexpected exec frame {f!r}")
    finally:
        s.close()


def sh_exec(uds, script, timeout=10.0):
    return agent_exec(uds, ["sh", "-c", script], timeout=timeout)


def guest_write_file(uds, path, data, mode=0o755, timeout=10.0):
    deadline = time.monotonic() + timeout
    s = connect_agent(uds, timeout)
    try:
        send_frame(
            s,
            {
                "op": "write_file",
                "path": path,
                "mode": mode,
                "mkdirs": True,
            },
        )
        f = B.read_frame(s, deadline)
        if f.get("kind") != "ready":
            raise ValueError(f"write_file not ready: {f!r}")
        chunk = 48 * 1024
        for off in range(0, len(data), chunk):
            send_frame(
                s,
                {
                    "op": "chunk",
                    "data": base64.b64encode(data[off : off + chunk]).decode(),
                },
            )
        send_frame(s, {"op": "eof"})
        f = B.read_frame(s, deadline)
        if f.get("kind") != "written" or int(f.get("size", -1)) != len(data):
            raise ValueError(f"write_file bad reply: {f!r}")
    finally:
        s.close()


def parse_cpu_stat(text):
    cpus = {}
    for line in text.splitlines():
        parts = line.split()
        if not parts or not parts[0].startswith("cpu") or parts[0] == "cpu":
            continue
        idx = int(parts[0][3:])
        vals = [int(x) for x in parts[1:]]
        # user nice system idle iowait irq softirq steal guest guest_nice
        nonidle = sum(vals[:3]) + sum(vals[5:8])
        total = sum(vals[:8])
        cpus[idx] = (nonidle, total)
    return cpus


def get_stat(uds, timeout=6.0):
    code, out, err = sh_exec(uds, "cat /proc/stat", timeout=timeout)
    if code != 0:
        raise RuntimeError(f"cat /proc/stat failed: {code} {err}")
    return parse_cpu_stat(out)


def check_cpu_progress(uds, nvpu, mode, timeout=8.0):
    issues = []
    if mode == "idle":
        # Launch one pinned helper per CPU; even the idle-restored CPUs must then
        # execute guest code and advance.
        code, out, err = sh_exec(
            uds,
            f"for i in $(seq 0 {nvpu - 1}); do /tmp/spin $i 0.8 >/dev/null 2>&1 & done; echo launched",
            timeout=timeout,
        )
        if code != 0:
            return [f"idle spin launch failed: {code} {err}"]
        time.sleep(0.2)
    s1 = get_stat(uds, timeout)
    time.sleep(0.3)
    s2 = get_stat(uds, timeout)
    if len(s2) != nvpu:
        issues.append(f"prod/stat has {len(s2)} cpus, expected {nvpu}")
    for cpu in range(nvpu):
        if cpu not in s1 or cpu not in s2:
            issues.append(f"cpu{cpu} missing from /proc/stat")
            continue
        dnonidle = s2[cpu][0] - s1[cpu][0]
        if dnonidle <= 0:
            issues.append(f"cpu{cpu} made no non-idle progress (delta={dnonidle})")
    return issues


def check_timers(uds, timeout=8.0):
    t0 = time.monotonic()
    code, out, err = sh_exec(
        uds,
        "a=$(cut -d' ' -f1 /proc/uptime); sleep 0.3; b=$(cut -d' ' -f1 /proc/uptime); echo $a $b",
        timeout=timeout,
    )
    dt = time.monotonic() - t0
    if code != 0:
        return [f"timer command failed: {code} {err}"]
    try:
        a, b = (float(x) for x in out.split())
    except ValueError:
        return [f"bad /proc/uptime output {out!r}"]
    issues = []
    if not (0.15 <= b - a <= 3.0):
        issues.append(f"guest uptime advanced {b-a:.3f}s during sleep 0.3")
    if not (0.15 <= dt <= 4.0):
        issues.append(f"host sleep took {dt:.3f}s (expected ~0.3)")
    return issues


def check_network(uds, timeout=10.0):
    # The restore path bounces virtio-net's link (down then up at ~1.5 s) so the
    # guest sees a carrier edge. Both checks retry across that window; a network
    # that never comes back (or stays broken after the bounce) fails.
    deadline = time.monotonic() + max(timeout, 6.0)
    ping_ok = False
    last_ping = ""
    while time.monotonic() < deadline:
        try:
            code, out, err = sh_exec(
                uds, "ping -c1 -W1 10.0.2.2 2>&1; echo ping_rc=$?", timeout=4.0
            )
            if code == 0 and "ping_rc=0" in out:
                ping_ok = True
                break
            last_ping = f"{code} {out[-160:]!r} {err[-80:]!r}"
        except Exception as e:
            last_ping = f"{type(e).__name__}: {e}"
        time.sleep(0.15)
    issues = []
    if not ping_ok:
        issues.append(f"gateway ping failed: {last_ping}")
    deadline = max(deadline, time.monotonic() + 6.0)
    http_ok = False
    last_http = ""
    while time.monotonic() < deadline:
        try:
            code, out, err = sh_exec(
                uds,
                "wget -qO- -T 3 http://example.com 2>/dev/null | head -c 200",
                timeout=5.0,
            )
            if code == 0 and "Example Domain" in out:
                http_ok = True
                break
            last_http = f"{code} {out[:80]!r} {err[:120]!r}"
        except Exception as e:
            last_http = f"{type(e).__name__}: {e}"
        time.sleep(0.15)
    if not http_ok:
        issues.append(f"http example.com failed: {last_http}")
    return issues


def verify_clone(uds, nvpu, mode, tag):
    issues = []
    try:
        code, out, err = sh_exec(uds, "nproc", timeout=6.0)
        if code != 0 or out.strip() != str(nvpu):
            issues.append(f"nproc={out.strip()!r} err={err!r}, expected {nvpu}")
        if mode == "busy":
            code, out, err = sh_exec(
                uds,
                "ok=1; n=0; for p in $(cat /tmp/busy.pids); do n=$((n+1)); kill -0 $p 2>/dev/null || ok=0; done; echo $ok $n",
                timeout=6.0,
            )
            if code != 0 or out.strip() != f"1 {nvpu}":
                issues.append(f"busy spinners did not survive restore: {code} {out.strip()!r} {err!r}")
        else:
            code, out, err = sh_exec(uds, "test -x /tmp/spin && echo ok", timeout=6.0)
            if code != 0 or out.strip() != "ok":
                issues.append(f"spin helper missing after restore: {code} {err!r}")
        issues += check_cpu_progress(uds, nvpu, mode)
        if mode == "busy":
            # Busy progress is verified; stop the restored spinners before the
            # timer/network checks so clones do not keep 4 host cores pinned.
            try:
                sh_exec(uds, "kill $(cat /tmp/busy.pids) 2>/dev/null; true", timeout=5.0)
            except Exception:
                pass
        issues += check_timers(uds)
        issues += check_network(uds)
    except Exception as e:
        issues.append(f"exception: {type(e).__name__}: {e}")
    return issues


class Stress:
    def __init__(self, args):
        ns = types.SimpleNamespace(
            max_load=args.max_load,
            max_foreign=-1,
            wait_s=10,
            force=False,
            reseed=False,
            vmm=str(Path(args.vmm).resolve()),
            assets=str(Path(args.assets).resolve()),
            work=str(Path(args.work).resolve()),
            results=str(Path(args.results).resolve()),
            cpus="1",
            mem=512,
            kernel=args.kernel,
        )
        self.b = B.Bench(ns)
        self.args = args
        self.failures = []
        self.results = {}
        self.spin = None

    def start_net(self, tag, restore=None, smp=None, clone_id=None):
        extra = ["--net", "user"]
        if clone_id is not None:
            extra += ["--clone-id", str(clone_id)]
        return self.b.start(tag, restore=restore, extra=tuple(extra), smp=smp)

    def wait_ping_proc(self, p, timeout):
        t0 = p._flint["t0"]
        tp, pong = B.wait_ping(p._flint["vsock"], time.monotonic() + timeout)
        return (tp - t0) * 1000.0, pong

    def stop_p(self, p):
        try:
            return self.b.stop(p, graceful=True, timeout=8.0)
        except Exception:
            return None

    def setup_parent(self, nvpu, mode):
        tag = f"parent-{nvpu}-{mode}"
        p = self.start_net(tag, smp=nvpu)
        try:
            ms, pong = self.wait_ping_proc(p, 30.0)
        except Exception as e:
            self.stop_p(p)
            raise RuntimeError(f"parent boot failed: {e}")
        uds = p._flint["vsock"]
        if self.spin is None:
            self.spin = build_spin_helper(Path(self.b.work))
        guest_write_file(uds, "/tmp/spin", self.spin)
        time.sleep(0.15)
        return p, ms

    def snapshot(self, p, name):
        snap_dir = self.b.store / "snapshots" / name
        shutil.rmtree(snap_dir, ignore_errors=True)
        t0 = time.monotonic()
        r = B.control(p._flint["ctl"], {"op": "snapshot", "name": name}, timeout=30.0)
        ms = (time.monotonic() - t0) * 1000.0
        if not r.get("ok") or not snap_dir.exists():
            raise RuntimeError(f"snapshot {name} failed: {r}")
        return ms, snap_dir

    def start_busy(self, uds, nvpu):
        code, out, err = sh_exec(
            uds,
            f"rm -f /tmp/busy.pids; for i in $(seq 0 {nvpu - 1}); do /tmp/spin $i 0 >/dev/null 2>&1 & echo $! >> /tmp/busy.pids; done; cat /tmp/busy.pids",
            timeout=8.0,
        )
        if code != 0:
            raise RuntimeError(f"start busy failed: {code} {err}")
        pids = [int(x) for x in out.split()]
        if len(pids) != nvpu:
            raise RuntimeError(f"started {len(pids)} busy loops, expected {nvpu}")

    def stop_busy(self, uds):
        try:
            sh_exec(uds, "kill $(cat /tmp/busy.pids) 2>/dev/null; rm -f /tmp/busy.pids; true", timeout=5.0)
        except Exception:
            pass
        time.sleep(0.05)

    def run_cycles(self, nvpu, mode, cycles):
        label = f"{nvpu}cpu-{mode}"
        print(f"\n== {label}: {cycles} snapshot -> restore + 2 forks cycles", flush=True)
        parent, boot_ms = self.setup_parent(nvpu, mode)
        uds = parent._flint["vsock"]
        cfg = self.results.setdefault(label, {"nvpu": nvpu, "mode": mode, "cycles": cycles,
                                               "passed": 0, "failed": 0, "snapshot_ms": [],
                                               "restore_ms": [], "failures": []})
        passed = 0
        current_procs = []
        try:
            for i in range(cycles):
                cycle_tag = f"{nvpu}-{mode}-{i}"
                t_cycle = time.monotonic()
                try:
                    if mode == "busy":
                        self.start_busy(uds, nvpu)
                        time.sleep(0.12)
                    else:
                        time.sleep(0.08)
                    snap_ms, snap_dir = self.snapshot(parent, f"snap-{cycle_tag}")
                    # Validate checkpoint layout: one checkpoint per configured vCPU.
                    state = json.loads((snap_dir / "vmstate.json").read_text())
                    issues = []
                    if state.get("config", {}).get("vcpu_count") != nvpu:
                        issues.append(f"config vcpu_count={state.get('config', {}).get('vcpu_count')}")
                    vcpus = state.get("vcpus", [])
                    if len(vcpus) != nvpu:
                        issues.append(f"{len(vcpus)} vcpu checkpoints, expected {nvpu}")
                    if sorted(v.get("mpidr") for v in vcpus) != list(range(nvpu)):
                        issues.append(f"mpidrs={[v.get('mpidr') for v in vcpus]}")
                    if any(v.get("offline") for v in vcpus):
                        issues.append("online vCPU captured as offline")
                    if mode == "busy":
                        # Stop the parent's spinners after capture so the host is
                        # not oversubscribed while the clones run.
                        self.stop_busy(uds)
                    if issues:
                        raise RuntimeError("; ".join(issues))
                    cfg["snapshot_ms"].append(round(snap_ms, 2))

                    # One restore + a two-clone fork, started concurrently.
                    tags = [f"st-{cycle_tag}-r", f"st-{cycle_tag}-f1", f"st-{cycle_tag}-f2"]
                    procs = []
                    for j, tag in enumerate(tags):
                        procs.append(self.start_net(tag, restore=f"snap-{cycle_tag}", clone_id=100000 + i * 8 + j))
                    current_procs = procs
                    ping_ms = {}
                    ping_errs = {}

                    def wait_one(idx, proc):
                        try:
                            ms, _ = self.wait_ping_proc(proc, 20.0)
                            ping_ms[idx] = ms
                        except Exception as e:
                            ping_errs[idx] = repr(e)

                    threads = [threading.Thread(target=wait_one, args=(j, p), daemon=True) for j, p in enumerate(procs)]
                    for th in threads:
                        th.start()
                    for th in threads:
                        th.join(timeout=22.0)
                    for idx, proc in enumerate(procs):
                        if idx in ping_ms:
                            cfg["restore_ms"].append(round(ping_ms[idx], 2))
                        else:
                            issues.append(f"clone {idx} no pong: {ping_errs.get(idx, 'timeout')}")
                    # Verify the clones concurrently so their network/timer checks overlap.
                    check_results = {}
                    check_threads = []

                    def check_one(idx, proc):
                        if idx in ping_ms:
                            check_results[idx] = verify_clone(
                                proc._flint["vsock"],
                                nvpu,
                                mode,
                                tags[idx],
                            )

                    for idx, proc in enumerate(procs):
                        th = threading.Thread(target=check_one, args=(idx, proc), daemon=True)
                        th.start()
                        check_threads.append(th)
                    for th in check_threads:
                        th.join(timeout=25.0)
                    for idx in range(len(procs)):
                        if idx in ping_ms:
                            cis = check_results.get(idx)
                            if cis is None:
                                cis = ["verification thread timed out"]
                            for msg in cis:
                                issues.append(f"clone {idx}: {msg}")
                    for proc in procs:
                        self.stop_p(proc)
                    for d in [f"st-{cycle_tag}-r", f"st-{cycle_tag}-f1", f"st-{cycle_tag}-f2"]:
                        for suf in ("v.sock", "c.sock", "log"):
                            (self.b.work / "run" / f"{d}.{suf}").unlink(missing_ok=True)
                    shutil.rmtree(snap_dir, ignore_errors=True)
                    if issues:
                        raise RuntimeError("; ".join(issues))
                    passed += 1
                    print(
                        f"  cycle {i+1:02d}/{cycles}: ok  snap={snap_ms:.1f}ms  "
                        f"restore={[round(ping_ms[k],1) for k in sorted(ping_ms)]}ms  "
                        f"({time.monotonic()-t_cycle:.2f}s)",
                        flush=True,
                    )
                except Exception as e:
                    msg = f"cycle {i}: {type(e).__name__}: {e}"
                    cfg["failures"].append(msg)
                    self.failures.append(f"{label} {msg}")
                    print(f"  !! {msg}", flush=True)
                    # Clean up any leftover clones/snapshot for this cycle.
                    for proc in current_procs:
                        if proc.poll() is None:
                            self.stop_p(proc)
                    current_procs = []
                    shutil.rmtree(self.b.store / "snapshots" / f"snap-{cycle_tag}", ignore_errors=True)
                    if mode == "busy":
                        try:
                            self.stop_busy(uds)
                        except Exception:
                            pass
        finally:
            self.stop_p(parent)
            for f in (self.b.work / "run").glob(f"parent-{nvpu}-{mode}.*"):
                f.unlink(missing_ok=True)
        cfg["passed"] = passed
        cfg["failed"] = cycles - passed
        if cfg["snapshot_ms"]:
            cfg["snapshot_stats"] = B.percentiles(cfg["snapshot_ms"])
        if cfg["restore_ms"]:
            cfg["restore_stats"] = B.percentiles(cfg["restore_ms"])
        print(
            f"== {label}: {passed}/{cycles} passed, failures={cfg['failed']}, "
            f"snap p50={cfg.get('snapshot_stats', {}).get('p50')}ms, "
            f"restore p50={cfg.get('restore_stats', {}).get('p50')}ms",
            flush=True,
        )

    def run_cpu_off(self):
        label = "4cpu-cpu-off"
        print(f"\n== {label}: PSCI CPU_OFF at capture, restore, CPU_ON", flush=True)
        cfg = self.results.setdefault(label, {"passed": 0, "failed": 0, "failures": []})
        parent, _ = self.setup_parent(4, "idle")
        uds = parent._flint["vsock"]
        snap_name = "snap-off4"
        clone = None
        try:
            issues = []
            code, out, err = sh_exec(
                uds,
                "echo 0 > /sys/devices/system/cpu/cpu3/online; sleep 0.15; cat /sys/devices/system/cpu/cpu3/online",
                timeout=8.0,
            )
            if code != 0 or out.strip() != "0":
                issues.append(f"cpu3 offline failed: {code} {out!r} {err!r}")
            snap_ms, snap_dir = self.snapshot(parent, snap_name)
            state = json.loads((snap_dir / "vmstate.json").read_text())
            vcpus = state.get("vcpus", [])
            off = [v for v in vcpus if v.get("mpidr") == 3]
            if len(vcpus) != 4 or not off or not off[0].get("offline"):
                issues.append(f"offline cpu not recorded in snapshot: {[(v['mpidr'], v.get('offline')) for v in vcpus]}")
            clone = self.start_net("st-off4-clone", restore=snap_name, clone_id=200001)
            ms, _ = self.wait_ping_proc(clone, 20.0)
            cuds = clone._flint["vsock"]
            code, out, err = sh_exec(cuds, "cat /sys/devices/system/cpu/cpu3/online", timeout=6.0)
            if code != 0 or out.strip() != "0":
                issues.append(f"restored cpu3 not offline: {code} {out.strip()!r} {err!r}")
            code, out, err = sh_exec(
                cuds,
                "echo 1 > /sys/devices/system/cpu/cpu3/online; sleep 0.25; cat /sys/devices/system/cpu/cpu3/online; nproc",
                timeout=8.0,
            )
            lines = [x.strip() for x in out.splitlines() if x.strip()]
            if code != 0 or len(lines) < 2 or lines[0] != "1" or lines[1] != "4":
                issues.append(f"cpu3 online after restore failed: {code} {lines!r} {err!r}")
            else:
                # Bring all four CPUs busy with the helper and confirm progress.
                guest_write_file(cuds, "/tmp/spin", self.spin)
                issues += check_cpu_progress(cuds, 4, "idle")
                issues += check_timers(cuds)
                issues += check_network(cuds)
            if issues:
                raise RuntimeError("; ".join(issues))
            cfg["passed"] = 1
            print(
                f"  ok: offline cpu restored offline, CPU_ON back to 4 CPUs, "
                f"restore={ms:.1f}ms, snap={snap_ms:.1f}ms",
                flush=True,
            )
        except Exception as e:
            msg = f"{type(e).__name__}: {e}"
            cfg["failed"] = 1
            cfg["failures"].append(msg)
            self.failures.append(f"{label} {msg}")
            print(f"  !! {msg}", flush=True)
        finally:
            if clone is not None:
                self.stop_p(clone)
            self.stop_p(parent)
            for tag in ("st-off4-clone",):
                for suf in ("v.sock", "c.sock", "log"):
                    (self.b.work / "run" / f"{tag}.{suf}").unlink(missing_ok=True)
            shutil.rmtree(self.b.store / "snapshots" / snap_name, ignore_errors=True)


def kill_spawned(pids, grace=2.0):
    """Terminate and reap every child process group we started (no orphans)."""
    for pid in list(pids):
        try:
            os.killpg(os.getpgid(pid), signal.SIGTERM)
        except (ProcessLookupError, PermissionError):
            pass
    deadline = time.monotonic() + grace
    while time.monotonic() < deadline:
        try:
            done, _ = os.waitpid(-1, os.WNOHANG)
        except ChildProcessError:
            break
        if done == 0:
            time.sleep(0.05)
    for pid in list(pids):
        try:
            os.killpg(os.getpgid(pid), signal.SIGKILL)
        except (ProcessLookupError, PermissionError):
            pass
    for _ in range(20):
        try:
            if os.waitpid(-1, os.WNOHANG)[0] == 0:
                time.sleep(0.02)
        except ChildProcessError:
            break


def main():
    def _on_signal(_signum, _frame):
        raise KeyboardInterrupt

    signal.signal(signal.SIGTERM, _on_signal)
    signal.signal(signal.SIGINT, _on_signal)
    ap = argparse.ArgumentParser()
    ap.add_argument("--cycles", type=int, default=30)
    ap.add_argument("--cpus", default="1,2,3,4")
    ap.add_argument("--modes", default="busy,idle")
    ap.add_argument("--work", default=str(Path.home() / "flint/work/vmm/stresswork"))
    ap.add_argument("--results", default=str(Path.home() / "flint/work/vmm/stressresults"))
    ap.add_argument("--vmm", default=str(REPO / "target/release/flint-vmm"))
    ap.add_argument("--assets", default=str(Path.home() / "flint/assets"))
    ap.add_argument("--kernel", default=None)
    ap.add_argument("--max-load", type=float, default=12.0)
    ap.add_argument("--skip-setup", action="store_true")
    args = ap.parse_args()

    st = Stress(args)
    # Same setup as bench.py: sign VMM, build agent + throwaway Alpine rootfs.
    st.b.setup(rebuild=not args.skip_setup)
    t0 = time.monotonic()
    try:
        for nvpu in [int(x) for x in args.cpus.split(",")]:
            for mode in [m.strip() for m in args.modes.split(",")]:
                st.run_cycles(nvpu, mode, args.cycles)
        st.run_cpu_off()
    finally:
        # Never leave our VMs behind, even on SIGTERM / Ctrl-C.
        kill_spawned(list(st.b.spawned))
        leftovers = []
        inst = st.b.store / "instances"
        if inst.exists() and any(inst.iterdir()):
            leftovers = [x.name for x in inst.iterdir()]
        summary = {
            "cycles": args.cycles,
            "wall_s": round(time.monotonic() - t0, 1),
            "failures": st.failures,
            "leftover_instances": leftovers,
            "results": st.results,
        }
        out = Path(args.results)
        out.mkdir(parents=True, exist_ok=True)
        path = out / "stress-vcpus.json"
        path.write_text(json.dumps(summary, indent=2) + "\n")
        print(f"\n[stress] {summary['wall_s']}s, failures={len(st.failures)}, leftovers={len(leftovers)}")
        print(f"[stress] results: {path}")
        if st.failures:
            for f in st.failures:
                print("  FAIL", f)
            sys.exit(1)


if __name__ == "__main__":
    main()
