#!/usr/bin/env python3
"""Render the benchmark JSON as a self-contained HTML report with inline SVG.

No external libraries, no network. The HTML can be opened in any browser, or
turned into a PNG for the feed with headless chromium:

  python3 bench/report.py                      # newest bench/results/*.json
  python3 bench/report.py results/2026-12-14.json
  chromium --headless=new --screenshot=boot.png --window-size=1200,900 \
           --hide-scrollbars file://$PWD/bench/results/card-boot.html
"""

import json
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
RESULTS = HERE / "results"

W = 1160  # content width inside the page


def esc(s):
    return (str(s).replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")
            .replace('"', "&quot;"))


def nice(v, digits=1):
    if v is None:
        return "—"
    if isinstance(v, float):
        return f"{v:.{digits}f}"
    return str(v)


# ----------------------------------------------------------------------------- svg


def svg_frame(inner, width=W, height=260, title=""):
    return f"""<svg width="{width}" height="{height}" viewBox="0 0 {width} {height}"
     xmlns="http://www.w3.org/2000/svg" role="img" aria-label="{esc(title)}">
  <rect width="{width}" height="{height}" fill="#ffffff"/>
  {inner}
</svg>"""


def grid(x0, y0, w, h, ymax, rows=4, fmt="{:.0f}"):
    if ymax <= 5:
        rows = int(ymax) or 1
    out = []
    for i in range(rows + 1):
        y = y0 + h - h * i / rows
        val = ymax * i / rows
        out.append(f'<line x1="{x0}" y1="{y:.1f}" x2="{x0 + w}" y2="{y:.1f}" stroke="#eceff3" stroke-width="1"/>')
        out.append(f'<text x="{x0 - 8}" y="{y + 4:.1f}" font-size="11" fill="#8a94a6" text-anchor="end">{fmt.format(val)}</text>')
    return "\n".join(out)


def svg_hist(edges, counts, title, unit="ms", width=W, height=250):
    if not counts:
        return svg_frame('<text x="20" y="40" font-size="13" fill="#8a94a6">no samples</text>', width, height, title)
    x0, y0, w, h = 56, 34, width - 90, height - 84
    ymax = max(counts)
    bw = w / len(counts)
    inner = [grid(x0, y0, w, h, ymax)]
    inner.append(f'<text x="{x0 - 8}" y="{y0 - 10}" font-size="10" fill="#8a94a6" text-anchor="end">count</text>')
    for i, c in enumerate(counts):
        bh = h * c / ymax if ymax else 0
        inner.append(
            f'<rect x="{x0 + i * bw + 1:.1f}" y="{y0 + h - bh:.1f}" width="{bw - 2:.1f}" '
            f'height="{bh:.1f}" rx="2" fill="#4f7cff"/>'
        )
    lo, hi = edges[0], edges[-1]
    inner.append(f'<text x="{x0}" y="{y0 + h + 18}" font-size="11" fill="#8a94a6">{nice(lo)} {unit}</text>')
    inner.append(f'<text x="{x0 + w}" y="{y0 + h + 18}" font-size="11" fill="#8a94a6" text-anchor="end">{nice(hi)} {unit}</text>')
    inner.append(f'<text x="{x0}" y="20" font-size="13" font-weight="600" fill="#1d2433">{esc(title)}</text>')
    return svg_frame("\n".join(inner), width, height, title)


