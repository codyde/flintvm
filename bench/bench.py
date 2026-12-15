#!/usr/bin/env python3
"""flint performance + soak benchmark harness (runs ON the macOS testbed).

Drives the real flintvm-vmm binary and the real guest agent (crates/flint-agent,
static aarch64-musl) over the Firecracker-style vsock UDS. Measures:

  cold      process start -> first agent pong, n boots, 1 and 2 vCPUs
  restore   snapshot once, then n sequential restores -> first pong
  fork      N concurrent restores for N in {1,2,4,8,16,32}
  density   start idle restored clones until failure/memory pressure (max 64)
  soak      500 boot->ping->stop + 500 restore->ping->stop cycles, leak checks
  net       runs tools/net-smoke.sh and records its throughput/latency numbers

Every section records the host load average, the number of flintvm-vmm processes we
did NOT start, and the macOS memory-pressure level, so numbers taken on a busy
shared testbed can be identified (and re-run).

  ./bench/bench.py all --n-cold 50 --n-restore 50 --n-soak 500
  ./bench/bench.py cold --cpus 1,2 --n 50
  ./bench/bench.py report            # HTML (inline SVG) from the JSON

Only the Python standard library is used. No sudo anywhere.
"""

import argparse
import ctypes
import json
import os
import re
import shutil
import socket
import statistics
import struct
import subprocess
import sys
import time
import threading
from datetime import datetime, timezone
from pathlib import Path

AGENT_PORT = 5252
PING_FRAME = struct.pack(">I", len(b'{"op":"ping"}')) + b'{"op":"ping"}'

HERE = Path(__file__).resolve().parent
REPO = HERE.parent
DEFAULT_VMM = REPO / "target" / "release" / "flintvm-vmm"
DEFAULT_ASSETS = Path.home() / "flint" / "assets"
DEFAULT_WORK = Path.home() / "flint" / "work" / "bench"
MKE2FS = Path("/opt/homebrew/opt/e2fsprogs/sbin/mke2fs")


# --------------------------------------------------------------------------- utils


def now_ms():
    return time.monotonic() * 1000.0


def iso_now():
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def run(cmd, **kw):
    """Run a command, returning (rc, stdout+stderr). Never raises on rc != 0."""
    p = subprocess.run(cmd, capture_output=True, text=True, **kw)
    return p.returncode, (p.stdout or "") + (p.stderr or "")


def loadavg():
    _, out = run(["sysctl", "-n", "vm.loadavg"])
    nums = re.findall(r"[\d.]+", out)
    return [float(x) for x in nums[:3]] if nums else [0.0, 0.0, 0.0]


def pressure_level():
    _, out = run(["sysctl", "-n", "kern.memorystatus_vm_pressure_level"])
    try:
        return int(out.strip())
    except ValueError:
        return -1


def memory_free_pct():
    _, out = run(["memory_pressure", "-Q"])
    m = re.search(r"free percentage:\s*(\d+)%", out)
    return int(m.group(1)) if m else -1


def other_vmms(my_pids):
    _, out = run(["pgrep", "-f", "flint(vm)?-vmm"])
    pids = {int(x) for x in out.split() if x.isdigit()}
    return len(pids - set(my_pids))


PAGE_RE = re.compile(r"page size of (\d+) bytes")
VMSTAT_RE = re.compile(r"^([A-Za-z][^:]*):\s+(\d+)\.", re.MULTILINE)


def vm_stat():
    _, out = run(["vm_stat"])
    m = PAGE_RE.search(out)
    page = int(m.group(1)) if m else 16384
    pages = {k.strip(): int(v) for k, v in VMSTAT_RE.findall(out)}
    free_mib = pages.get("Pages free", 0) * page / (1024 * 1024)
    inactive_mib = pages.get("Pages inactive", 0) * page / (1024 * 1024)
    return {
        "page_size": page,
        "free_mib": round(free_mib, 1),
        "available_mib": round(free_mib + inactive_mib, 1),
        "wired_mib": round(pages.get("Pages wired down", 0) * page / (1024 * 1024), 1),
        "compressed_mib": round(pages.get("Pages occupied by compressor", 0) * page / (1024 * 1024), 1),
        "swapouts": pages.get("Swapouts", 0),
    }


FOOT_RE = re.compile(r"Footprint:\s+([\d.]+)\s*(KB|MB|GB)")

# ----------------------------------------------------------------- cold cache
#
# Cold-cache snapshot restore without sudo. `purge` needs root, so we evict the
# snapshot's files from the unified buffer cache ourselves: map each file
# PROT_READ/MAP_SHARED and call msync(MS_INVALIDATE). On macOS that drops all
# clean cached pages for the vnode (verified with mincore: resident pages go to
# zero). It does not modify the file or require a copy. Mapping a 512 MiB file is
# virtual-only; the syscall itself took ~0.4 ms in profiling.

_LIBC = None


def _libc():
    global _LIBC
    if _LIBC is None:
        libc = ctypes.CDLL("libc.dylib", use_errno=True)
        libc.mmap.restype = ctypes.c_void_p
        libc.mmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int,
                              ctypes.c_int, ctypes.c_int, ctypes.c_longlong]
        libc.munmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
        libc.msync.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int]
        libc.mincore.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_void_p]
        _LIBC = libc
    return _LIBC


def evict_file_cache(path):
    """Drop a file's clean pages from the macOS unified buffer cache.
    Returns True on success. Requires no privileges."""
    size = path.stat().st_size
    if size == 0:
        return True
    libc = _libc()
    fd = os.open(str(path), os.O_RDONLY)
    try:
        addr = libc.mmap(None, size, 1, 1, fd, 0)  # PROT_READ, MAP_SHARED
        if addr == ctypes.c_void_p(-1).value:
            return False
        try:
            rc = libc.msync(ctypes.c_void_p(addr), ctypes.c_size_t(size), 2)  # MS_INVALIDATE
            return rc == 0
        finally:
            libc.munmap(ctypes.c_void_p(addr), ctypes.c_size_t(size))
    finally:
        os.close(fd)


def file_resident_pages(path):
    """Count resident host pages in a file using mincore (verification only)."""
    size = path.stat().st_size
    if size == 0:
        return 0
    libc = _libc()
    fd = os.open(str(path), os.O_RDONLY)
    try:
        addr = libc.mmap(None, size, 1, 1, fd, 0)
        if addr == ctypes.c_void_p(-1).value:
            return -1
        n = (size + 16383) // 16384
        vec = (ctypes.c_char * n)()
        try:
            if libc.mincore(ctypes.c_void_p(addr), ctypes.c_size_t(size), vec) != 0:
                return -1
            return sum(1 for b in vec if ord(b) & 1)
        finally:
            libc.munmap(ctypes.c_void_p(addr), ctypes.c_size_t(size))
    finally:
        os.close(fd)


def evict_snapshot(snap_dir):
    """Evict every regular file in a snapshot directory. Returns list of failed paths."""
    failed = []
    for p in sorted(Path(snap_dir).rglob("*")):
        if p.is_file() and not evict_file_cache(p):
            failed.append(str(p))
    return failed


RESTORE_BD_RE = re.compile(r"Restore-breakdown = (.*)")


def parse_restore_breakdown(logpath):
    """Parse the VMM's Restore-breakdown line into {stage: milliseconds}."""
    try:
        text = Path(logpath).read_text(errors="replace")
    except OSError:
        return {}
    m = RESTORE_BD_RE.search(text)
    if not m:
        return {}
    out = {}
    for tok in m.group(1).split():
        if ":" not in tok:
            continue
        k, v = tok.split(":", 1)
        if v.endswith("us"):
            try:
                out[k] = float(v[:-2]) / 1000.0
            except ValueError:
                pass
    return out


