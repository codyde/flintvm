#!/usr/bin/env python3
"""End-to-end test of the per-VM egress policy on the Mac (real VMM + real agent).

Boots a throwaway VM with the flint-agent rootfs and drives the guest through
the agent's vsock exec op, while a host HTTP server on 127.0.0.1 (reachable from
the guest as 10.0.2.2) and the real internet provide the destinations.

    python3 bench/net_policy_e2e.py

Checks: allowed domain fetch (DNS + HTTPS), disallowed domain DNS refused,
direct IP to a disallowed host refused, LAN range refused, live policy change,
audit log denials, host port forward still works in `none` mode, and the
overhead of `allow` vs `full` for a 50 MiB download and tiny GETs.
"""

import base64
import http.server
import json
import os
import re
import shutil
import socket
import struct
import subprocess
import sys
import threading
import time
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
VMM = REPO / "target" / "release" / "flintvm-vmm"
BENCH = Path.home() / "flint" / "work" / "bench"
ROOTFS = BENCH / "rootfs" / "alpine-agent.ext4"
WORK = Path("/tmp/flint-policy-e2e")


class Vm:
    def __init__(self, tag, policy=None, extra=()):
        WORK.mkdir(parents=True, exist_ok=True)
        self.uds = WORK / f"{tag}.v.sock"
        self.ctl = WORK / f"{tag}.c.sock"
        self.log = WORK / f"{tag}.log"
        for f in (self.uds, self.ctl):
            f.unlink(missing_ok=True)
        args = [str(VMM), "--net", "user", "--mem", "512", "--smp", "2",
                "--store", str(WORK / "store"), "--vsock-uds", str(self.uds),
                "--control-sock", str(self.ctl),
                "--append", "init=/sbin/flint-agent flint.hostname=policy"]
        if policy is not None:
            args += ["--net-policy", policy]
        args += list(extra)
        args += [str(Path.home() / "flint" / "assets" / "vmlinux-flint"), str(ROOTFS)]
        self._lf = open(self.log, "wb")
        self.p = subprocess.Popen(args, stdin=subprocess.DEVNULL, stdout=self._lf,
                                  stderr=subprocess.STDOUT)
        t0 = time.monotonic()
        while time.monotonic() - t0 < 30:
            try:
                self._request(b'{"op":"ping"}')
                return
            except Exception:
                if self.p.poll() is not None:
                    raise RuntimeError("VMM exited:\n" + self.log.read_text()[-2000:])
            time.sleep(0.02)
        raise RuntimeError("agent never answered")

    # -- agent exec --------------------------------------------------------
    def _connect(self):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(60)
        s.connect(str(self.uds))
        s.sendall(b"CONNECT 5252\n")
        line = b""
        while not line.endswith(b"\n"):
            ch = s.recv(1)
            if not ch:
                raise EOFError("vsock closed")
            line += ch
        if not line.startswith(b"OK"):
            raise RuntimeError(f"CONNECT refused: {line!r}")
        return s

    def _request(self, obj):
        s = self._connect()
        try:
            payload = obj if isinstance(obj, bytes) else json.dumps(obj).encode()
            s.sendall(struct.pack(">I", len(payload)) + payload)
            hdr = s.recv(4)
            n = struct.unpack(">I", hdr)[0]
            body = b""
            while len(body) < n:
                body += s.recv(n - len(body))
            return json.loads(body)
        finally:
            s.close()

    def exec(self, argv, timeout=30.0):
        """Run a command in the guest; returns (exit_code, stdout, stderr)."""
        s = self._connect()
        deadline = time.monotonic() + timeout
        try:
            payload = json.dumps({"op": "exec", "argv": argv}).encode()
            s.sendall(struct.pack(">I", len(payload)) + payload)
            out, err, code = b"", b"", None
            while True:
                left = deadline - time.monotonic()
                if left <= 0:
                    raise TimeoutError(f"exec {argv!r} timed out")
                s.settimeout(left)
                hdr = b""
                while len(hdr) < 4:
                    ch = s.recv(4 - len(hdr))
                    if not ch:
                        raise EOFError("agent closed mid-exec")
                    hdr += ch
                n = struct.unpack(">I", hdr)[0]
                body = b""
                while len(body) < n:
                    body += s.recv(n - len(body))
                ev = json.loads(body)
                kind = ev.get("kind")
                if kind == "stdout":
                    out += base64.b64decode(ev.get("data") or "")
                elif kind == "stderr":
                    err += base64.b64decode(ev.get("data") or "")
                elif kind == "exit":
                    code = ev.get("code")
                    if code is None:
                        code = -int(ev.get("signal") or 0)
                    break
                elif kind == "error":
                    raise RuntimeError(f"agent error: {ev}")
            return code, out.decode(errors="replace"), err.decode(errors="replace")
        finally:
            s.close()

    def control(self, req):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(5)
        s.connect(str(self.ctl))
        s.sendall(json.dumps(req).encode() + b"\n")
        buf = b""
        while not buf.endswith(b"\n"):
            ch = s.recv(4096)
            if not ch:
                break
            buf += ch
        s.close()
        return json.loads(buf.decode().strip())

    def stop(self):
        try:
            self.control({"op": "stop"})
        except Exception:
            pass
        try:
            self.p.wait(timeout=5)
        except Exception:
            self.p.kill()
        self._lf.close()