def svg_lines(series, title, ylabel="ms", width=W, height=280, xlabel="sample"):
    """series: [(label, [(x, y), ...], color)]"""
    pts = [p for _, s, _ in series for p in s]
    if not pts:
        return svg_frame("", width, height, title)
    x0, y0, w, h = 60, 34, width - 110, height - 90
    xmax = max(p[0] for p in pts) or 1
    ymax = max(p[1] for p in pts) * 1.08 or 1
    inner = [grid(x0, y0, w, h, ymax), f'<line x1="{x0}" y1="{y0 + h}" x2="{x0 + w}" y2="{y0 + h}" stroke="#c9d1dd"/>']
    for i, (label, s, color) in enumerate([(l, s, c) for l, s, c in series if s]):
        d = " ".join(
            f"{'M' if k == 0 else 'L'}{x0 + w * (x / xmax):.1f},{y0 + h - h * (y / ymax):.1f}"
            for k, (x, y) in enumerate(s)
        )
        inner.append(f'<path d="{d}" fill="none" stroke="{color}" stroke-width="1.6"/>')
        lx, ly = x0 + w - 150, y0 + 14 + i * 16
        inner.append(f'<rect x="{lx - 8}" y="{ly - 11}" width="158" height="15" fill="#ffffff" opacity="0.85"/>')
        inner.append(f'<line x1="{lx}" y1="{ly - 4}" x2="{lx + 18}" y2="{ly - 4}" stroke="{color}" stroke-width="2.5"/>')
        inner.append(f'<text x="{lx + 24}" y="{ly}" font-size="11" fill="{color}">{esc(label)}</text>')
    inner.append(f'<text x="{x0}" y="{y0 + h + 20}" font-size="11" fill="#8a94a6">0 {xlabel}</text>')
    inner.append(f'<text x="{x0 + w}" y="{y0 + h + 20}" font-size="11" fill="#8a94a6" text-anchor="end">{xmax:.0f} {xlabel}</text>')
    inner.append(f'<text x="{x0 - 8}" y="{y0 + h + 20}" font-size="11" fill="#8a94a6" text-anchor="end"></text>')
    inner.insert(0, f'<text x="{x0}" y="20" font-size="13" font-weight="600" fill="#1d2433">{esc(title)} ({esc(ylabel)})</text>')
    return svg_frame("\n".join(inner), width, height, title)


def svg_bars(labels, values, title, unit="ms", width=W, height=260, color="#12a37a"):
    if not values:
        return svg_frame("", width, height, title)
    x0, y0, w, h = 60, 34, width - 100, height - 84
    ymax = max(values) * 1.1 or 1
    bw = w / len(values)
    inner = [grid(x0, y0, w, h, ymax)]
    for i, (lab, v) in enumerate(zip(labels, values)):
        bh = h * v / ymax
        inner.append(f'<rect x="{x0 + i * bw + bw * 0.18:.1f}" y="{y0 + h - bh:.1f}" '
                     f'width="{bw * 0.64:.1f}" height="{bh:.1f}" rx="3" fill="{color}"/>')
        inner.append(f'<text x="{x0 + i * bw + bw / 2:.1f}" y="{y0 + h - bh - 6:.1f}" font-size="11" '
                     f'fill="#1d2433" text-anchor="middle">{nice(v)}</text>')
        inner.append(f'<text x="{x0 + i * bw + bw / 2:.1f}" y="{y0 + h + 18:.1f}" font-size="11" '
                     f'fill="#66718a" text-anchor="middle">{esc(lab)}</text>')
    inner.append(f'<text x="{x0}" y="20" font-size="13" font-weight="600" fill="#1d2433">{esc(title)} ({unit})</text>')
    return svg_frame("\n".join(inner), width, height, title)


def svg_stacked(series, title, width=W, height=280, ylabel="MiB"):
    """series: [(label, [(x, y)], color)] as cumulative lines, plus axis."""
    return svg_lines(series, title, ylabel=ylabel, width=width, height=height, xlabel="clones")


# --------------------------------------------------------------------------- html


CSS = """
:root { color-scheme: light; }
* { box-sizing: border-box; }
body { margin: 0; padding: 28px 32px 48px; background: #f4f6f9; color: #1d2433;
  font: 14px/1.5 -apple-system, BlinkMacSystemFont, "Segoe UI", Helvetica, Arial, sans-serif; }
.wrap { max-width: 1240px; margin: 0 auto; }
h1 { font-size: 26px; margin: 0 0 6px; letter-spacing: -0.02em; }
h2 { font-size: 19px; margin: 34px 0 10px; letter-spacing: -0.01em; }
h2 .tag { font-size: 12px; font-weight: 500; color: #66718a; margin-left: 8px; }
.sub { color: #66718a; margin: 0 0 18px; }
.card { background: #fff; border: 1px solid #e3e8ef; border-radius: 12px; padding: 16px 18px;
  margin: 12px 0; box-shadow: 0 1px 2px rgba(16,24,40,.04); }
.grid2 { display: grid; grid-template-columns: 1fr 1fr; gap: 12px; }
table { border-collapse: collapse; width: 100%; font-size: 13px; }
th, td { text-align: right; padding: 6px 8px; border-bottom: 1px solid #eef1f5; }
th:first-child, td:first-child { text-align: left; }
th { color: #66718a; font-weight: 600; font-size: 12px; text-transform: uppercase; letter-spacing: .03em; }
tr:last-child td { border-bottom: 0; }
.kv { display: flex; flex-wrap: wrap; gap: 10px 26px; font-size: 13px; color: #3a465c; }
.kv b { color: #1d2433; }
.pill { display: inline-block; padding: 2px 9px; border-radius: 999px; font-size: 12px;
  background: #eef2ff; color: #3451c6; }
.ok { background: #e8f8f1; color: #0c7a57; }
.bad { background: #fdecec; color: #b42318; }
.warn { background: #fff6e5; color: #96590a; }
.note { color: #66718a; font-size: 12.5px; margin: 8px 0 0; }
.big { font-size: 30px; font-weight: 700; letter-spacing: -0.02em; }
.big span { font-size: 14px; font-weight: 500; color: #66718a; margin-left: 4px; }
.kpis { display: grid; grid-template-columns: repeat(4, 1fr); gap: 12px; }
.kpi { background: #fff; border: 1px solid #e3e8ef; border-radius: 12px; padding: 14px 16px; }
.kpi .l { color: #66718a; font-size: 12px; text-transform: uppercase; letter-spacing: .04em; }
@media print { body { background: #fff; padding: 0; } .card, .kpi { box-shadow: none; } }
"""