def summarize_breakdown(rows):
    if not rows:
        return {}
    keys = sorted({k for r in rows for k in r})
    out = {}
    for k in keys:
        vals = [r[k] for r in rows if k in r]
        if vals:
            out[k] = {"p50": percentiles(vals).get("p50"),
                      "p95": round(sorted(vals)[min(len(vals) - 1, max(0, int(0.95 * len(vals)) - 1))], 2)}
    return out




def phys_footprint_mib(pid):
    rc, out = run(["footprint", "-p", str(pid)])
    m = FOOT_RE.search(out)
    if not m:
        return None
    v = float(m.group(1))
    unit = m.group(2)
    return round(v / 1024 if unit == "MB" else v / (1024 * 1024) if unit == "GB" else v / 1024, 1)


def percentiles(samples):
    if not samples:
        return {}
    s = sorted(samples)
    def q(p):
        if len(s) == 1:
            return s[0]
        k = (len(s) - 1) * p
        lo, hi = int(k), min(int(k) + 1, len(s) - 1)
        return s[lo] + (s[hi] - s[lo]) * (k - lo)
    return {
        "n": len(s),
        "min": round(s[0], 2),
        "p50": round(q(0.50), 2),
        "p90": round(q(0.90), 2),
        "p95": round(q(0.95), 2),
        "p99": round(q(0.99), 2),
        "max": round(s[-1], 2),
        "mean": round(statistics.fmean(s), 2),
        "stdev": round(statistics.pstdev(s), 2) if len(s) > 1 else 0.0,
    }


def pct_histogram(samples, bins=14):
    """(edges, counts) for a simple SVG histogram."""
    if not samples:
        return [], []
    lo, hi = min(samples), max(samples)
    if hi == lo:
        hi = lo + 1
    width = (hi - lo) / bins
    counts = [0] * bins
    for v in samples:
        i = min(int((v - lo) / width), bins - 1)
        counts[i] += 1
    edges = [round(lo + i * width, 2) for i in range(bins + 1)]
    return edges, counts


# -------------------------------------------------------------------------- agent


def read_frame(sock, deadline):
    hdr = b""
    while len(hdr) < 4:
        left = deadline - time.monotonic()
        if left <= 0:
            raise TimeoutError("frame header timeout")
        sock.settimeout(left)
        chunk = sock.recv(4 - len(hdr))
        if not chunk:
            raise EOFError("eof")
        hdr += chunk
    n = struct.unpack(">I", hdr)[0]
    if n == 0 or n > (1 << 20):
        raise ValueError(f"bad frame length {n}")
    body = b""
    while len(body) < n:
        left = deadline - time.monotonic()
        if left <= 0:
            raise TimeoutError("frame body timeout")
        sock.settimeout(left)
        chunk = sock.recv(n - len(body))
        if not chunk:
            raise EOFError("eof")
        body += chunk
    return json.loads(body)


def agent_request(uds, request, timeout=2.0):
    """One connection, one request: returns the first reply frame."""
    deadline = time.monotonic() + timeout
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    try:
        s.settimeout(max(0.001, deadline - time.monotonic()))
        s.connect(str(uds))
        s.sendall(f"CONNECT {AGENT_PORT}\n".encode())
        # The VMM answers "OK <host_port>\n" once the guest accepted.
        line = b""
        while not line.endswith(b"\n"):
            left = deadline - time.monotonic()
            if left <= 0:
                raise TimeoutError("CONNECT timeout")
            s.settimeout(left)
            ch = s.recv(1)
            if not ch:
                raise EOFError("closed during CONNECT")
            line += ch
            if len(line) > 128:
                raise ValueError("bad CONNECT reply")
        if not line.startswith(b"OK "):
            raise ValueError(f"CONNECT refused: {line!r}")
        payload = json.dumps(request).encode()
        s.sendall(struct.pack(">I", len(payload)) + payload)
        return read_frame(s, deadline)
    finally:
        s.close()


def ping(uds, timeout=2.0):
    reply = agent_request(uds, {"op": "ping"}, timeout)
    if reply.get("kind") != "pong":
        raise ValueError(f"unexpected reply {reply!r}")
    return reply


def wait_ping(uds, deadline):
    """Poll until a pong arrives; returns (monotonic_time, pong)."""
    last = None
    while time.monotonic() < deadline:
        try:
            pong = ping(uds, timeout=min(1.0, max(0.01, deadline - time.monotonic())))
            return time.monotonic(), pong
        except (OSError, EOFError, ValueError, TimeoutError, json.JSONDecodeError) as e:
            last = e
        time.sleep(0.0005)
    raise TimeoutError(f"no pong before deadline ({last})")


def control(path, op, timeout=5.0):
    deadline = time.monotonic() + timeout
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    try:
        s.settimeout(timeout)
        s.connect(str(path))
        s.sendall(json.dumps(op).encode() + b"\n")
        buf = b""
        while not buf.endswith(b"\n"):
            left = deadline - time.monotonic()
            if left <= 0:
                raise TimeoutError("control reply timeout")
            s.settimeout(left)
            ch = s.recv(4096)
            if not ch:
                break
            buf += ch
        return json.loads(buf.decode().strip() or "{}")
    finally:
        s.close()


# ----------------------------------------------------------------------------- env