RESULTS = []


def loadavg():
    out = subprocess.run(["sysctl", "-n", "vm.loadavg"], capture_output=True, text=True).stdout
    nums = re.findall(r"[\d.]+", out)
    return float(nums[0]) if nums else 0.0


def foreign_vmms():
    out = subprocess.run(["pgrep", "-f", "flint(vm)?-vmm"], capture_output=True, text=True).stdout
    return len([x for x in out.split() if x.isdigit()])


def check(name, ok, detail=""):
    RESULTS.append((name, ok, detail))
    print(f"{'PASS' if ok else 'FAIL'}  {name}" + (f"  [{detail}]" if detail else ""))


def serve_dir(directory):
    handler = lambda *a, **k: http.server.SimpleHTTPRequestHandler(*a, directory=directory, **k)
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv, srv.server_address[1]


def main():
    if not ROOTFS.exists():
        sys.exit(f"missing {ROOTFS}; run `python3 bench/bench.py setup` first")
    www = WORK / "www"
    shutil.rmtree(www, ignore_errors=True)
    www.mkdir(parents=True)
    (www / "tiny.txt").write_text("tiny")
    with open(www / "blob.bin", "wb") as f:
        f.write(os.urandom(50 * 1024 * 1024))
    srv, http_port = serve_dir(str(www))
    print(f"host http server on 127.0.0.1:{http_port} (guest sees 10.0.2.2:{http_port})")
    ms = lambda: time.monotonic() * 1000

    # ------------------------------------------------------------------ allow
    vm = Vm("allow", policy="allow:10.0.2.2/32,example.com")
    try:
        code, out, err = vm.exec(["wget", "-qO-", f"http://10.0.2.2:{http_port}/tiny.txt"])
        check("allow: host gateway fetch (allowed CIDR)", code == 0 and out.strip() == "tiny", f"rc={code} {out!r}")

        code, out, err = vm.exec(["sh", "-c", "nslookup example.com 2>&1"])
        check("allow: allowed domain resolves (DNS filtered+forwarded)", code == 0 and "example.com" in out and "Address" in out)
        code, out, err = vm.exec(["sh", "-c", f"wget -qO- https://example.com | head -c 40"])
        check("allow: fetch allowed domain over HTTPS", code == 0 and ("html" in out.lower() or len(out) > 10), f"rc={code} {out!r}")

        code, out, err = vm.exec(["sh", "-c", "nslookup pypi.org 2>&1"])
        text = out + err
        check("allow: disallowed domain DNS refused", "REFUSED" in text,
              text.strip().splitlines()[-1] if text.strip() else "no output")
        code, out, err = vm.exec(["sh", "-c", f"wget -T 3 -qO /dev/null https://pypi.org 2>&1"])
        check("allow: disallowed domain fetch fails", code != 0)

        t0 = ms()
        code, out, err = vm.exec(["sh", "-c", "nc -w 3 1.1.1.1 443 </dev/null >/dev/null 2>&1; echo rc=$?"])
        dt = ms() - t0
        check("allow: direct IP to known resolver refused fast", "rc=0" not in out and dt < 2500, f"{dt:.0f} ms")
        t0 = ms()
        code, out, err = vm.exec(["sh", "-c", "nc -w 3 93.184.216.34 80 </dev/null >/dev/null 2>&1; echo rc=$?"])
        dt = ms() - t0
        check("allow: direct IP to unlisted host refused fast", "rc=0" not in out and dt < 2500, f"{dt:.0f} ms")

        code, out, err = vm.exec(["sh", "-c", "nc -w 3 192.168.1.1 80 </dev/null >/dev/null 2>&1; echo rc=$?"])
        check("allow: LAN range refused", out.strip() == "rc=1", out.strip())
        code, out, err = vm.exec(["sh", "-c", "nc -w 3 169.254.169.254 80 </dev/null >/dev/null 2>&1; echo rc=$?"])
        check("allow: metadata range refused", out.strip() == "rc=1", out.strip())

        log = vm.control({"op": "net_log", "limit": 200})
        entries = log.get("entries", [])
        reasons = [(e["proto"], e["action"], e.get("domain"), e["reason"]) for e in entries]
        has = lambda proto, reason, dom=None: any(
            e["proto"] == proto and e["action"] == "deny" and e["reason"] == reason
            and (dom is None or e.get("domain") == dom)
            for e in entries
        )
        check("log: denied DNS shows domain + reason",
              has("dns", "domain not in allowlist", "pypi.org"), str([r for r in reasons if r[0] == "dns"][:4]))
        check("log: known resolver denial logged",
              has("tcp", "known DNS/DoH resolver blocked by IP"))
        check("log: unlisted IP denial logged", has("tcp", "not in allowlist"))
        check("log: LAN denial logged", has("tcp", "lan/metadata range blocked"))
        check("log: LAN denial is not also logged as allowed",
              not any(e["proto"] == "tcp" and e["action"] == "allow"
                      and e.get("ip", "").startswith(("192.168.", "169.254."))
                      for e in entries),
              str([e for e in entries if e.get("ip", "").startswith(("192.168.", "169.254."))])[:160])
        ok_entries = [e for e in entries if e["proto"] == "dns" and e["action"] == "allow" and e.get("domain") == "example.com"]
        check("log: allowed DNS entry recorded", len(ok_entries) >= 1)
        ok_tcp = [e for e in entries if e["proto"] == "tcp" and e["action"] == "allow" and e.get("domain") == "example.com"]
        check("log: allowed TCP entry carries domain + bytes", len(ok_tcp) >= 1 and (ok_tcp[0]["bytes_tx"] + ok_tcp[0]["bytes_rx"]) > 0,
              str(ok_tcp[0] if ok_tcp else None)[:110])

        # ---------------------------------------------------- live policy changes
        r = vm.control({"op": "net_policy", "spec": "none"})
        check("live: set policy none", r.get("ok") is True and r["policy"]["mode"] == "none")
        code, out, err = vm.exec(["sh", "-c", f"wget -T 3 -qO- http://10.0.2.2:{http_port}/tiny.txt 2>&1"])
        check("live: egress blocked after switching to none", code != 0)
        r = vm.control({"op": "net_policy"})
        check("live: get returns current policy", r.get("ok") is True and r["policy"]["mode"] == "none")
        r = vm.control({"op": "net_policy", "spec": "allow:10.0.2.2/32"})
        check("live: set policy allow:10.0.2.2/32", r.get("ok") is True and r["policy"]["mode"] == "allow")
        code, out, err = vm.exec(["wget", "-qO-", f"http://10.0.2.2:{http_port}/tiny.txt"])
        check("live: egress works again after allow update", code == 0 and out.strip() == "tiny")
        r = vm.control({"op": "net_policy", "policy": {"mode": "allow", "domains": ["example.com"], "cidrs": ["10.0.2.2/32"]}})
        check("live: JSON policy object accepted", r.get("ok") is True and r["policy"]["summary"].startswith("allow"))
        r = vm.control({"op": "net_policy", "spec": "bogus"})
        check("live: bad policy rejected", r.get("ok") is False and "unknown network policy" in r.get("error", ""))
    finally:
        vm.stop()

    # ------------------------------------------------------------------- none
    probe = socket.socket()
    probe.bind(("127.0.0.1", 0))
    fwd = probe.getsockname()[1]
    probe.close()
    vm = Vm("none", policy="none", extra=["--port", f"{fwd}:8080"])
    try:
        code, out, err = vm.exec(["sh", "-c", f"wget -T 3 -qO- http://10.0.2.2:{http_port}/tiny.txt 2>&1"])
        check("none: guest egress refused", code != 0)
        code, out, err = vm.exec(["sh", "-c", "nslookup example.com 2>&1"])
        text = out + err
        check("none: DNS refused", "REFUSED" in text and "Name:" not in text,
              text.strip().splitlines()[-1] if text.strip() else "no output")
        # Host -> guest port forward still works in none mode.
        vm.exec(["sh", "-c", "(while true; do printf 'HTTP/1.0 200 OK\\r\\n\\r\\nhello-from-guest-none' | nc -l -p 8080 >/dev/null 2>&1; done) >/dev/null 2>&1 & sleep 0.7; echo up"])
        body = ""
        for _ in range(20):
            r = subprocess.run(["curl", "-s", "--max-time", "1", f"http://127.0.0.1:{fwd}/h.txt"], capture_output=True, text=True)
            if r.stdout.strip():
                body = r.stdout.strip()
                break
            time.sleep(0.2)
        check("none: host->guest port forward still works", body == "hello-from-guest-none", repr(body))
        log = vm.control({"op": "net_log", "limit": 50})
        check("none: denials logged", any(e["action"] == "deny" for e in log.get("entries", [])))
        stats = vm.control({"op": "info"})
        check("control: info still answers", stats.get("ok") is True)
    finally:
        vm.stop()

    # ------------------------------------------------------------------- full
    vm = Vm("full", policy="full")
    try:
        code, out, err = vm.exec(["sh", "-c", "nslookup example.com 2>&1"])
        text = out + err
        check("full: DNS still resolves through the gateway", "Address" in text and "REFUSED" not in text,
              text.strip().splitlines()[-1] if text.strip() else "no output")
        code, out, err = vm.exec(["sh", "-c", "wget -qO- https://example.com | head -c 40"])
        check("full: HTTPS fetch of a public name works", code == 0 and len(out) > 10, f"rc={code} {out!r}")
        code, out, err = vm.exec(["sh", "-c", f"wget -qO- http://10.0.2.2:{http_port}/tiny.txt"])
        check("full: gateway alias (host loopback) works", code == 0 and out.strip() == "tiny", f"rc={code} {out!r}")
        code, out, err = vm.exec(["sh", "-c", "nc -w 2 192.168.1.1 80 </dev/null >/dev/null 2>&1; echo rc=$?"])
        check("full: LAN range blocked by default", out.strip() == "rc=1", out.strip())
        code, out, err = vm.exec(["sh", "-c", "nc -w 2 169.254.169.254 80 </dev/null >/dev/null 2>&1; echo rc=$?"])
        check("full: metadata range blocked by default", out.strip() == "rc=1", out.strip())
        log = vm.control({"op": "net_log", "limit": 30})
        check("full: LAN denials are logged",
              any(e["reason"] == "lan/metadata range blocked" for e in log.get("entries", [])))
        check("full: normal connections are logged as allowed",
              any(e["action"] == "allow" and e["proto"] == "tcp" for e in log.get("entries", [])))
    finally:
        vm.stop()

    # -------------------------------------------------------------- JSON + LAN
    vm = Vm("json", policy='{"mode":"full","allow_lan":true}')
    try:
        r = vm.control({"op": "net_policy"})
        check("json: full + allow_lan accepted", r.get("ok") is True and r["policy"]["allow_lan"] is True and r["policy"]["mode"] == "full")
        code, out, err = vm.exec(["sh", "-c", "nc -w 2 192.168.1.250 80 </dev/null >/dev/null 2>&1; echo done"])
        log = vm.control({"op": "net_log", "limit": 20})
        lan_denied = any(e["reason"] == "lan/metadata range blocked" for e in log.get("entries", []))
        check("json: allow_lan means the LAN range is not blocked by policy", not lan_denied)
    finally:
        vm.stop()

    # --------------------------------------------------------------- overhead
    def download(vm, url_path, kind):
        if kind == "blob":
            t0 = ms()
            code, out, err = vm.exec(["sh", "-c", f"wget -qO /dev/null {url_path}"], timeout=120)
            dt = ms() - t0
            return (50 * 1024 / (dt / 1000.0)) if code == 0 and dt > 0 else None  # KiB/s
        t0 = ms()
        code, out, err = vm.exec(["sh", "-c", f"for i in $(seq 20); do wget -qO /dev/null {url_path} || exit 1; done"])
        dt = ms() - t0
        return (dt / 20.0) if code == 0 else None

    load, vmms = loadavg(), foreign_vmms()
    clean = load < 8 and vmms == 0
    print(f"\nmeasurement environment: load {load:.2f}, {vmms} flintvm-vmm processes "
          f"-> {'CLEAN' if clean else 'DIRTY (shared host; best-of-N used)'}")
    perfs = {"full": {"bw": [], "lat": []}, "allow": {"bw": [], "lat": []}}
    vm = Vm("perf", policy="allow:10.0.2.2/32")
    try:
        blob = f"http://10.0.2.2:{http_port}/blob.bin"
        tiny = f"http://10.0.2.2:{http_port}/tiny.txt"
        # Warm the path through the gateway page tables before measuring.
        vm.exec(["sh", "-c", f"wget -qO /dev/null {tiny}"])
        for round_no in range(6):
            # Alternate which mode goes first: both suffer the same interference.
            order = ("full", "allow") if round_no % 2 == 0 else ("allow", "full")
            for mode in order:
                vm.control({"op": "net_policy", "spec": "full" if mode == "full" else "allow:10.0.2.2/32"})
                bw = download(vm, blob, "blob")
                lat = download(vm, tiny, "lat")
                if bw:
                    perfs[mode]["bw"].append(bw)
                if lat:
                    perfs[mode]["lat"].append(lat)
        med = lambda xs: sorted(xs)[len(xs) // 2] if xs else None
        best = lambda xs: max(xs) if xs else None
        full_bw, allow_bw = best(perfs["full"]["bw"]), best(perfs["allow"]["bw"])
        full_lat, allow_lat = med(perfs["full"]["lat"]), med(perfs["allow"]["lat"])
        print("\noverhead (5 interleaved rounds):")
        for mode in ("full", "allow"):
            bs, ls = perfs[mode]["bw"], perfs[mode]["lat"]
            print(f"  {mode:5s}: 50 MiB {max(bs)/1024:.0f} MiB/s best / "
                  f"{med(bs)/1024:.0f} median, tiny GET {med(ls):.2f} ms median")
        check("overhead: both modes transfer data", bool(full_bw and allow_bw and full_lat and allow_lat))
        if full_bw and allow_bw:
            check("overhead: allow stays within 15% of full throughput",
                  allow_bw >= full_bw * 0.85, f"{(allow_bw/full_bw - 1)*100:+.1f}%")
        if full_lat and allow_lat:
            check("overhead: allow latency within 0.5 ms of full", allow_lat <= full_lat + 0.5,
                  f"{allow_lat - full_lat:+.2f} ms")
    finally:
        vm.stop()

    srv.shutdown()
    print(f"\nload {load:.2f}, {vmms} other VMMs at the overhead run")
    failed = [r for r in RESULTS if not r[1]]
    print(f"\n{len(RESULTS) - len(failed)}/{len(RESULTS)} checks passed")
    if failed:
        for name, _, detail in failed:
            print(f"  FAILED: {name} {detail}")
        sys.exit(1)


if __name__ == "__main__":
    main()