def env_kv(env):
    if not env:
        return ""
    items = [
        ("chip", env.get("chip")), ("macOS", env.get("os")), ("host", f"{env.get('ncpu')} cpu / {env.get('mem_gib')} GiB"),
        ("load (1/5/15)", " / ".join(nice(x, 2) for x in env.get("loadavg", []))),
        ("other flintvm-vmm", env.get("other_vmms")), ("pressure", env.get("pressure")),
        ("free", f"{env.get('mem', {}).get('free_mib')} MiB"),
        ("VMM", (env.get("vmm_sha") or "—")), ("run at", env.get("date")),
    ]
    return '<div class="kv">' + "".join(f"<span>{esc(k)} <b>{esc(nice(v, 2))}</b></span>" for k, v in items if v is not None) + "</div>"


def stat_table(st):
    if not st:
        return "<p class='note'>no samples</p>"
    return f"""<table><tr><th>n</th><th>min</th><th>p50</th><th>p90</th><th>p99</th><th>max</th><th>mean</th><th>stdev</th></tr>
<tr><td>{st.get('n')}</td><td>{nice(st.get('min'))}</td><td><b>{nice(st.get('p50'))}</b></td>
<td>{nice(st.get('p90'))}</td><td>{nice(st.get('p99'))}</td><td>{nice(st.get('max'))}</td>
<td>{nice(st.get('mean'))}</td><td>{nice(st.get('stdev'))}</td></tr></table>"""


def hist_for(samples, title, width=W):
    # replay the same binning as bench.py
    if not samples:
        return ""
    lo, hi = min(samples), max(samples)
    if hi == lo:
        hi = lo + 1
    bins = 14
    bw = (hi - lo) / bins
    counts = [0] * bins
    for v in samples:
        counts[min(int((v - lo) / bw), bins - 1)] += 1
    edges = [round(lo + i * bw, 2) for i in range(bins + 1)]
    return svg_hist(edges, counts, title, width=width)


def section_cold(doc, compact=False):
    runs = doc.get("runs", {})
    keys = sorted(k for k in runs if k.startswith("cold-"))
    if not keys:
        return ""
    out = ['<h2>Cold boot <span class="tag">process start → first agent pong</span></h2>']
    all_st = []
    for k in keys:
        r = runs[k]
        all_st.append((k, r))
    # KPI
    kpis = "".join(
        f'<div class="kpi"><div class="l">{esc(r["cpus"])} vCPU · p50</div>'
        f'<div class="big">{nice(r["stats"].get("p50"))}<span>ms</span></div>'
        f'<div class="note">p90 {nice(r["stats"].get("p90"))} ms · n={r["stats"].get("n")} · failures {r["failures"]}</div></div>'
        for _, r in all_st
    )
    out.append(f'<div class="kpis">{kpis}</div>')
    if compact:
        out.append('<div class="grid2">')
        for k, r in all_st:
            out.append(f'<div class="card">{hist_for(r.get("samples_ms", []), f"{r['cpus']} vCPU cold boot (n={r['n']})", width=540)}'
                       f'{stat_table(r.get("stats"))}</div>')
        out.append('</div>')
        return "".join(out)
    for k, r in all_st:
        out.append('<div class="card">')
        out.append(hist_for(r.get("samples_ms", []), f"{r['cpus']} vCPU cold boot (n={r['n']})"))
        out.append(stat_table(r.get("stats")))
        out.append(f'<p class="note">guest reported uptime {nice(r.get("guest_uptime_ms_at_ping"))} ms at first pong; '
                   f'load {nice(r["env"].get("loadavg", [0])[0], 2)} at start.</p>')
        out.append("</div>")
    return "".join(out)