class Bench:
    def __init__(self, args):
        self.max_load = getattr(args, "max_load", 8.0)
        self.max_foreign = getattr(args, "max_foreign", 0)
        self.wait_s = getattr(args, "wait_s", 1800)
        self.force = getattr(args, "force", False)
        self.dirty = False
        self.load_start = None
        self.reseed = getattr(args, "reseed", False)
        self.vmm = Path(args.vmm).resolve()
        self.assets = Path(args.assets).resolve()
        self.work = Path(args.work).resolve()
        self.out = Path(args.results).resolve()
        # Cold boot benches override this per configuration; everything else uses
        # the first entry (the "--cpus" flag is a list for the cold bench).
        self.vcpus = int(str(args.cpus).split(",")[0])
        self.mem_mib = args.mem
        self.spawned = []          # pids we own, for cleanup + load accounting
        self.failures = []         # {section, what, log}
        self.work.mkdir(parents=True, exist_ok=True)
        self.out.mkdir(parents=True, exist_ok=True)
        self.kernel = Path(args.kernel).resolve() if getattr(args, "kernel", None) else (
            self.assets / "vmlinux-flint" if (self.assets / "vmlinux-flint").exists()
            else self.assets / "vmlinux")
        self.rootfs = self.work / "rootfs" / "alpine-agent.ext4"
        self.store = self.work / "store"
        self.snap = self.work / "snap"

    def wait_quiet(self, section=""):
        """Wait for a publishable window: 1-min load below --max-load and no
        foreign flintvm-vmm processes. Returns False (and marks the section
        skipped) unless --force."""
        if self.force:
            self.dirty = True
            l, f = loadavg()[0], other_vmms(self.spawned)
            print(f"  [gate] --force: running at load {l:.1f}, {f} foreign VMMs (DIRTY)")
            return True
        # Let the previous section's own load decay out of the 1-minute average
        # before deciding whether the host is quiet.
        time.sleep(45)
        t0 = time.monotonic()
        last = 0.0
        while True:
            l, f = loadavg()[0], other_vmms(self.spawned)
            ok = l < self.max_load and (self.max_foreign < 0 or f <= self.max_foreign)
            if ok:
                print(f"  [gate] quiet: load {l:.2f}, {f} foreign VMMs")
                self.load_start = l
                return True
            if time.monotonic() - t0 > self.wait_s:
                print(f"  [gate] host still busy after {self.wait_s}s "
                      f"(load {l:.1f}, {f} foreign VMMs); SKIPPING {section}. "
                      f"Use --force to collect dirty numbers.")
                return False
            if time.monotonic() - last > 30:
                last = time.monotonic()
                print(f"  [gate] waiting: load {l:.1f} (need < {self.max_load}), "
                      f"{f} foreign VMMs (need <= {self.max_foreign})")
            time.sleep(10)

    # -- environment -------------------------------------------------------
    def env(self):
        _, uname = run(["uname", "-a"])
        _, chip = run(["sysctl", "-n", "machdep.cpu.brand_string"])
        _, osv = run(["sw_vers", "-productVersion"])
        _, nproc = run(["sysctl", "-n", "hw.ncpu"])
        _, total = run(["sysctl", "-n", "hw.memsize"])
        return {
            "vmm": str(self.vmm),
            "vmm_sha": run(["shasum", "-a", "256", str(self.vmm)])[1].split()[0][:16] if self.vmm.exists() else None,
            "kernel": self.kernel.name,
            "kernel_sha": run(["shasum", "-a", "256", str(self.kernel)])[1].split()[0][:16] if self.kernel.exists() else None,
            "os": osv.strip(),
            "uname": uname.strip(),
            "chip": chip.strip(),
            "ncpu": int(nproc.strip() or 0),
            "mem_gib": round(int(total.strip() or 0) / 2**30, 1),
            "python": sys.version.split()[0],
            "date": iso_now(),
            "loadavg": loadavg(),
            "pressure": pressure_level(),
            "other_vmms": other_vmms(self.spawned),
            "mem": vm_stat(),
        }

    def check_env(self):
        if not self.vmm.exists():
            sys.exit(f"missing VMM: {self.vmm} (build+sign it first)")
        if not (self.assets / "vmlinux").exists():
            sys.exit(f"missing {self.assets}/vmlinux")
        if not (self.assets / "alpine.tgz").exists():
            sys.exit(f"missing {self.assets}/alpine.tgz")
        if not MKE2FS.exists():
            sys.exit(f"missing {MKE2FS}")

    # -- setup -------------------------------------------------------------
    def setup(self, rebuild=False):
        self.check_env()
        # 0. sign the VMM (HVF needs the entitlement after every rebuild)
        rc, out = run(["codesign", "-s", "-", "-f", "--entitlements",
                       str(REPO / "flint.entitlements"), str(self.vmm)])
        if rc != 0:
            sys.exit(f"codesign failed: {out.strip()}")
        # 1. guest agent: use the shipped reproducible build script (static
        # aarch64-musl, path-remapped). Keep a copy in the bench work dir because
        # m1-sync replaces crates/flint-agent/target.
        print("[setup] building flint-agent via scripts/build-agent.sh")
        rc, out = run([str(REPO / "crates" / "flint-agent" / "scripts" / "build-agent.sh"), "-j", "4"])
        if rc != 0:
            sys.exit(f"agent build failed:\n{out[-2000:]}")
        built = REPO / "dist" / "flint-agent-aarch64"
        if not built.exists():
            sys.exit(f"agent build did not produce {built}")
        cache = self.work / "agent-cache" / "flint-agent"
        cache.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(built, cache)
        agent = cache
        # 2. rootfs with /sbin/flint-agent
        stamp = self.work / "rootfs" / "stamp"
        want = f"{agent.stat().st_mtime_ns}:{self.assets.joinpath('alpine.tgz').stat().st_mtime_ns}"
        if rebuild or not self.rootfs.exists() or not stamp.exists() or stamp.read_text() != want:
            print("[setup] building 256 MiB Alpine rootfs with /sbin/flint-agent")
            root = self.work / "rootfs" / "root"
            shutil.rmtree(root, ignore_errors=True)
            root.mkdir(parents=True)
            subprocess.run(["tar", "-xzf", str(self.assets / "alpine.tgz"), "-C", str(root)],
                           check=True, stderr=subprocess.DEVNULL)
            dst = root / "sbin" / "flint-agent"
            shutil.copy2(agent, dst)
            dst.chmod(0o755)
            self.rootfs.unlink(missing_ok=True)
            subprocess.run(
                [str(MKE2FS), "-q", "-F", "-t", "ext4", "-d", str(root), str(self.rootfs), "256M"],
                check=True,
            )
            stamp.write_text(want)
            shutil.rmtree(root, ignore_errors=True)
        # 3. a store dir for snapshots
        self.store.mkdir(parents=True, exist_ok=True)
        print(f"[setup] vmm={self.vmm} rootfs={self.rootfs} ({self.rootfs.stat().st_size // 2**20} MiB)")

    # -- vmm lifecycle -----------------------------------------------------
    def start(self, tag, restore=None, extra=(), smp=None):
        run_dir = self.work / "run"
        run_dir.mkdir(parents=True, exist_ok=True)
        vsock = run_dir / f"{tag}.v.sock"
        ctl = run_dir / f"{tag}.c.sock"
        log = run_dir / f"{tag}.log"
        vsock.unlink(missing_ok=True)
        ctl.unlink(missing_ok=True)
        args = [str(self.vmm)]
        if restore:
            args += ["--restore", restore, "--store", str(self.store)]
            # flintvmd passes --no-reseed and delivers entropy through the agent
            # `sync` op instead; measurements follow that production path and keep
            # one moving part out of the restore path. See docs/benchmarks.md for
            # the cold-page-cache first-restore effect (the real source of the
            # rare slow first clone).
            if not self.reseed:
                args += ["--no-reseed"]
        else:
            args += [
                "--mem", str(self.mem_mib),
                "--smp", str(smp or self.vcpus),
                "--store", str(self.store),
                "--append", "init=/sbin/flint-agent flint.hostname=bench",
                str(self.kernel), str(self.rootfs),
            ]
        args += ["--vsock-uds", str(vsock), "--control-sock", str(ctl), *extra]
        t0 = time.monotonic()
        logf = open(log, "wb")
        p = subprocess.Popen(args, stdin=subprocess.DEVNULL, stdout=logf,
                             stderr=subprocess.STDOUT, start_new_session=True)
        p._flint = {"t0": t0, "vsock": vsock, "ctl": ctl, "log": log, "logf": logf, "tag": tag}
        self.spawned.append(p.pid)
        return p

    def stop(self, p, graceful=True, timeout=10.0):
        """Stop a VM. Graceful = control-socket `stop` (runs the VMM's cleanup);
        otherwise SIGTERM (the benchmark's "kill", which skips cleanup).

        Important: never SIGTERM a process that is already exiting from a
        graceful stop - p.poll() stays None until the kernel reaps it, and the
        signal would turn a clean exit into -15 (and skip instance-dir cleanup).
        """
        meta = p._flint
        if p.poll() is None and graceful:
            try:
                meta["stop_reply"] = control(meta["ctl"], {"op": "stop"}, timeout=2.0)
            except (OSError, ValueError, TimeoutError) as e:
                meta["stop_error"] = repr(e)
        killed = not graceful
        if p.poll() is None and not graceful:
            # "kill": SIGTERM right away, then wait; SIGKILL only if it refuses.
            try:
                os.killpg(os.getpgid(p.pid), 15)
            except (ProcessLookupError, PermissionError):
                pass
        try:
            p.wait(timeout=timeout if graceful else 3.0)
        except subprocess.TimeoutExpired:
            killed = True
            try:
                os.killpg(os.getpgid(p.pid), 15)
            except (ProcessLookupError, PermissionError):
                pass
            try:
                p.wait(timeout=3)
            except subprocess.TimeoutExpired:
                try:
                    os.killpg(os.getpgid(p.pid), 9)
                except (ProcessLookupError, PermissionError):
                    pass
                try:
                    p.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    pass
        meta["killed"] = killed or not graceful
        meta["logf"].close()
        return p.returncode

    def log_tail(self, p, n=25):
        try:
            return "\n".join(p._flint["log"].read_text(errors="replace").splitlines()[-n:])
        except OSError:
            return ""

    def fail(self, section, what, p=None):
        rec = {"section": section, "what": what, "at": iso_now()}
        if p is not None:
            rec["log_tail"] = self.log_tail(p)
            rec["pid"] = p.pid
        self.failures.append(rec)
        print(f"  !! {what}")

    # -- one cycle ---------------------------------------------------------
    def cycle(self, tag, restore=None, ping_timeout=30.0, smp=None):
        """Spawn one VM, wait for the first pong, return (p, ms, pong) or (p, None)."""
        p = self.start(tag, restore, smp=smp)
        try:
            t_pong, pong = wait_ping(p._flint["vsock"], time.monotonic() + ping_timeout)
            return p, (t_pong - p._flint["t0"]) * 1000.0, pong
        except (TimeoutError, OSError) as e:
            return p, None, str(e)

    # -- results -----------------------------------------------------------
    def save(self, section, payload):
        day = datetime.now().strftime("%Y-%m-%d")
        path = self.out / f"{day}.json"
        doc = {}
        if path.exists():
            try:
                doc = json.loads(path.read_text())
            except json.JSONDecodeError:
                doc = {}
        doc.setdefault("runs", {})
        doc["env"] = self.env()
        doc["runs"][section] = {
            "at": iso_now(), "env": doc["env"], "dirty": self.dirty,
            "load_start": self.load_start, **payload,
        }
        doc["failures"] = self.failures
        text = json.dumps(doc, indent=2) + "\n"
        # Do not bake the operator's home path into a committed result file.
        import re as _re
        text = _re.sub(r"/(?:Users|home)/[^/\"\s]+", "$HOME", text)
        path.write_text(text)
        # m1-sync replaces the worktree, including bench/results; keep a copy
        # outside it so results survive a resync.
        mirror = self.work / "results"
        mirror.mkdir(parents=True, exist_ok=True)
        (mirror / path.name).write_text(text)
        print(f"[out] {path} (mirror {mirror / path.name})")
        return path