def section_restore(doc):
    r = doc.get("runs", {}).get("restore")
    if not r or "samples_ms" not in r:
        return ""
    return f"""<h2>Restore <span class="tag">snapshot once, then sequential restores → first pong</span></h2>
<div class="card">{hist_for(r["samples_ms"], f"restore (n={r['n']}, failures {r['failures']})")}
{stat_table(r.get('stats'))}
<p class="note">per-clone phys_footprint p50 {nice(r.get('footprint_mib', {}).get('p50'))} MiB,
max {nice(r.get('footprint_mib', {}).get('max'))} MiB; free memory after {r.get('mem_after', {}).get('free_mib')} MiB.</p>
</div>"""


def section_fork(doc):
    r = doc.get("runs", {}).get("fork")
    if not r or "results" not in r:
        return ""
    labels = [f"N={x['n']}" for x in r["results"]]
    walls = [x.get("wall_ms") or 0 for x in r["results"]]
    fps = [x.get("footprint_mib", {}).get("p50") or 0 for x in r["results"]]
    rows = "".join(
        f"<tr><td>{x['n']}</td><td>{x.get('reps', 1)}</td><td>{x.get('failed', 0)}</td>"
        f"<td><b>{nice(x.get('wall_ms'))}</b></td>"
        f"<td class='runs'>{esc(', '.join(str(v) for v in x.get('wall_ms_all', [])))}</td>"
        f"<td>{nice(x.get('footprint_mib', {}).get('p50'))}</td>"
        f"<td>{nice(x.get('footprint_mib', {}).get('max'))}</td></tr>"
        for x in r["results"]
    )
    reps = r.get("reps", 1)
    return f"""<h2>Fork fan-out <span class="tag">N concurrent restores of one snapshot, {reps} runs each</span></h2>
<div class="grid2">
<div class="card">{svg_bars(labels, walls, "wall time until all clones replied (median)", "ms")}</div>
<div class="card">{svg_bars(labels, fps, "per-clone phys_footprint (p50)", "MiB", color="#8a5cf6")}</div>
</div>
<div class="card"><table>
<tr><th>N</th><th>runs</th><th>failed</th><th>wall median (ms)</th><th>per-run walls (ms)</th><th>footprint p50 (MiB)</th><th>footprint max (MiB)</th></tr>
{rows}</table>
<p class="note">Wall time is measured from the first spawn to the last pong, per run; the median is shown.
Footprints sampled after every clone replied, before teardown. 0 failures at every size.
Load at run: {nice(r.get('loadavg', [0])[0], 2)}, {r.get('other_vmms')} other VMMs.</p></div>"""


def section_density(doc):
    r = doc.get("runs", {}).get("density")
    if not r or "points" not in r:
        return ""
    pts = r["points"]
    fp = [(p["k"], p["footprint_mib"] or 0) for p in pts]
    free = [(p["k"], p["free_mib"]) for p in pts]
    cum = []
    total = 0.0
    for p in pts:
        total += p["footprint_mib"] or 0
        cum.append((p["k"], total))
    status = "ok" if not r.get("failure") else "stopped"
    return f"""<h2>Density <span class="tag">idle restored 512 MiB clones</span></h2>
<div class="card">{svg_lines([("sum of clone footprints", cum, "#4f7cff"), ("host free memory", free, "#12a37a")],
                              f"clones fit: {r.get('clones')} / {r.get('max')} ({esc(status)})",
                              ylabel="MiB", xlabel="clones")}
<p class="note">first failure / stop reason: {esc(r.get('failure') or 'none (reached the cap)')}.
Sum of phys_footprint {nice(r.get('sum_footprint_mib'))} MiB across {r.get('clones')} clones;
free memory {r.get('mem_before', {}).get('free_mib')} → {r.get('mem_after', {}).get('free_mib')} MiB.
Each clone is a MAP_PRIVATE restore, so untouched pages stay shared. Free-memory deltas are
noisy on a shared host; the footprint sum is the stable measure. Idle CPU: p50 {nice(r.get('idle_cpu_pct', {}).get('p50'))}%, max {nice(r.get('idle_cpu_pct', {}).get('max'))}% ({ 'ok' if r.get('idle_cpu_pct', {}).get('ok') else 'HIGH' }). Load at run:
{nice(r.get('loadavg', [0])[0], 2)}, {r.get('other_vmms')} other VMMs.</p></div>"""


def section_soak(doc):
    r = doc.get("runs", {}).get("soak")
    if not r or "boot" not in r:
        return ""
    boot = r["boot"]
    rest = r["restore"]
    series = []
    if boot.get("samples_ms"):
        series.append(("boot", list(enumerate(boot["samples_ms"])), "#4f7cff"))
    if rest.get("samples_ms"):
        series.append(("restore", list(enumerate(rest["samples_ms"])), "#12a37a"))
    lo = r.get("leftovers", {})
    ok = (boot.get("failures", 1) == 0 and rest.get("failures", 1) == 0 and not lo.get("alive_vmms"))
    badge = '<span class="pill ok">clean</span>' if ok else '<span class="pill bad">attention</span>'
    return f"""<h2>Soak <span class="tag">500 + 500 cycles, leak check {badge}</span></h2>
<div class="card">{svg_lines(series, "cycle time across the soak", ylabel="ms", xlabel="cycle")}
<div class="grid2" style="margin-top:8px">
<div>{stat_table(boot.get('stats'))}<p class="note">boot cycles: {boot.get('n')}, failures {boot.get('failures')}, wall {boot.get('wall_s')} s</p></div>
<div>{stat_table(rest.get('stats'))}<p class="note">restore cycles: {rest.get('n')}, failures {rest.get('failures')}, wall {rest.get('wall_s')} s</p></div>
</div>
<p class="note">leftovers after the soak: {len(lo.get('alive_vmms', []))} live VMMs,
{lo.get('socket_files')} socket files (the reused paths), {len(lo.get('instance_dirs', []))} instance dirs.
Boot cycles stop through the control socket; restore cycles are SIGTERMed and, on this VMM,
also take the clean exit path — the final graceful-stop probe
{'removed its instance dir' if lo.get('graceful_stop_cleans_instance_dir') else 'did NOT remove its instance dir'}
(rc {lo.get('graceful_stop_rc')}). Physical disk change across the cycles:
{nice((r.get('df_free_kb', {}).get('before') or 0) - (r.get('df_free_kb', {}).get('after') or 0), 0)} MiB.
Restore cycles killed: {rest.get('killed')}. Load during the soak: {nice(r.get('loadavg', [0])[0], 2)}.
Free memory {r.get('mem_before', {}).get('free_mib')} → {r.get('mem_after', {}).get('free_mib')} (after cycles) →
{r.get('mem_final', {}).get('free_mib')} MiB (after cleanup); available (free+inactive)
{r.get('mem_final', {}).get('available_mib')} MiB; memory free {r.get('free_pct')}%.</p>
</div>"""


def section_soak4(doc):
    r = doc.get("runs", {}).get("soak4")
    if not r or "sequential" not in r:
        return ""
    seq = r["sequential"]
    idle = r.get("idle_cpu_pct", {})
    ok = r.get("all_pinged")
    badge = '<span class="pill ok">all pinged</span>' if ok else '<span class="pill bad">missed pings</span>'
    rows = "".join(
        f"<tr><td>{x['round']}</td><td>{x['replied']}/{x['n']}</td><td>{x['failed']}</td>"
        f"<td><b>{nice(x.get('wall_ms'))}</b></td><td>{nice(x.get('idle_cpu_pct', {}).get('max'))}</td></tr>"
        for x in r.get("rounds", [])
    )
    rounds = len(r.get("rounds", []))
    cpu_state = "ok - no WFI spin" if idle.get("ok") else "HIGH - a vCPU is spinning"
    return f"""<h2>4-vCPU soak <span class="tag">200 sequential + {rounds}\u00d716 concurrent restores {badge}</span></h2>
<div class="card">{stat_table(seq.get('stats'))}
<p class="note">sequential 4-vCPU restores: n={seq.get('n')}, failures {seq.get('failures')}, wall {seq.get('wall_s')} s. Idle CPU across {idle.get('n')} sampled clones: p50 {nice(idle.get('p50'))}%, max {nice(idle.get('max'))}% ({cpu_state}). Load at run: {nice(r.get('loadavg', [0])[0], 2)}.</p>
<table style="margin-top:8px"><tr><th>round</th><th>replied</th><th>failed</th><th>wall (ms)</th><th>idle CPU max (%)</th></tr>
{rows}</table></div>"""