# ------------------------------------------------------------------------- benches


def bench_cold(b, n, cpus):
    section = f"cold-{cpus}cpu"
    print(f"\n== cold boot, {cpus} vCPU, n={n}")
    if not b.wait_quiet(section):
        return section, {"skipped": "host busy"}
    b.vcpus = cpus
    samples, failures, uptimes = [], 0, []
    for i in range(n):
        load_before = loadavg()
        p, ms, pong = b.cycle(f"cold-{i}")
        if ms is None:
            failures += 1
            b.fail(section, f"boot {i} failed: {pong}", p)
        else:
            samples.append(ms)
            if isinstance(pong, dict) and pong.get("uptime_ms") is not None:
                uptimes.append(pong["uptime_ms"])
            if i % 10 == 0:
                print(f"  {i:3d}  {ms:7.1f} ms  uptime={pong.get('uptime_ms')}  load={load_before[0]:.1f}")
        b.stop(p)
    payload = {
        "cpus": cpus, "mem_mib": b.mem_mib, "n": n, "failures": failures,
        "samples_ms": [round(x, 2) for x in samples],
        "stats": percentiles(samples),
        "guest_uptime_ms_at_ping": percentiles(uptimes),
        "loadavg": loadavg(), "other_vmms": other_vmms(b.spawned),
        "pressure": pressure_level(),
    }
    print(f"  p50={payload['stats'].get('p50')} ms  p90={payload['stats'].get('p90')} ms  "
          f"max={payload['stats'].get('max')} ms  failures={failures}")
    return section, payload


def make_snapshot(b, name="bench", smp=None):
    """Boot once, wait for the agent, snapshot as `name`, stop."""
    print(f"\n== snapshot {name!r} (once)")
    # Start from a clean slate so the snapshot name is exact and stale instance
    # dirs from earlier runs do not pollute the leak counters.
    for old in (b.store / "snapshots").glob(name + "*"):
        shutil.rmtree(old, ignore_errors=True)
    shutil.rmtree(b.store / "instances", ignore_errors=True)
    p, ms, pong = b.cycle("snap-boot", ping_timeout=60.0, smp=smp)
    if ms is None:
        b.fail("snapshot", f"boot for snapshot failed: {pong}", p)
        b.stop(p)
        return False
    print(f"  guest up in {ms:.1f} ms")
    # Let the guest settle so the snapshot is a quiescent, warm state.
    time.sleep(0.5)
    try:
        reply = control(p._flint["ctl"], {"op": "snapshot", "name": name}, timeout=120.0)
        print(f"  snapshot: {reply}")
    except (OSError, ValueError, TimeoutError) as e:
        b.fail("snapshot", f"snapshot request failed: {e}", p)
        b.stop(p)
        return False
    b.stop(p)
    ok = (b.store / "snapshots" / name).exists()
    if not ok:
        b.fail("snapshot", "snapshot dir missing after capture")
    return ok


def bench_restore(b, n):
    section = "restore"
    print(f"\n== restore, n={n} sequential")
    if not b.wait_quiet(section):
        return section, {"skipped": "host busy"}
    if not make_snapshot(b):
        return section, {"n": 0, "error": "snapshot failed"}
    samples, footprints, failures = [], [], 0
    for i in range(n):
        p, ms, pong = b.cycle(f"rest-{i}", restore="bench")
        if ms is None:
            failures += 1
            b.fail(section, f"restore {i} failed: {pong}", p)
        else:
            samples.append(ms)
            fp = phys_footprint_mib(p.pid)
            if fp is not None:
                footprints.append(fp)
            if i % 10 == 0:
                print(f"  {i:3d}  {ms:6.1f} ms  footprint={fp} MiB")
        b.stop(p)
    payload = {
        "n": n, "failures": failures,
        "samples_ms": [round(x, 2) for x in samples],
        "stats": percentiles(samples),
        "footprint_mib": {"p50": percentiles(footprints).get("p50"), "max": max(footprints) if footprints else None},
        "mem_after": vm_stat(), "loadavg": loadavg(), "other_vmms": other_vmms(b.spawned),
        "pressure": pressure_level(),
    }
    print(f"  p50={payload['stats'].get('p50')} ms  p90={payload['stats'].get('p90')} ms  "
          f"max={payload['stats'].get('max')} ms  failures={failures}")
    return section, payload