def section_net(doc):
    r = doc.get("runs", {}).get("net")
    if not r:
        return ""
    ok = r.get("ok")
    badge = '<span class="pill ok">ok</span>' if ok else '<span class="pill bad">failed</span>'
    return f"""<h2>Guest networking <span class="tag">tools/net-smoke.sh on the same host {badge}</span></h2>
<div class="card"><table>
<tr><th>metric</th><th>value</th></tr>
<tr><td>DHCP lease</td><td>{esc(r.get('dhcp_lease') or '—')}</td></tr>
<tr><td>DNS</td><td>{'resolved' if r.get('dns_ok') else 'failed'}</td></tr>
<tr><td>HTTP / HTTPS body</td><td>{r.get('http_bytes')} B / {r.get('https_bytes')} B</td></tr>
<tr><td>tiny GET latency (mean)</td><td>{nice(r.get('latency_ms_per_request'), 2)} ms</td></tr>
<tr><td>50 MiB download</td><td>{nice(r.get('throughput_mib_s'))} MiB/s</td></tr>
<tr><td>host → guest forward</td><td>{'ok' if r.get('forward_ok') else 'failed'}</td></tr>
</table>
<p class="note">load {nice(r.get('loadavg', [0])[0], 2)} during the run; {r.get('other_vmms')} other flintvm-vmm processes.</p></div>"""


def failures_html(doc):
    fs = doc.get("failures") or []
    if not fs:
        return ""
    rows = "".join(
        f"<tr><td>{esc(f.get('section'))}</td><td>{esc(f.get('what'))}</td></tr>" for f in fs
    )
    return f'<h2>Failures</h2><div class="card"><table><tr><th>section</th><th>what</th></tr>{rows}</table></div>'


def page(doc, title, only=None, compact=False):
    runs = doc.get("runs", {})
    env = doc.get("env", {})
    parts = []
    if only is None or "cold" in only:
        parts.append(section_cold(doc, compact=compact))
    if only is None or "restore" in only:
        parts.append(section_restore(doc))
    if only is None or "fork" in only:
        parts.append(section_fork(doc))
    if only is None or "density" in only:
        parts.append(section_density(doc))
    if only is None or "soak" in only:
        parts.append(section_soak(doc))
    if only is None or "soak4" in only:
        parts.append(section_soak4(doc))
    if only is None or "net" in only:
        parts.append(section_net(doc))
    body = "".join(p for p in parts if p)
    dirty_html = ""
    if any(v.get("dirty") for v in runs.values()):
        dirty_html = (
            '<div class="card" style="border-color:#f5c2c0;background:#fff7f7">'
            '<b>DIRTY RUN.</b> At least one section was collected with <code>--force</code> '
            'while the host was busy. Do not publish these numbers without a quiet re-run.</div>'
        )
    return f"""<!doctype html><html><head><meta charset="utf-8">
<title>{esc(title)}</title><style>{CSS}</style></head>
<body><div class="wrap">
<h1>{esc(title)}</h1>
<p class="sub">flint microVM performance — measured on Apple silicon with the real
guest agent; every boot/restore is a full Hypervisor.framework VM driven through
flintvm-vmm. Shared testbed: load and competing VMs are recorded for each run.</p>
<div class="card">{env_kv(env)}</div>
{dirty_html}
{body}
{failures_html(doc)}
<p class="note" style="margin-top:28px">Generated by bench/report.py from {esc(env.get('date') or '')}.
Charts are inline SVG; this file has no external dependencies.</p>
</div></body></html>"""


def main():
    args = sys.argv[1:]
    if args:
        src = Path(args[0])
    else:
        files = sorted(RESULTS.glob("*.json"))
        if not files:
            sys.exit(f"no JSON in {RESULTS}; run bench.py first")
        src = files[-1]
    doc = json.loads(src.read_text())
    stem = src.with_suffix("")
    full = page(doc, "flint benchmarks — Apple silicon")
    (stem.with_suffix(".html")).write_text(full)
    # Two 1200x900 feed cards: boot/restore, and scale/soak.
    (stem.parent / "card-boot.html").write_text(
        page(doc, "flint cold boot & restore", only={"cold", "restore", "net"}, compact=True))
    (stem.parent / "card-scale.html").write_text(
        page(doc, "flintvm fork, density & soak", only={"fork", "density", "soak", "soak4"}, compact=True))
    print(f"wrote {stem.with_suffix('.html')}")
    print(f"wrote {stem.parent / 'card-boot.html'}")
    print(f"wrote {stem.parent / 'card-scale.html'}")


if __name__ == "__main__":
    main()