def bench_coldrestore(b, cpus_list, n_warm, n_cold, fork_n, fork_reps):
    section = "restore-cold"
    print(f"\n== cold-cache restore: cpus={cpus_list} mem={b.mem_mib} MiB "
          f"warm_n={n_warm} cold_n={n_cold} fork={fork_n}x{fork_reps}")
    if not b.wait_quiet(section):
        return section, {"skipped": "host busy"}
    results = []
    for cpus in cpus_list:
        b.vcpus = cpus
        snap = f"cold-{b.mem_mib}m-{cpus}cpu"
        if not make_snapshot(b, name=snap, smp=cpus):
            results.append({"cpus": cpus, "mem_mib": b.mem_mib, "error": "snapshot failed"})
            continue
        snap_dir = b.store / "snapshots" / snap
        # Flush dirty snapshot writes so MS_INVALIDATE can evict every page.
        subprocess.run(["sync"], check=False)
        # One untimed warmup so "warm" really means every snapshot page is cached.
        wp, wms, wpong = b.cycle(f"cr-warmup-{cpus}", restore=snap, ping_timeout=60.0)
        if wms is None:
            b.fail(section, f"{cpus}cpu warmup restore failed: {wpong}", wp)
        b.stop(wp)
        print(f"  {cpus} vCPU: snapshot ready, warmup {wms and round(wms, 1)} ms")

        def run_batch(kind, n):
            samples, footprints, bds, failures = [], [], [], 0
            for i in range(n):
                if kind == "cold":
                    failed = evict_snapshot(snap_dir)
                    if failed:
                        failures += 1
                        b.fail(section, f"{cpus}cpu cold evict failed for {failed}")
                        break
                    if i == 0:
                        # One-time proof the cache is actually cold (out of band).
                        res = file_resident_pages(snap_dir / "memory.bin")
                        print(f"    [cold check] memory.bin resident pages after eviction: {res}")
                        if res != 0:
                            failures += 1
                            b.fail(section, f"{cpus}cpu eviction left {res} resident pages")
                            break
                p, ms, pong = b.cycle(f"cr-{kind}-{cpus}-{i}", restore=snap, ping_timeout=60.0)
                if ms is None:
                    failures += 1
                    b.fail(section, f"{cpus}cpu {kind} restore {i} failed: {pong}", p)
                    b.stop(p)
                    continue
                logpath = p._flint["log"]
                if i < 3:
                    fp = phys_footprint_mib(p.pid)
                    if fp is not None:
                        footprints.append(fp)
                b.stop(p)
                samples.append(ms)
                bd = parse_restore_breakdown(logpath)
                if bd:
                    bds.append(bd)
                if i % 5 == 0:
                    print(f"    {kind} {i:3d}  {ms:7.1f} ms")
            stats = percentiles(samples)
            return {
                "n": n, "failures": failures,
                "samples_ms": [round(x, 2) for x in samples],
                "stats": stats,
                "footprint_mib": {
                    "p50": percentiles(footprints).get("p50"),
                    "max": max(footprints) if footprints else None,
                },
                "breakdown_ms": summarize_breakdown(bds),
            }

        warm = run_batch("warm", n_warm)
        cold = run_batch("cold", n_cold)
        print(f"  {cpus} vCPU warm p50={warm['stats'].get('p50')} ms p95={warm['stats'].get('p95')} ms; "
              f"cold p50={cold['stats'].get('p50')} ms p95={cold['stats'].get('p95')} ms")

        fork_cold = None
        if fork_n:
            snap_dir = b.store / "snapshots" / snap
            walls, individuals, failures, footprints = [], [], 0, []
            for rep in range(fork_reps):
                failed = evict_snapshot(snap_dir)
                if failed:
                    failures += 1
                    b.fail(section, f"{cpus}cpu fork cold evict failed for {failed}")
                    break
                t0 = time.monotonic()
                procs = [b.start(f"cr-fork-{cpus}-{rep}-{k}", restore=snap) for k in range(fork_n)]
                replied, lock = {}, threading.Lock()
                deadline = time.monotonic() + 60.0

                def wait_clone(p):
                    try:
                        t, _ = wait_ping(p._flint["vsock"], deadline)
                        with lock:
                            replied[p.pid] = (t - t0) * 1000.0
                    except (TimeoutError, OSError, EOFError, ValueError):
                        pass

                threads = [threading.Thread(target=wait_clone, args=(p,), daemon=True) for p in procs]
                for th in threads:
                    th.start()
                for th in threads:
                    th.join(timeout=max(0.1, deadline - time.monotonic()))
                failures += len(procs) - len(replied)
                individuals += list(replied.values())
                rep_fp = [phys_footprint_mib(p.pid) for p in procs if p.pid in replied]
                footprints += [f for f in rep_fp if f]
                wall = max(replied.values()) if replied else None
                for p in procs:
                    b.stop(p)
                if wall:
                    walls.append(wall)
                print(f"    fork-{fork_n} cold rep {rep}: {len(replied)}/{fork_n} replied, wall {wall and round(wall, 1)} ms")
            fork_cold = {
                "n": fork_n, "reps": fork_reps, "failures": failures,
                "wall_ms": [round(x, 2) for x in walls],
                "wall_stats": percentiles(walls),
                "clone_stats": percentiles(individuals),
                "footprint_mib": {
                    "p50": percentiles(footprints).get("p50"),
                    "max": max(footprints) if footprints else None,
                },
            }
            print(f"    fork-{fork_n} cold wall p50={fork_cold['wall_stats'].get('p50')} ms "
                  f"p95={fork_cold['wall_stats'].get('p95')} ms")

        rec = {
            "cpus": cpus, "mem_mib": b.mem_mib,
            "warm": warm, "cold": cold,
            "fork_cold": fork_cold,
            "cold_method": "msync(MS_INVALIDATE) on MAP_SHARED PROT_READ mapping of every snapshot file; no sudo",
            "loadavg": loadavg(), "other_vmms": other_vmms(b.spawned),
            "pressure": pressure_level(), "mem_after": vm_stat(),
        }
        results.append(rec)
        b.save(f"restore-cold-{cpus}cpu-{b.mem_mib}mib", rec)
    return section, {"mem_mib": b.mem_mib, "results": results,
                     "loadavg": loadavg(), "other_vmms": other_vmms(b.spawned)}


def bench_fork(b, sizes, reps=3):
    section = "fork"
    print(f"\n== fork fan-out, N={sizes}")
    if not b.wait_quiet(section):
        return section, {"skipped": "host busy"}
    if not (b.store / "snapshots" / "bench").exists() and not make_snapshot(b):
        return section, {"error": "snapshot failed"}
    results = []
    for n in sizes:
        print(f"  N={n}: spawning" + (f" x{reps}" if reps > 1 else ""))
        walls = []
        footprints = []
        conc_failed = 0
        for rep in range(reps):
            t0 = time.monotonic()
            procs = [b.start(f"fork-{n}-{rep}-{k}", restore="bench") for k in range(n)]
            replied, lock = {}, threading.Lock()
            deadline = time.monotonic() + 60.0

            def wait_clone(p):
                try:
                    t, _ = wait_ping(p._flint["vsock"], deadline)
                    with lock:
                        replied[p.pid] = (t - t0) * 1000.0
                except (TimeoutError, OSError, EOFError, ValueError):
                    pass

            threads = [threading.Thread(target=wait_clone, args=(p,), daemon=True) for p in procs]
            for th in threads:
                th.start()
            for th in threads:
                th.join(timeout=max(0.1, deadline - time.monotonic()))
            wall = (max(replied.values()) if replied else None)
            rep_fp = [phys_footprint_mib(p.pid) for p in procs if p.pid in replied]
            footprints += [f for f in rep_fp if f]
            conc_failed += len(procs) - len(replied)
            for p in procs:
                b.stop(p)
            if wall:
                walls.append(wall)
            print(f"    rep {rep}: {len(replied)}/{n} replied in {wall and round(wall,1)} ms")
        rec = {
            "n": n, "reps": reps, "replied": reps * n - conc_failed, "failed": conc_failed,
            "wall_ms": round(statistics.median(walls), 1) if walls else None,
            "wall_ms_all": [round(w, 1) for w in walls],
            "wall_ms_min": round(min(walls), 1) if walls else None,
            "wall_ms_max": round(max(walls), 1) if walls else None,
            "footprint_mib": {
                "p50": percentiles(footprints).get("p50"),
                "max": max(footprints) if footprints else None,
            } if footprints else {},
            "loadavg": loadavg(), "pressure": pressure_level(),
        }
        print(f"    N={n}: median {rec['wall_ms']} ms  range {rec['wall_ms_all']}  "
              f"footprint p50={rec['footprint_mib'].get('p50')} MiB")
        if rec["failed"]:
            b.fail(section, f"N={n}: {rec['failed']} clones did not reply")
        results.append(rec)
    return section, {"sizes": sizes, "reps": reps, "results": results, "loadavg": loadavg(),
                     "other_vmms": other_vmms(b.spawned)}


def bench_density(b, max_clones):
    section = "density"
    print(f"\n== density: idle restored clones until failure/pressure, max={max_clones}")
    if not b.wait_quiet(section):
        return section, {"skipped": "host busy"}
    if not (b.store / "snapshots" / "bench").exists() and not make_snapshot(b):
        return section, {"error": "snapshot failed"}
    mem0 = vm_stat()
    clones, points = [], []
    failure = None
    for k in range(max_clones):
        p, ms, pong = b.cycle(f"dense-{k}", restore="bench", ping_timeout=20.0)
        if ms is None:
            failure = f"clone {k} did not reply: {pong}"
            b.fail(section, failure, p)
            b.stop(p)
            break
        clones.append(p)
        fp = phys_footprint_mib(p.pid)
        mem = vm_stat()
        press = pressure_level()
        points.append({
            "k": k + 1, "footprint_mib": fp, "free_mib": mem["free_mib"],
            "available_mib": mem["available_mib"], "compressed_mib": mem["compressed_mib"],
            "pressure": press, "load1": loadavg()[0],
        })
        if (k + 1) % 8 == 0:
            print(f"  {k+1:2d} clones  footprint={fp} MiB  free={mem['free_mib']} MiB  pressure={press}")
        if press > 1:
            failure = f"memory pressure level {press} after {k+1} clones"
            break
    mem_after = vm_stat()
    total_fp = sum(p["footprint_mib"] or 0 for p in points)
    # Idle CPU: a restored vCPU bug used to pin 70-80% per clone. Sample after a
    # settle so the boot burst has decayed out of the instantaneous rate.
    time.sleep(3.0)
    sample_pids = [p.pid for p in clones if p.poll() is None][:16]
    pcts = cpu_pct_batch(sample_pids, window=2.0) if sample_pids else []
    ps_avg = {}
    rc, out = run(["ps", "-axo", "%cpu,pid,command"])
    if rc == 0:
        ids = {p.pid for p in clones}
        vals = []
        for line in out.splitlines()[1:]:
            parts = line.split(None, 2)
            if len(parts) >= 2 and parts[1].isdigit() and int(parts[1]) in ids:
                try:
                    vals.append(float(parts[0]))
                except ValueError:
                    pass
        if vals:
            ps_avg = {"n": len(vals), "max": max(vals), "mean": round(statistics.fmean(vals), 1)}
    idle_cpu = {
        "n": len(pcts),
        "p50": percentiles(pcts).get("p50"),
        "max": max(pcts) if pcts else None,
        "mean": round(statistics.fmean(pcts), 1) if pcts else None,
        "ok": bool(pcts) and max(pcts) < 5.0,
        "ps_axo": ps_avg,
    }
    print(f"  fit {len(clones)} clones, sum footprint {total_fp:.0f} MiB, free {mem0['free_mib']} -> {mem_after['free_mib']} MiB, "
          f"idle cpu p50={idle_cpu['p50']}% max={idle_cpu['max']}%")
    for p in clones:
        b.stop(p)
    return section, {
        "max": max_clones, "clones": len(clones), "failure": failure,
        "points": points, "sum_footprint_mib": round(total_fp, 1),
        "idle_cpu_pct": idle_cpu,
        "mem_before": mem0, "mem_after": mem_after,
        "loadavg": loadavg(), "other_vmms": other_vmms(b.spawned),
    }


def cputime_s(pid):
    """Process CPU time (all threads) in seconds from `ps -o time=`."""
    rc, out = run(["ps", "-p", str(pid), "-o", "time="])
    t = out.strip()
    if rc != 0 or not t:
        return None
    t = t.replace(".", ":")
    parts = t.split(":")
    try:
        if len(parts) == 3:      # m:ss.ff
            return int(parts[0]) * 60 + int(parts[1]) + int(parts[2].ljust(2, "0")[:2]) / 100
        if len(parts) == 4:      # h:mm:ss.ff
            return int(parts[0]) * 3600 + int(parts[1]) * 60 + int(parts[2]) + int(parts[3].ljust(2, "0")[:2]) / 100
    except ValueError:
        return None
    return None


def cpu_pct_batch(pids, window=2.0):
    """CPU% of each pid over `window` seconds (0 = idle). Sampled in one batch."""
    before = {p: cputime_s(p) for p in pids}
    t0 = time.monotonic()
    time.sleep(window)
    after = {p: cputime_s(p) for p in pids}
    dt = max(0.001, time.monotonic() - t0)
    out = []
    for p in pids:
        if before[p] is None or after[p] is None:
            continue
        out.append(round(100.0 * (after[p] - before[p]) / dt, 1))
    return out


def df_free_kb(path):
    rc, out = run(["df", "-k", str(path)])
    for line in out.splitlines()[1:]:
        parts = line.split()
        if len(parts) >= 4 and parts[3].isdigit():
            return int(parts[3])
    return None


def is_flint_vmm(pid):
    rc, out = run(["ps", "-p", str(pid), "-o", "comm="])
    return rc == 0 and "flintvm-vmm" in out


def dir_stats(path):
    """(files, KiB on disk via du). Instance disks are APFS clonefiles; du is the
    number a user sees (`du -sh`), while st_size reports 256 MiB per clone."""
    files = sum(len(names) for _, _, names in os.walk(path))
    rc, out = run(["du", "-sk", str(path)])
    kib = int(out.split()[0]) if rc == 0 and out.split() else 0
    return files, kib * 1024


def bench_soak4(b, n_seq=200, rounds=4, concurrent=16):
    """4-vCPU snapshot: 200 sequential restores + `rounds` x `concurrent`
    concurrent restores, every clone must ping, and idle clones must be ~0% CPU."""
    section = "soak4"
    print(f"\n== smp=4 soak: {n_seq} sequential + {rounds}x{concurrent} concurrent restores")
    if not b.wait_quiet(section):
        return section, {"skipped": "host busy"}
    if not make_snapshot(b, name="bench4", smp=4):
        return section, {"error": "snapshot failed"}

    samples, fails = [], 0
    t_seq = time.monotonic()
    for i in range(n_seq):
        p, ms, pong = b.cycle("s4seq", restore="bench4", ping_timeout=60.0)
        if ms is None:
            fails += 1
            b.fail(section, f"sequential 4-vCPU restore {i} failed: {pong}", p)
        else:
            samples.append(ms)
        b.stop(p, graceful=False)
        if (i + 1) % 50 == 0:
            print(f"  sequential {i+1}/{n_seq}  last={ms and round(ms,1)} ms  fails={fails}")
    seq = {
        "n": n_seq, "failures": fails, "samples_ms": [round(x, 2) for x in samples],
        "stats": percentiles(samples), "wall_s": round(time.monotonic() - t_seq, 1),
    }

    rounds_out, cpu_all, conc_fails = [], [], 0
    for r in range(rounds):
        procs = [b.start(f"s4c-{r}-{k}", restore="bench4") for k in range(concurrent)]
        t0 = time.monotonic()
        replied, lock = {}, threading.Lock()
        deadline = time.monotonic() + 120.0

        def wait_clone(p):
            try:
                t, _ = wait_ping(p._flint["vsock"], deadline)
                with lock:
                    replied[p.pid] = (t - t0) * 1000.0
            except (TimeoutError, OSError, EOFError, ValueError):
                pass

        threads = [threading.Thread(target=wait_clone, args=(p,), daemon=True) for p in procs]
        for th in threads:
            th.start()
        for th in threads:
            th.join(timeout=max(0.1, deadline - time.monotonic()))
        wall = max(replied.values()) if replied else None
        time.sleep(3.0)
        live = [p.pid for p in procs if p.poll() is None]
        pcts = cpu_pct_batch(live, window=2.0)
        cpu_all += pcts
        for p in procs:
            b.stop(p, graceful=False)
        missing = len(procs) - len(replied)
        conc_fails += missing
        rounds_out.append({
            "round": r, "n": concurrent, "replied": len(replied), "failed": missing,
            "wall_ms": round(wall, 1) if wall else None,
            "idle_cpu_pct": {"p50": percentiles(pcts).get("p50"), "max": max(pcts) if pcts else None},
            "footprint_mib": percentiles([phys_footprint_mib(p.pid) or 0 for p in procs]).get("p50") if False else None,
        })
        if missing:
            b.fail(section, f"round {r}: {missing}/{concurrent} 4-vCPU clones did not reply")
        print(f"  round {r}: {len(replied)}/{concurrent} replied in "
              f"{wall and round(wall,1)} ms, idle cpu max {max(pcts) if pcts else None}%")

    idle = {
        "n": len(cpu_all),
        "p50": percentiles(cpu_all).get("p50"),
        "max": max(cpu_all) if cpu_all else None,
        "ok": bool(cpu_all) and max(cpu_all) < 5.0,
    }
    payload = {
        "smp": 4, "sequential": seq, "rounds": rounds_out,
        "concurrent_failures": conc_fails, "idle_cpu_pct": idle,
        "all_pinged": fails == 0 and conc_fails == 0,
        "leftover_instances": len(list((b.store / "instances").iterdir()))
        if (b.store / "instances").exists() else 0,
        "loadavg": loadavg(), "other_vmms": other_vmms(b.spawned),
    }
    print(f"  sequential p50={seq['stats'].get('p50')} ms fails={fails}; "
          f"concurrent failures={conc_fails}; idle cpu max={idle['max']}% (ok={idle['ok']})")
    return section, payload


def bench_soak(b, n):
    section = "soak"
    print(f"\n== soak: {n} boot cycles + {n} restore cycles")
    if not b.wait_quiet(section):
        return section, {"skipped": "host busy"}
    if not (b.store / "snapshots" / "bench").exists() and not make_snapshot(b):
        return section, {"error": "snapshot failed"}
    # Scope the leak counters to the soak itself.
    run_dir = b.work / "run"
    for old in list(run_dir.glob("*.sock")) + list(run_dir.glob("*.log")):
        old.unlink(missing_ok=True)
    shutil.rmtree(b.store / "instances", ignore_errors=True)
    df_before = df_free_kb(b.store)

    # Warm the snapshot into the page cache first: the first restore after the
    # snapshot's 512 MiB memory file has been evicted pays a one-time cold-start
    # (guest page faults; the VMM itself reports running at ~17 ms). Recorded
    # separately so the 500-cycle distribution is per-restore cost, not cold start.
    warm = None
    wp, wms, wpong = b.cycle("soak-warm", restore="bench", ping_timeout=60.0)
    if wms is not None:
        warm = round(wms, 1)
        print(f"  warmup restore: {warm} ms (cold page cache is expected to be slow)")
    b.stop(wp, graceful=False)

    def cycles(kind, count):
        samples, fails, killed = [], 0, 0
        t_start = time.monotonic()
        for i in range(count):
            tag = f"soak-{kind}"
            p, ms, pong = b.cycle(tag, restore="bench" if kind == "restore" else None, ping_timeout=30.0)
            if ms is None:
                fails += 1
                b.fail(f"soak-{kind}", f"{kind} {i} failed: {pong}", p)
            else:
                samples.append(ms)
            # boot cycles stop through the control socket; restore cycles are
            # killed, which is what `flintvm stop` on a parked restored guest does
            # in the soak's terms and deliberately skips instance-dir cleanup.
            b.stop(p, graceful=(kind == "boot"))
            if p._flint.get("killed") and kind == "restore":
                killed += 1
            if (i + 1) % 50 == 0:
                print(f"  {kind} {i+1}/{count}  last={ms and round(ms,1)} ms  fails={fails}  "
                      f"elapsed={(time.monotonic()-t_start):.0f}s")
        return {
            "n": count, "failures": fails, "killed": killed,
            "samples_ms": [round(x, 2) for x in samples],
            "stats": percentiles(samples),
            "wall_s": round(time.monotonic() - t_start, 1),
        }

    mem_before = vm_stat()
    boot = cycles("boot", n)
    restore = cycles("restore", n)
    mem_after = vm_stat()
    df_after = df_free_kb(b.store)

    # Leftovers: any VMM process of ours still alive, sockets, instance dirs.
    alive = [p for p in b.spawned if is_flint_vmm(p)]
    run_dir = b.work / "run"
    socks = sorted(str(p.name) for p in run_dir.glob("*.sock")) if run_dir.exists() else []
    logs = len(list(run_dir.glob("*.log"))) if run_dir.exists() else 0
    inst = b.store / "instances"
    inst_dirs = sorted(p.name for p in inst.iterdir()) if inst.exists() else []
    inst_files, inst_bytes = dir_stats(inst) if inst.exists() else (0, 0)

    # One more restore, stopped through the control socket: does the VMM remove
    # its CoW instance dir when it exits on its own? (SIGTERM cannot.)
    before = len(inst_dirs)
    p, ms, pong = b.cycle("soak-graceful", restore="bench", ping_timeout=30.0)
    graceful_ok = ms is not None
    rc = b.stop(p) if graceful_ok else None
    after = len(list(inst.iterdir())) if inst.exists() else 0
    graceful_cleans = graceful_ok and after == before

    # Remove only what this benchmark created; the base snapshot/store stays.
    removed = 0
    if inst.exists():
        for d in list(inst.iterdir()):
            shutil.rmtree(d, ignore_errors=True)
            removed += 1
    for old in run_dir.glob("*.sock"):
        old.unlink(missing_ok=True)
    time.sleep(2.0)  # let exited VMMs' pages be reclaimed before sampling
    mem_final = vm_stat()
    df_cleanup = df_free_kb(b.store)
    payload = {
        "warmup_ms": warm, "boot": boot, "restore": restore,
        "leftovers": {
            "alive_vmms": alive,
            "socket_files": len(socks),
            "log_files": logs,
            "instance_dirs": inst_dirs,
            "instance_files": inst_files,
            "instance_mib": round(inst_bytes / 2**20, 2),
            "graceful_stop_cleans_instance_dir": graceful_cleans,
            "graceful_stop_rc": rc,
            "removed_after_measurement": removed,
        },
        "mem_before": mem_before, "mem_after": mem_after, "mem_final": mem_final,
        "df_free_kb": {"before": df_before, "after": df_after, "after_cleanup": df_cleanup},
        "free_pct": memory_free_pct(),
        "loadavg": loadavg(), "other_vmms": other_vmms(b.spawned),
    }
    print(f"  boot p50={boot['stats'].get('p50')} ms fails={boot['failures']}; "
          f"restore p50={restore['stats'].get('p50')} ms fails={restore['failures']}")
    print(f"  leftovers: vmms={len(alive)} sockets={len(socks)} instance_dirs={len(inst_dirs)}")
    if alive:
        b.fail(section, f"{len(alive)} VMM processes still alive after soak")
    return section, payload


def bench_net(b):
    section = "net"
    print("\n== network (tools/net-smoke.sh)")
    if not b.wait_quiet(section):
        return section, {"skipped": "host busy"}
    script = REPO / "tools" / "net-smoke.sh"
    if not script.exists():
        return section, {"error": "missing tools/net-smoke.sh"}
    env = dict(os.environ)
    env.setdefault("ROOT", str(REPO))
    env.setdefault("ASSETS", str(b.assets))
    t0 = time.monotonic()
    rc, out = run([str(script)], env=env, cwd=str(REPO))
    wall = time.monotonic() - t0
    def grab(pattern, cast=float):
        m = re.search(pattern, out)
        return cast(m.group(1)) if m else None
    payload = {
        "ok": rc == 0 and "PORTFORWARD_OK" in out,
        "wall_s": round(wall, 1),
        "dhcp_lease": grab(r"udhcpc: lease of (\S+) obtained", str),
        "dns_ok": "Name:\texample.com" in out or "DNS FAILED" not in out,
        "http_bytes": grab(r"HTTP_RC=0 BYTES=(\d+)", int),
        "https_bytes": grab(r"HTTPS_RC=0 BYTES=(\d+)", int),
        "latency_ms_total": grab(r"LATENCY_MS_TOTAL=(\d+)", int),
        "latency_n": grab(r"LATENCY_MS_TOTAL=\d+ N=(\d+)", int),
        "throughput_kbps": grab(r"THROUGHPUT_KBPS=(\d+)", int),
        "forward_ok": "PORTFORWARD_OK" in out,
        "loadavg": loadavg(), "other_vmms": other_vmms(b.spawned),
        "pressure": pressure_level(),
    }
    if payload["latency_ms_total"] and payload["latency_n"]:
        payload["latency_ms_per_request"] = round(payload["latency_ms_total"] / payload["latency_n"], 2)
    if payload["throughput_kbps"]:
        payload["throughput_mib_s"] = round(payload["throughput_kbps"] / 1024, 1)
    print(f"  rc={rc} latency={payload.get('latency_ms_per_request')} ms/req "
          f"throughput={payload.get('throughput_mib_s')} MiB/s forward={payload['forward_ok']}")
    if not payload["ok"]:
        b.fail(section, f"net-smoke failed (rc={rc})")
        (b.work / "net-smoke.log").write_text(out)
    return section, payload


# ------------------------------------------------------------------------------ main


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("command", choices=["setup", "cold", "restore", "coldrestore", "fork", "density", "soak", "soak4", "net", "all", "report"])
    ap.add_argument("--vmm", default=str(DEFAULT_VMM))
    ap.add_argument("--assets", default=str(DEFAULT_ASSETS))
    ap.add_argument("--work", default=str(DEFAULT_WORK))
    ap.add_argument("--results", default=str(HERE / "results"))
    ap.add_argument("--cpus", default="1,2", help="cold boot: comma-separated vCPU counts")
    ap.add_argument("--mem", type=int, default=512, help="guest MiB")
    ap.add_argument("--n-cold", type=int, default=50)
    ap.add_argument("--n-restore", type=int, default=50)
    ap.add_argument("--n-cold-restore", type=int, default=20, help="cold-cache restore samples per CPU count")
    ap.add_argument("--cold-fork", type=int, default=8, help="fork N clones from a cold snapshot (0=off)")
    ap.add_argument("--n-soak", type=int, default=500)
    ap.add_argument("--n-soak4", type=int, default=200, help="sequential 4-vCPU restores")
    ap.add_argument("--soak4-rounds", type=int, default=4)
    ap.add_argument("--soak4-concurrent", type=int, default=16)
    ap.add_argument("--fork", default="1,2,4,8,16,32")
    ap.add_argument("--fork-reps", type=int, default=3)
    ap.add_argument("--reseed", action="store_true",
                    help="let the VMM push a vmid reseed on restore (default: off, like flintvmd)")
    ap.add_argument("--max-clones", type=int, default=64)
    ap.add_argument("--rebuild", action="store_true", help="rebuild agent/rootfs")
    ap.add_argument("--max-load", type=float, default=8.0,
                    help="only publish runs started below this 1-min load (0=off)")
    ap.add_argument("--max-foreign", type=int, default=0,
                    help="max foreign flintvm-vmm processes allowed at start (-1=ignore)")
    ap.add_argument("--wait-s", type=int, default=1800, help="max seconds to wait for quiet")
    ap.add_argument("--force", action="store_true",
                    help="run even if the host is busy (results are marked dirty)")
    ap.add_argument("--kernel", default=None,
                    help="guest kernel (default: <assets>/vmlinux-flint if present)")
    args = ap.parse_args()

    if args.command == "report":
        sys.path.insert(0, str(HERE))
        import report
        report.main()
        return

    b = Bench(args)
    t_start = time.monotonic()
    try:
        b.setup(rebuild=args.rebuild)
        if args.command in ("setup",):
            return
        if args.command == "cold":
            for cpus in (int(x) for x in args.cpus.split(",")):
                name, payload = bench_cold(b, args.n_cold, cpus)
                b.save(name, payload)
        elif args.command == "restore":
            name, payload = bench_restore(b, args.n_restore)
            b.save(name, payload)
        elif args.command == "coldrestore":
            cpus_list = [int(x) for x in args.cpus.split(",")]
            name, payload = bench_coldrestore(b, cpus_list, args.n_restore, args.n_cold_restore,
                                              args.cold_fork, args.fork_reps)
            b.save(name, payload)
        elif args.command == "fork":
            name, payload = bench_fork(b, [int(x) for x in args.fork.split(",")], args.fork_reps)
            b.save(name, payload)
        elif args.command == "density":
            name, payload = bench_density(b, args.max_clones)
            b.save(name, payload)
        elif args.command == "soak":
            name, payload = bench_soak(b, args.n_soak)
            b.save(name, payload)
        elif args.command == "soak4":
            name, payload = bench_soak4(b, args.n_soak4, args.soak4_rounds, args.soak4_concurrent)
            b.save(name, payload)
        elif args.command == "net":
            name, payload = bench_net(b)
            b.save(name, payload)
        elif args.command == "all":
            for cpus in (int(x) for x in args.cpus.split(",")):
                name, payload = bench_cold(b, args.n_cold, cpus)
                b.save(name, payload)
            name, payload = bench_restore(b, args.n_restore)
            b.save(name, payload)
            name, payload = bench_fork(b, [int(x) for x in args.fork.split(",")], args.fork_reps)
            b.save(name, payload)
            name, payload = bench_density(b, args.max_clones)
            b.save(name, payload)
            name, payload = bench_net(b)
            b.save(name, payload)
            # soak4 before the long soak: its own load is small, while 500 boot
            # cycles would push the 1-minute load above the gate for the next
            # section's start.
            name, payload = bench_soak4(b, args.n_soak4, args.soak4_rounds, args.soak4_concurrent)
            b.save(name, payload)
            name, payload = bench_soak(b, args.n_soak)
            b.save(name, payload)
    finally:
        # Never leave a benchmark VM behind.
        for p in list(b.spawned):
            rc = run(["kill", "-0", str(p)])[0]
            if rc == 0:
                try:
                    os.killpg(os.getpgid(p), 15)
                except (ProcessLookupError, PermissionError):
                    pass
        print(f"\n[done] {time.monotonic() - t_start:.1f}s, failures: {len(b.failures)}")
        if b.failures:
            for f in b.failures:
                print(f"  FAIL {f['section']}: {f['what']}")


if __name__ == "__main__":
    main()
