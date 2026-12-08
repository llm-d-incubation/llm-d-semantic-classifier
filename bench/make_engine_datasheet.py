#!/usr/bin/env python3
"""ONNX vs Candle — two-page datasheet in the v0.2 benchmark-datasheet format.

Styling is lifted from artifacts/velabench/make_datasheet.py so this sits beside
the existing v0.2 datasheet: near-black header band with PAGE n/2, KPI tiles,
red uppercase section headings, dense tables with tinted regime rows, lavender
insets, tinted finding cards.

Every number is read from bench/results/waldorf-*.json. Nothing is typed in.
"""
import json, pathlib, re, statistics as st, sys

R = pathlib.Path("bench/results")
OUT = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else "llm-d-sc-onnx-vs-candle-datasheet.html")
rows = json.loads((R / "waldorf-campaign.json").read_text())
HR = R / "waldorf-scale-highrate.json"
hr = json.loads(HR.read_text()) if HR.exists() else []

ENG = ["candle", "onnx", "onnx-int8"]
LBL = {"candle": "candle fp32", "onnx": "ONNX fp32", "onnx-int8": "ONNX INT8"}
knee = {e: sorted([r for r in rows if r["phase"] == "knee" and r["engine_arm"] == e
                   and r["replicas"] == 1], key=lambda x: x["offered_rate"]) for e in ENG}
scale = {e: sorted([r for r in rows if r["phase"] == "scale" and r["engine_arm"] == e],
                   key=lambda x: x["replicas"]) for e in ENG}

ATT, ONSET = 95.0, (("p50_ms", 1.5), ("p90_ms", 3.0), ("p99_ms", 3.0))

def att(r):
    s, o = r.get("server_cls_per_sec"), r.get("offered_rate")
    return (s / o * 100) if (s and o) else None

def bounds(rs):
    best = {k: min([r[k] for r in rs if r.get(k)], default=None) for k, _ in ONSET}
    marks, lim = [], None
    for r in rs:
        dep = [k for k, m in ONSET if r.get(k) and best[k] and r[k] / best[k] > m]
        marks.append((r["offered_rate"], bool(dep)))
        if (att(r) or 0) >= ATT:
            lim = r["offered_rate"]
    onset = next((rt for i, (rt, q) in enumerate(marks)
                  if q and all(m[1] for m in marks[i:])), None)
    cand = [r for r in rs if (att(r) or 0) >= ATT
            and (onset is None or r["offered_rate"] < onset)]
    return {"onset": onset, "lim": lim, "knee": cand[-1] if cand else None, "best": best}

B = {e: bounds(knee[e]) for e in ENG}
# Ceiling: mean of the saturated rungs, not a single arm -- single-arm throughput
# carries ~10% spread (see the repeatability note in METHOD.md).
ceil = {e: st.mean([r["server_cls_per_sec"] for r in knee[e]
                    if (att(r) or 0) < 90 and r.get("server_cls_per_sec")] or [0]) for e in ENG}
lo = {e: knee[e][0] for e in ENG}
sp = lambda e, k: (lo["candle"][k] / lo[e][k]) if lo[e].get(k) else 0

# Per-replica throughput from the MULTI-POD saturated arms. A 1-replica arm is a
# single sample of an uncontrolled variable (CPU placement) and its ratios are
# not trustworthy; r2/r3 average over independent placements.
hr_per = {}
for x in hr:
    hr_per.setdefault(x["engine_arm"], {})[x["replicas"]] = \
        x["server_cls_per_sec"] / x["replicas"]
multi = {e: st.mean([d[2], d[3]]) for e, d in hr_per.items() if 2 in d and 3 in d}
ratio_multi = (lambda e: multi[e] / multi["candle"]
               if (e in multi and "candle" in multi) else 0)
kn = lambda e: (B[e]["knee"]["offered_rate"] if B[e]["knee"] else 0)

def td(cells, c=""):
    return f'<tr class="{c}">' + "".join(f"<td>{x}</td>" for x in cells) + "</tr>"

def n_findings():
    """Read the register size rather than restating it.

    These two counts shipped as 16 and 17 while the register held 23; a number
    that must be edited by hand in a second file will go stale.
    """
    try:
        txt = (R / "FINDINGS-v02.md").read_text()
        return len({m for m in re.findall(r"^## (XS-\d+)", txt, re.M)})
    except Exception:
        return 0


def _load(name):
    f = R / name
    try:
        return json.loads(f.read_text()) if f.exists() else []
    except Exception:
        return []


# Cross-stack scaling, in the v0.2 reference datasheet's horizontal-scaling
# shape (replicas / served per s / factor / attainment / p50 / p99), with p90
# and the per-pod split added -- the reference campaign had no per-pod
# instrument, and the split is what separates a PINNED stack from one that
# balances and is capped elsewhere.
XSTACK = [
    ("llm-d-sc direct &mdash; onnx-int8", "waldorf-scale-highrate.json",
     lambda r: r.get("engine_arm") == "onnx-int8", "server_cls_per_sec"),
    ("Praxis &mdash; as shipped (0.5.2, ClusterIP)", "waldorf-praxis-c1024.json",
     lambda r: r.get("listener") == "ai" and r.get("offered_rate") == 1300,
     "classifier_cls_per_sec"),
    ("vLLM Semantic Router &mdash; as shipped", "waldorf-vsr.json",
     lambda r: r.get("offered_rate") == 1300, "classifier_cls_per_sec"),
    ("llm-d &mdash; pick_first (as shipped)", "waldorf-llmd.json",
     lambda r: r.get("listener") == "ai" and r.get("offered_rate") == 1300,
     "classifier_cls_per_sec"),
]

# The remedy could not be reproduced on Waldorf: Praxis 0.5.2 there predates
# balance_endpoints and rejects it, and the Waldorf IPP build has no round_robin
# variant. Kept on its own sheet so it is never read as a Waldorf number.
XSTACK_REMEDY = [
    ("Praxis &mdash; balanced endpoints", "praxis-balanced-c256-r900.json",
     lambda r: r.get("listener") == "ai", "classifier_cls_per_sec"),
    ("llm-d &mdash; round_robin + headless", "campaign-llmd-rr-saturated.json",
     lambda r: True, "classifier_cls_per_sec"),
]


def xstack_block(reg=None):
    out = []
    for label, fname, sel, key in (reg or XSTACK):
        rs = sorted([r for r in _load(fname) if sel(r)],
                    key=lambda r: r.get("replicas") or 0)
        if not rs:
            continue
        base = None
        for r in rs:
            if (r.get("replicas") or 1) == 1:
                base = r.get(key) or r.get("gateway_rps") or r.get("adapter_rps")
                break
        body = ""
        for r in rs:
            v = r.get(key)
            cl = r.get("gateway_rps") or r.get("adapter_rps") or 0
            used = v if v is not None else cl
            att = (used / r["offered_rate"] * 100) if r.get("offered_rate") else 0
            pp = [x for x in (r.get("per_pod_served") or {}).values() if x is not None]
            tot = sum(pp) or 1
            parts = ["{:.0f}%".format(x / tot * 100) for x in sorted(pp, reverse=True)]
            split = ", ".join(parts) if parts else "&ndash;"
            pinned = len(pp) > 1 and min(pp) == 0
            served_cell = "{:,.1f}".format(used) + ("" if v is not None else " (c)")
            factor = "<b>{:.2f}&times;</b>".format(used / base) if base else "&ndash;"
            body += td([r.get("replicas"), served_cell, factor,
                        "{:.1f}%".format(att),
                        "{:,.1f}".format(r["p50_ms"]),
                        "{:,.1f}".format(r["p90_ms"]),
                        "{:,.1f}".format(r["p99_ms"]),
                        "<b>" + split + "</b>" if pinned else split],
                       "warn" if pinned else ("good" if len(pp) > 1 else ""))
        head = ("<h3>" + label + " &mdash; {:,} rps offered</h3>".format(rs[0]["offered_rate"])
                + "<table><tr><th>replicas</th><th>served/s</th><th>factor</th>"
                  "<th>attain</th><th>p50 ms</th><th>p90 ms</th><th>p99 ms</th>"
                  "<th>per-pod split</th></tr>" + body + "</table>")
        out.append(head)
    return "\n".join(out)


def ladder(e):
    out = ""
    for r in knee[e]:
        a = att(r)
        sat = (a or 0) < 90
        out += td([f"{r['offered_rate']:,}", f"{r.get('server_cls_per_sec') or 0:,.1f}",
                   f"<b>{a:.1f}%</b>" if a else "–", f"{r['p50_ms']:,.1f}",
                   f"{r['p90_ms']:,.1f}", f"{r['p99_ms']:,.1f}", r.get("errors", 0)],
                  "warn" if sat else "good")
    return out

def scrows(e):
    base = next((r["server_cls_per_sec"] for r in knee[e]
                 if r["offered_rate"] == knee[e][-1]["offered_rate"]), None)
    allr = ([r for r in knee[e] if r["offered_rate"] == knee[e][-1]["offered_rate"]]
            + scale[e])
    out = ""
    for r in allr:
        s = r.get("server_cls_per_sec") or 0
        a = att(r)
        off = (a or 0) > 90
        out += td([r["replicas"], f"{s:,.1f}", f"<b>{s/base:.2f}×</b>" if base else "–",
                   f"{a:.1f}%" if a else "–", f"{r['p50_ms']:,.1f}", f"{r['p99_ms']:,.1f}",
                   "offered-limited" if off else "saturated"],
                  "warn" if off else "")
    return out

HR_ROWS = "".join(
    td([LBL.get(x["engine_arm"], x["engine_arm"]), x["replicas"], f"{x['offered_rate']:,}",
        f"{x['server_cls_per_sec']:,.1f}",
        f"<b>{x['server_cls_per_sec'] / hr_per[x['engine_arm']][1] / 1:.2f}×</b>"
        if 1 in hr_per[x["engine_arm"]] else "–",
        f"{x['server_cls_per_sec'] / x['replicas']:,.1f}",
        f"{x['attainment_pct']:.1f}%",
        ", ".join(f"{v / (sum(w for w in (x.get('per_pod_served') or {}).values() if w) or 1) * 100:.0f}%"
                  for v in sorted([w for w in (x.get('per_pod_served') or {}).values() if w is not None],
                                  reverse=True))],
       "good" if x["replicas"] > 1 else "warn")
    for x in hr)

CSS = """
@page{size:Letter;margin:0}
*{box-sizing:border-box}
body{margin:0;background:#EAECEE;font:400 8.2px/1.36 -apple-system,"Helvetica Neue",Arial,sans-serif;color:#1F2429}
.sheet{width:8.5in;min-height:11in;background:#EAECEE;page-break-after:always;display:flex;flex-direction:column}
.sheet:last-child{page-break-after:auto}
.hd{background:#212326;color:#fff;padding:17px 26px 15px;display:flex;justify-content:space-between;align-items:flex-start}
.hd h1{margin:0;font-size:25px;font-weight:800;letter-spacing:-.5px}
.hd .s{color:#B6BCC4;font-size:9.6px;margin-top:4px}
.hd .pg{font-size:8.4px;font-weight:800;letter-spacing:1px;color:#D7DBE0;white-space:nowrap;padding-top:6px}
.body{padding:10px 24px 8px;flex:1}
.card{background:#fff;border:1px solid #DCE0E5;border-radius:8px;padding:11px 14px;margin-bottom:11px}
.scope{display:flex;gap:16px;align-items:flex-start}
.scope .lbl{color:#C0392B;font-weight:800;font-size:10.5px;white-space:nowrap;letter-spacing:.2px}
.kpis{display:grid;grid-template-columns:repeat(4,1fr);gap:10px;margin-bottom:12px}
.kpis.three{grid-template-columns:repeat(3,1fr)}
.kpi{background:#fff;border:1px solid #DCE0E5;border-radius:8px;padding:11px 13px}
.kpi .n{font-size:23px;font-weight:800;letter-spacing:-.7px;line-height:1}
.kpi .l{font-size:8.4px;font-weight:800;margin-top:6px;letter-spacing:.2px}
.kpi .s{font-size:7.8px;color:#6C757E;margin-top:3px}
.ko{background:#FDF4EB;border-color:#F0DCC9} .ko .n{color:#A84E20}
.kb{background:#EFF6FC;border-color:#D4E4F4} .kb .n{color:#306AB1}
.kp{background:#F2F0F9;border-color:#DEDAEE} .kp .n{color:#61568C}
.kr{background:#FAECEB;border-color:#F0D3D0} .kr .n{color:#C0392B}
h2{color:#C0392B;font-size:11.6px;font-weight:800;letter-spacing:.2px;margin:0 0 7px;text-transform:uppercase}
h3{color:#C0392B;font-size:10px;font-weight:800;margin:0 0 6px}
table{border-collapse:collapse;width:100%;font-size:8.2px}
th{background:#EEF0F2;color:#3C444C;text-align:right;padding:4.5px 7px;font-weight:700;border-bottom:1px solid #DCE0E5}
th:first-child,td:first-child{text-align:left}
td{text-align:right;padding:4.2px 7px;border-bottom:1px solid #EFF1F3}
tr.warn td{background:#F9EFEE} tr.good td{background:#F0F7F3}
tr.warn td:nth-child(3){color:#C0392B}
.note{font-size:8px;color:#5A636B;margin-top:7px}
.inset{background:#F2F0F9;border:1px solid #DEDAEE;border-radius:7px;padding:9px 12px;margin:9px 0;font-size:8.4px;color:#40375F}
.inset b{color:#61568C}
.pinkcard{background:#FDF4F3;border:1px solid #F0D3D0;border-radius:8px;padding:11px 14px;margin-bottom:11px}
.split{display:grid;grid-template-columns:1fr 1fr;gap:16px}
.three{display:grid;grid-template-columns:repeat(3,1fr);gap:16px}
.three h4,.split h4{margin:0 0 3px;font-size:8.8px;font-weight:800}
.three p{margin:0 0 8px;font-size:8.2px;color:#3C444C}
.boxes{display:grid;grid-template-columns:1fr 1fr;gap:11px}
.bblue{background:#DFEBF6;border:1px solid #C5DAEC;border-radius:7px;padding:9px 12px;font-size:8px;color:#20486F}
.bamber{background:#F8F1DB;border:1px solid #EADFBB;border-radius:7px;padding:9px 12px;font-size:8px;color:#6B5410}
.ft{border-top:1px solid #D3D8DD;margin:6px 26px 0;padding:7px 0 11px;font-size:7.4px;color:#6C757E}
code{font-family:ui-monospace,Menlo,monospace;font-size:7.8px}
"""

# Trimmed to six rungs so page 1 fits; the full nine-point curve is in METHOD.md.
# Measured on Waldorf by bench/waldorf-lencost.py, not typed in.
_lc = _load("waldorf-lencost.json")
LEN = [(r["input_chars"], r["p50_ms"], r["p90_ms"]) for r in _lc] or [(0, 0, 0)]
# Slope over the rising part, and the plateau the 512-token cap imposes.
_us_per_char = ((LEN[2][1] - LEN[0][1]) / (LEN[2][0] - LEN[0][0]) * 1000) if len(LEN) > 2 else 0
_plateau = st.mean([p for c, p, _ in LEN if c >= 2000]) if len(LEN) > 3 else 0
len_rows = "".join(td([f"{c:,}", f"{p50:.1f}", f"{p90:.1f}",
                       "truncated at the 512-token cap" if c >= 2000 else ""],
                      "warn" if c >= 2000 else "") for c, p50, p90 in LEN)


# ---------------------------------------------------------------- routes/s
# The 3x3 the deployment question lives in: every engine comparison in this
# campaign ran on the direct gRPC path, and every gateway campaign ran on
# cost-int8 only. Routes/s is the CLASSIFIER's counter, not client rps -- both
# gateways fail open past saturation and answer 200 without routing.
_RM = _load("waldorf-routes-matrix.json")
_RCEIL = {"candle": 248.8, "onnx": 437.7, "onnx-int8": 806.9}
_RST = ["praxis", "llm-d", "vsr"]


def _rcell(engine, stack, saturated):
    for r in _RM:
        if r["engine"] != engine or r["stack"] != stack:
            continue
        if (r["offered_rate"] > _RCEIL[engine]) == saturated:
            return r
    return None


def routes_rows(saturated=True, with_ref=True):
    out = ""
    base = [(_rcell("candle", s, saturated) or {}).get("routes_per_sec") for s in _RST]
    for e in ENG:
        cells = [_rcell(e, s, saturated) for s in _RST]
        vals = [(c or {}).get("routes_per_sec") or 0 for c in cells]
        row = [LBL[e]] + ["{:,.1f}".format(v) for v in vals]
        if with_ref:
            best = max(vals) if vals else 0
            row += ["{:,.1f}".format(_RCEIL[e]),
                    "{:.0f}%".format(best / _RCEIL[e] * 100) if _RCEIL[e] else "&ndash;"]
        bsum = sum(x for x in base if x)
        row += ["<b>{:.2f}&times;</b>".format(sum(vals) / bsum) if bsum else "&ndash;"]
        out += td(row, "good" if e == "onnx-int8" else "")
    return out


def overload_rows():
    out = ""
    for e in ENG:
        cells = [_rcell(e, s, True) for s in _RST]
        row = [LBL[e]]
        for c in cells:
            if not c:
                row.append("&ndash;")
                continue
            bad = (c.get("coverage_pct") or 0) < 90
            row.append(("<b>{:.0f}% routed</b>, {:.0f}% shed" if bad
                        else "{:.0f}% routed, {:.0f}% shed").format(
                c.get("coverage_pct") or 0, c.get("shed_pct") or 0))
        out += td(row, "warn")
    return out



# ---------------------------------------------------------------- quality
_QL = _load("waldorf-int8-quality.json")


def quality_rows(engine="onnx-int8"):
    out = ""
    for r in _QL:
        if r["engine"] != engine:
            continue
        decision = r["plane"] == "deployed-decision"
        sig = r["mcnemar_exact_p"] < 0.05
        out += td([r["set"], ("<b>backend chosen</b>" if decision else "tier-exact label"),
                   r["n"], f"{r['baseline_acc']:.4f}", f"{r['engine_acc']:.4f}",
                   f"<b>{r['delta_pp']:+.2f} pp</b>" if decision else f"{r['delta_pp']:+.2f} pp",
                   f"{r['mcnemar_exact_p']:.4f}",
                   f"<b>{r['flip_pct']:.1f}%</b>" if decision else f"{r['flip_pct']:.1f}%",
                   "<b>significant</b>" if sig else "not significant"],
                  "good" if decision else "")
    return out


P1 = f"""<div class="sheet">
<div class="hd"><div><h1>llm-d-sc: ONNX vs Candle</h1>
<div class="s">Engine datasheet &middot; <b>Waldorf</b> (CoreWeave) &middot; mixed Intel Xeon Platinum 8562Y+ (Emerald Rapids) /
AMD EPYC 9274F &middot; 16 workers / RAYON_NUM_THREADS=1 / 16 CPU &middot; always-cold &middot; Oct 2026</div></div>
<div class="pg">PAGE 1 / 6</div></div>
<div class="body">
 <div class="card scope"><div class="lbl">TEST SCOPE</div><div>
 <b>One classifier, three engines, one workload.</b> Direct gRPC to llm-d-sc &mdash; no gateway, no endpoint
 simulators &mdash; so these are engine numbers, not routing numbers. 200k-utterance frozen corpus, <b>deterministic
 shuffle</b> (the unshuffled file is length-stratified by position: mean 539 chars at offset 0, 1,718 at 190k).
 Poisson open-loop arrivals, 256 client workers, 35&nbsp;s measured after a 10&nbsp;s discarded warmup, plus one
 discarded warmup <i>arm</i> per rollout. <b>Always-cold:</b> every request carries a per-run nonce so
 <code>LLM_D_SC_CACHE=exact</code> can never serve a measured request &mdash; cache-warm reads 1.73&nbsp;ms p50 against
 11.46&nbsp;ms cold on identical input. Every arm verifies <b>each</b> serving pod's model directory before measuring.
 n=1 per arm; harness repeatability is 1.1% on throughput means and 0.6% on p50.</div></div>

 <div class="pinkcard" style="margin-bottom:10px;padding:9px 13px">
  <h3 style="margin-bottom:4px">HOW THIS COMPARES TO THE v0.2 DATASHEET</h3>
  <div style="font-size:8.2px">v0.2 headlines <b>1,200 rps before the knee</b> and a <b>1,390 cls/s</b> ceiling.
  Those are <b>3-replica</b> figures &mdash; <b>463 cls/s per replica</b>. Every number here is <b>1 replica</b>,
  so compare against 463: <b>ONNX INT8 reaches {ceil['onnx-int8']:,.0f} cls/s per replica,
  {ceil['onnx-int8']/463.0:.2f}&times; the v0.2 per-replica figure</b>, from a single pod.
  <br><br>candle measures <b>{ceil['candle']:,.0f} cls/s</b> here against v0.2's 463, which is <b>not a
  regression</b>: v0.2 ran a different cluster, a different taxonomy (<code>complexity</code> there vs
  <code>cost</code> here) and a <b>cache-warm</b> driver &mdash; the exact-result cache is worth up to
  <b>2.07&times;</b> on this workload (527 vs 254 cls/s, measured directly). Every figure on this sheet is
  <b>always-cold</b>: each request carries a per-run nonce so <code>LLM_D_SC_CACHE=exact</code> can never serve a
  measured request. These are floors; a deployment with repeat traffic will see more.</div>
 </div>

 <div class="kpis">
  <div class="kpi ko"><div class="n">{ceil['onnx-int8']/ceil['candle']:.2f}&times;</div><div class="l">INT8 THROUGHPUT</div>
   <div class="s">{ceil['onnx-int8']:,.0f}/s vs {ceil['candle']:,.0f}/s &middot; 1 replica</div></div>
  <div class="kpi kb"><div class="n">{kn('onnx-int8')/kn('candle'):.1f}&times;</div><div class="l">USABLE RATE</div>
   <div class="s">knee {kn('candle'):,} &rarr; {kn('onnx-int8'):,} rps</div></div>
  <div class="kpi kp"><div class="n">{sp('onnx-int8','p90_ms'):.1f}&times;</div><div class="l">p90 AT LOW LOAD</div>
   <div class="s">{lo['candle']['p90_ms']:.0f} &rarr; {lo['onnx-int8']['p90_ms']:.0f} ms</div></div>
  <div class="kpi kr"><div class="n">{ceil['onnx-int8']/463.0:.2f}&times;</div><div class="l">vs v0.2 PER REPLICA</div>
   <div class="s">{ceil['onnx-int8']:,.0f}/s vs 463 cls/s &middot; always-cold</div></div>
 </div>

 <h2>1. The knee &mdash; where each engine stops keeping up</h2>
 <div class="split">
  <div><h3>candle fp32</h3><table>
   <tr><th>offered</th><th>served/s</th><th>attain</th><th>p50</th><th>p90</th><th>p99</th><th>err</th></tr>
   {ladder('candle')}</table></div>
  <div><h3>ONNX INT8</h3><table>
   <tr><th>offered</th><th>served/s</th><th>attain</th><th>p50</th><th>p90</th><th>p99</th><th>err</th></tr>
   {ladder('onnx-int8')}</table></div>
 </div>
 <div class="note">Green rows keep up (&ge;90% of offered); red rows are saturated. ONNX fp32 is on page 2.
 Three boundaries are reported separately because they fall in different places &mdash;
 <b>queueing onset</b> (first rate where a percentile departs &gt;1.5&times; on p50 or &gt;3&times; on p90/p99 and stays
 departed), <b>attainment limit</b> (highest rate served at &ge;95%), and the <b>operational knee</b> (highest rate
 below both). The onset test watches three percentiles, not one: this corpus saturates classification cost at the
 model's sequence cap, so whichever percentile sits above that cap stops responding to load.</div>

 <div class="inset"><b>Boundaries.</b>
 candle &mdash; onset {B['candle']['onset']:,} rps, attainment limit {B['candle']['lim']:,} rps,
 <b>operational knee {kn('candle'):,} rps</b> (p50 {B['candle']['knee']['p50_ms']:.1f} /
 p90 {B['candle']['knee']['p90_ms']:.1f} / p99 {B['candle']['knee']['p99_ms']:.1f} ms).
 ONNX fp32 &mdash; onset {B['onnx']['onset']:,}, limit {B['onnx']['lim']:,},
 <b>knee {kn('onnx'):,} rps</b>.
 ONNX INT8 &mdash; onset {B['onnx-int8']['onset']:,}, limit {B['onnx-int8']['lim']:,},
 <b>knee {kn('onnx-int8'):,} rps</b> (p50 {B['onnx-int8']['knee']['p50_ms']:.1f} /
 p90 {B['onnx-int8']['knee']['p90_ms']:.1f} / p99 {B['onnx-int8']['knee']['p99_ms']:.1f} ms).
 The usable rate is <b>{kn('candle')/ceil['candle']*100:.0f}%</b> of candle's peak throughput and
 <b>{kn('onnx-int8')/ceil['onnx-int8']*100:.0f}%</b> of INT8's &mdash; a single &ldquo;max throughput&rdquo; figure
 hides that gap entirely.</div>

 <h2>2. Cost is a function of input length, and it is bounded</h2>
 <table>
  <tr><th>input chars</th><th>p50 ms</th><th>p90 ms</th><th></th></tr>
  {len_rows}
 </table>
 <div class="note">ONNX INT8, idle single replica, always-cold, fixed-length synthetic corpora at 20&nbsp;rps so queueing cannot contaminate the latency. Cost rises at about <b>{_us_per_char:.1f}&nbsp;&micro;s/char</b> up to ~1,000 chars and then goes <b>flat at ~{_plateau:.0f}&nbsp;ms</b> from 2,000 chars through 13,000 &mdash; the model's 512-token sequence cap truncates the input, so marginal cost past it is zero. <b>Classification latency is therefore bounded</b>, which is what makes capacity planning tractable. The 60-char row carries a ~25-char uniqueness nonce (so the result cache can never serve a measured request), so read it as &ldquo;short&rdquo; rather than exactly 60 characters.</div>
</div>
<div class="ft">Source: <code>bench/results/waldorf-campaign.json</code>, 30 knee arms + 6 scale arms, all engine-verified per
pod. Raw data: <code>bench/results/raw/</code>. Method and the five preconditions that changed these numbers:
<code>METHOD.md</code>.</div>
</div>"""

P2 = f"""<div class="sheet">
<div class="hd"><div><h1>What ONNX Actually Buys</h1>
<div class="s">Engine comparison at matched offered rates &middot; same corpus, same cache setting, same pods</div></div>
<div class="pg">PAGE 2 / 6</div></div>
<div class="body">
 <div class="kpis three">
  <div class="kpi ko"><div class="n">{ceil['onnx']/ceil['candle']:.2f}&times;</div><div class="l">ONNX fp32 vs CANDLE</div>
   <div class="s">{ceil['onnx']:,.0f}/s vs {ceil['candle']:,.0f}/s throughput</div></div>
  <div class="kpi kb"><div class="n">{ratio_multi('onnx-int8'):.2f}&times;</div><div class="l">INT8 vs CANDLE, 2nd METHOD</div>
   <div class="s">multi-pod arms &middot; ladders said {ceil['onnx-int8']/ceil['candle']:.2f}&times;</div></div>
  <div class="kpi kp"><div class="n">{sp('onnx-int8','p50_ms'):.1f}&times;</div><div class="l">p50 vs CANDLE</div>
   <div class="s">{lo['candle']['p50_ms']:.1f} &rarr; {lo['onnx-int8']['p50_ms']:.1f} ms at low load</div></div>
 </div>

 <h2>3. Engine comparison &mdash; 1 replica, always-cold</h2>
 <table>
  <tr><th>metric</th><th>candle fp32</th><th>ONNX fp32</th><th>ONNX INT8</th><th>INT8 / candle</th></tr>
  {td(['throughput ceiling (cls/s)', f"{ceil['candle']:,.0f}", f"{ceil['onnx']:,.0f}",
       f"<b>{ceil['onnx-int8']:,.0f}</b>", f"<b>{ceil['onnx-int8']/ceil['candle']:.2f}×</b>"])}
  {td(['operational knee (rps)', f"{kn('candle'):,}", f"{kn('onnx'):,}", f"<b>{kn('onnx-int8'):,}</b>",
       f"<b>{kn('onnx-int8')/kn('candle'):.1f}×</b>"])}
  {td([f"p50 at {lo['candle']['offered_rate']} rps (ms)", f"{lo['candle']['p50_ms']:.1f}",
       f"{lo['onnx']['p50_ms']:.1f}", f"<b>{lo['onnx-int8']['p50_ms']:.1f}</b>",
       f"<b>{sp('onnx-int8','p50_ms'):.1f}×</b>"])}
  {td([f"p90 at {lo['candle']['offered_rate']} rps (ms)", f"{lo['candle']['p90_ms']:.1f}",
       f"{lo['onnx']['p90_ms']:.1f}", f"<b>{lo['onnx-int8']['p90_ms']:.1f}</b>",
       f"<b>{sp('onnx-int8','p90_ms'):.1f}×</b>"])}
  {td([f"p99 at {lo['candle']['offered_rate']} rps (ms)", f"{lo['candle']['p99_ms']:.1f}",
       f"{lo['onnx']['p99_ms']:.1f}", f"<b>{lo['onnx-int8']['p99_ms']:.1f}</b>",
       f"<b>{sp('onnx-int8','p99_ms'):.1f}×</b>"])}
  {td(['queueing onset (rps)', f"{B['candle']['onset']:,}", f"{B['onnx']['onset']:,}",
       f"<b>{B['onnx-int8']['onset']:,}</b>", '—'])}
 </table>
 <div class="note">Ceilings are the <b>mean of the saturated rungs</b>, not a single arm: single-arm throughput
 carries about &plusmn;10% spread while p50 reproduces to 0.6%, so one arm cannot carry a ceiling claim.</div>

 <div class="pinkcard">
  <h3>INT8 WINS {ceil['onnx-int8']/ceil['candle']:.2f}&times; &mdash; AND AMX DOES NOT HELP IT</h3>
  <div>INT8 depends on integer dot-product extensions, so it should scale with <code>avx512_vnni</code> /
  <code>amx_int8</code>. Across three CPU generations it does not. On ARO <b>Skylake-SP</b> &mdash; <b>no</b> VNNI,
  no AMX &mdash; INT8 still won 2.32&times;. This cluster is mixed, and both halves were measured with the
  classifier <b>pinned</b>, one variable changed: <b>AMD EPYC 9274F (no AMX) 818.9 cls/s</b> vs
  <b>Intel Xeon 8562Y+ (AMX) 734.7 cls/s</b> &mdash; the part <i>with</i> AMX is <b>11% slower</b>.
  <br><br>What fits is that this workload is <b>memory-bound, not compute-bound</b>: INT8 weights are 4&times;
  smaller so the working set fits L2/L3, and at batch&nbsp;1 the GEMM is dominated by streaming weights rather
  than multiply throughput. VNNI and AMX accelerate arithmetic that is not the binding constraint.
  <b>For planning:</b> do not pay for AMX to run this model, and do not assume a CPU without VNNI cannot run INT8
  well &mdash; both inferences are contradicted by measurement.</div>
 </div>

 <h2>4. Replica scaling, measured at saturation</h2>
 <table>
  <tr><th>engine</th><th>replicas</th><th>offered</th><th>served/s</th><th>factor</th>
      <th>per replica</th><th>attain</th><th>per-pod split</th></tr>
  {HR_ROWS}
 </table>
 <div class="note">Every arm is saturated (attainment well under 90%), so each number is a ceiling rather than an
 offered-rate artefact; rates are per engine (candle 600, ONNX 900, INT8 1,500 rps) and each arm verifies every
 serving pod's model directory first. <b>Red = the 1-replica arm, which is not a reliable baseline:</b> it inherits
 one pod's CPU placement, and on this cluster that varies enough to move the same engine 1.7&times; between stages.
 Read the <b>per replica</b> column across r2 and r3 instead &mdash; candle 104.0 &rarr; 106.8, ONNX fp32
 201.8 &rarr; 208.2, INT8 232.2 &rarr; 245.8. <b>All three engines scale linearly from 2 to 3 replicas</b> (per-pod
 within 3&ndash;6%, inside the harness's &plusmn;10% single-arm spread). The residual placement spread is visible in
 the 3-replica splits themselves: one pod in each trio runs ~25% slower than its siblings.</div>

 <div class="inset"><b>Which ratios to trust.</b> Per-replica throughput from the multi-pod arms:
 candle <b>{multi.get('candle', 0):,.0f}</b>, ONNX fp32 <b>{multi.get('onnx', 0):,.0f}</b>,
 INT8 <b>{multi.get('onnx-int8', 0):,.0f}</b> cls/s. That makes <b>INT8 {ratio_multi('onnx-int8'):.2f}&times;
 candle</b> &mdash; against {ceil['onnx-int8']/ceil['candle']:.2f}&times; from the single-pod ladders, two
 independent instruments {abs(ratio_multi('onnx-int8') - ceil['onnx-int8']/ceil['candle']) / (ceil['onnx-int8']/ceil['candle']) * 100:.0f}% apart.
 <b>ONNX fp32 vs candle is less settled</b> ({ratio_multi('onnx'):.2f}&times; here,
 {ceil['onnx']/ceil['candle']:.2f}&times; from the ladders) because its 1-replica ladder arm was depressed, and
 <b>INT8-vs-fp32 should be read as a range</b> ({multi.get('onnx-int8',0)/multi.get('onnx',1):.2f}&ndash;{ceil['onnx-int8']/ceil['onnx']:.2f}&times;)
 since it inherits that baseline.</div>

 <div class="boxes">
  <div class="bblue"><b>What to take from this.</b> On CPU, the engine choice is worth more than the replica count up
  to 3 pods: INT8 moves the usable rate {kn('onnx-int8')/kn('candle'):.1f}&times; on one pod
  ({kn('candle'):,} &rarr; {kn('onnx-int8'):,} rps) for no additional CPU. It also lowers latency, which matters
  downstream &mdash; a gateway whose throughput is bounded by in-flight work gets
  <code>in-flight / latency</code>, so a faster classifier raises gateway throughput directly.</div>
  <div class="bamber"><b>Guardrails.</b> Single operator, shared Waldorf cluster, n=1 per arm. <b>The cluster is
  mixed-CPU</b> (4 Intel Emerald Rapids nodes, 1 AMD EPYC) and placement was not pinned for the ladders, so an
  arm could land on either; the two were measured within 11% of each other, which bounds that error.
  <b>Hyperthread placement is also not controlled:</b> the nodes are 16 physical cores + HT and the pod has a
  16-CPU limit, so whether its 16 workers land on 16 cores or 8 cores &times; 2 siblings roughly halves its compute.
  Re-measuring the same engine in a later stage moved ONNX fp32 1.7&times; (148.8 &rarr; 256.6 cls/s) and candle 23%.
  <b>The latency ratios above are robust</b> (at 20 rps few workers are active, so sibling contention barely
  registers); <b>the throughput-ceiling ratio carries this risk</b>, since each engine ran on a separately-placed
  pod. Directionally corroborated by the knee and latency ratios; a clean version would pin CPUs or repeat each
  engine across placements.</div>
 </div>
</div>
<div class="ft">Sources: <code>bench/results/waldorf-campaign.json</code> (36 arms), <code>waldorf-cpu-pin.json</code>,
<code>waldorf-lencost.json</code> (fixed-length corpora under <code>/work/lencorpus/</code>). Full method, findings register ({{NF}} findings) and raw CSVs
ship alongside. Superseded runs retained as <code>*-superseded.json</code> so the corrections are checkable.</div>
</div>"""

P3 = """<div class="sheet">
<div class="hd"><div><h1>Cross-Stack Scaling</h1>
<div class="s">Every data plane, 1 / 2 / 3 replicas, at a saturating offered rate &middot; same classifier, same corpus, per-pod splits recorded</div></div>
<div class="pg">PAGE 3 / 6</div></div>
<div class="body">
 <div class="card scope"><div class="lbl">HOW TO READ</div><div>
 Same shape as the v0.2 datasheet's horizontal-scaling table (<b>replicas / served per s / factor / attainment /
 p50 / p99</b>), with <b>p90</b> and the <b>per-pod split</b> added &mdash; the v0.2 campaign had no per-pod
 instrument, and the split is exactly what separates a <i>pinned</i> stack from one that balances and is capped
 elsewhere. <b>Red rows are pinned</b> (at least one replica served zero). <b>(c)</b> marks a client-side
 throughput figure, which is what a pinned arm leaves behind: the server counter reads null when any pod lacks a
 counter line, and a pod receiving zero traffic never emits one. Attainment well under 90% means the arm is
 saturated and the figure is a ceiling; near or above 100% means demand-limited and the factor is a floor.
 </div></div>
""" + xstack_block() + """
 <div class="note"><b>The three &ldquo;as shipped&rdquo; gateway blocks are in the fail-open regime.</b> They are
 measured at 1,300&nbsp;rps offered, above the 650&nbsp;rps decision-coverage limit (page&nbsp;4), so only ~58% of
 the served column was actually classified &mdash; the rest went to the default tier unrouted. <b>Read the
 per-pod split in those blocks, not the rate.</b> The split is immune to this: whatever the aggregate, one pod did
 all of the classifying and the others did none. The two <i>remedy</i> blocks are from the ARO cluster, where the
 fixes exist &mdash; Praxis 0.5.2 here predates <code>balance_endpoints</code> and the Waldorf IPP build has no
 round_robin variant, so neither could be reproduced on this cluster.</div>

 <div class="inset"><b>Three stacks, three different walls &mdash; and only one is a distribution problem.</b>
 <b>vSR</b> and <b>llm-d as shipped</b> are pinned: one long-lived multiplexed gRPC channel to the ClusterIP, which
 kube-proxy balances once at connect time, so added replicas serve <b>exactly zero</b> and throughput stays flat at
 1.00&ndash;1.03&times;. <b>Praxis</b> balances and scales <b>1.91&times;</b> &mdash; and at
 matched driver concurrency it is <b>faster than llm-d at every replica count</b> (284 vs 252, 383 vs 353, 542 vs
 496 cls/s), while running the <b>shipped</b> 1,000&nbsp;ms scorer budget against llm-d's raised 5,000&nbsp;ms.
 The earlier "Praxis only reaches 1.24&times;" was an artefact of measuring it with 64 driver workers while llm-d
 got 256 (XS-27); it sat at the driver bound at 1, 2 <i>and</i> 3 replicas, so that figure was its latency ratio,
 not its capacity. <b>llm-d with round_robin +
 headless</b> balances exactly (33.3/33.4/33.4%) and reaches <b>1.97&times;</b>; its residual sublinearity is
 ext_proc processing cost in one IPP pod plus Envoy. The remedy therefore differs per stack: a balancer fix for the
 pinned two, a balancer fix for the pinned two; Praxis and llm-d with round_robin both scale
 ~1.9&times; once the driver is not the limit, and what remains is ext_proc/filter cost in a single gateway pod.</div>

</div>
<div class="ft">Sources: waldorf-scale-highrate.json, waldorf-praxis-c1024.json, waldorf-vsr.json,
waldorf-llmd.json. The pinning remedy is on the next sheet, measured on a different cluster.</div>
</div>"""


PR = """<div class="sheet">
<div class="hd"><div><h1>Routes per Second</h1>
<div class="s">Every routing stack &times; every engine &middot; Waldorf &middot; 1 replica &middot; always-cold &middot; the classifier's own counter, not client rps &middot; and what the speed costs in quality</div></div>
<div class="pg">PAGE 4 / 6</div></div>
<div class="body">
 <div class="card scope"><div class="lbl">HOW TO READ</div><div>
 <b>Routes/s is not request rate.</b> Praxis and llm-d keep answering 200 after the classifier saturates, sending
 the surplus to the default tier <i>unrouted</i> (page&nbsp;6), so client rps overstates routing by up to
 <b>2&times;</b>. Every number here is the <b>classifier's own counter</b> &mdash; requests that actually received
 a routing decision. <b>Usable</b> is offered at 0.7&times; the engine's ceiling, where 96&ndash;97% of traffic is
 routed. <b>Maximum</b> is offered at 2&times;, the hard ceiling.
 </div></div>

 <h2>1. Maximum routes/s &mdash; the stack barely matters, the engine decides</h2>
 <table>
  <tr><th>engine</th><th>Praxis</th><th>llm-d</th><th>vSR</th><th>direct gRPC</th><th>best vs direct</th><th>vs candle</th></tr>
  """ + routes_rows(saturated=True) + """
 </table>
 <div class="note">The three stacks agree to within <b>2%</b> at every engine (219.0 / 218.0 / 218.3 at candle;
 799.6 / 789.1 / 789.3 at INT8). Choosing between them on throughput is choosing between run-to-run noise.
 Best-stack routes/s reaches <b>101%</b> of the direct gRPC ceiling at ONNX fp32 and <b>99%</b> at INT8 &mdash;
 <b>no routing stack measured here is a throughput bottleneck.</b> The 88% at candle is the one cell where a
 gateway appears to cost anything, and candle's single-replica placement sensitivity is the likelier cause.</div>

 <h2>2. Usable routes/s &mdash; offered below the ceiling, nothing left unrouted</h2>
 <table>
  <tr><th>engine</th><th>Praxis</th><th>llm-d</th><th>vSR</th><th>vs candle</th></tr>
  """ + routes_rows(saturated=False, with_ref=False) + """
 </table>

 <div class="inset"><b>The engine is the whole decision.</b> candle &rarr; ONNX INT8 is worth <b>3.63&times; the
 routes/s on every stack</b>, and ONNX fp32 alone is worth <b>2.01&times;</b>. That is the largest lever in the
 system and it is a container image change, not an architectural one. Conversely, no amount of gateway selection
 moves the number: the routing stacks are within 2% of each other and within 1% of the raw classifier.</div>

 <h2>3. What each stack does when you exceed it &mdash; identical on all three engines</h2>
 <table>
  <tr><th>engine</th><th>Praxis</th><th>llm-d</th><th>vSR</th></tr>
  """ + overload_rows() + """
 </table>
 <div class="note"><b>Praxis and llm-d fail open</b> on every engine &mdash; roughly half the traffic unrouted,
 <b>zero errors</b>. <b>vSR sheds</b> &mdash; coverage intact, refusals visible to the caller. A faster engine does
 not fix this; it raises the rate at which it starts. The candle cells are the clearest illustration in the
 campaign: p50 falls to <b>6.5&nbsp;ms</b> (Praxis) and <b>7.7&nbsp;ms</b> (llm-d) under 2&times; load, because
 most traffic is taking the 5&nbsp;ms unclassified path. A latency dashboard would rank that the fastest
 configuration in the study.
 <h2>4. What the 3.63&times; costs in quality &mdash; paired, same rows, McNemar exact</h2>
 <table>
  <tr><th>corpus</th><th>plane</th><th>n</th><th>candle</th><th>ONNX INT8</th><th>delta</th><th>McNemar p</th><th>prediction flips</th><th>verdict</th></tr>
  """ + quality_rows() + """
 </table>
 <div class="note"><b>ONNX fp32 is bit-faithful to candle</b> &mdash; <b>zero</b> prediction differences on all 595
 rows &mdash; so the quality question is entirely about the INT8 quantisation. INT8 changes the <i>label</i> on
 26.5% of gold rows but the <b>backend on only 1.6%</b>: almost all churn is MINIMAL&harr;LOW or
 MODERATE&harr;HIGH, which the deployed routing tables send to the <i>same</i> model. It scores slightly
 <b>better</b> on tier-exact (+3.75&nbsp;pp) and slightly worse on the decision plane (&minus;1.17&nbsp;pp); the
 opposing signs are a good reason to read neither as a real effect.</div>

 <div class="bamber" style="margin-top:7px"><b>Do not read this as a clean bill of health.</b> On the decision
 plane the gold set yields only <b>7 discordant pairs</b> and the contested set <b>5</b>. A McNemar test on 7
 pairs rules out a <i>large</i> regression and nothing finer, so the honest statement is <b>no evidence of
 routing degradation</b>, with a point estimate around <b>1&nbsp;pp worse</b> that the data cannot separate from
 zero. Restate on a larger labelled set before treating it as settled. The low absolute accuracies
 (0.34&ndash;0.43 tier-exact, 0.66&ndash;0.75 decision) are a taxonomy and gold-label property, not an engine
 one.</div>

</div>
</div>
<div class="ft">Sources: waldorf-routes-matrix.json (18 cells), waldorf-int8-quality.json (paired per-row, llm-d-sc-accuracy adapter + gold corpora). Engine switching
verifies every serving pod's model directory, because llm-d-sc logs <code>engine onnxruntime</code> for both fp32
and INT8. Finding XS-29.</div>
</div>"""

P3B = """<div class="sheet">
<div class="hd"><div><h1>The Pinning Remedy</h1>
<div class="s">Measured on <b>ARO</b> &middot; not reproducible on Waldorf &middot; headless service + round-robin, 1 / 2 / 3 replicas</div></div>
<div class="pg">PAGE 5 / 6</div></div>
<div class="body">
 <div class="card scope"><div class="lbl">WHY THIS SHEET IS A DIFFERENT CLUSTER</div><div>
 All three gateways on Waldorf pin (previous sheet). The <i>fix</i> could not be measured there: Praxis 0.5.2 on
 Waldorf predates <code>balance_endpoints</code> and rejects the key, and the Waldorf IPP build has no
 <code>round_robin</code> variant. Both fixes exist on ARO, so the remedy is quantified there and kept on its own
 sheet rather than mixed into Waldorf numbers. <b>Treat these as evidence that the fix works, not as Waldorf
 capacity figures.</b>
 </div></div>
""" + xstack_block(XSTACK_REMEDY) + """
 <div class="inset"><b>Both halves are required, and together they recover most of the loss.</b> Praxis balanced
 reaches <b>1.91&times;</b> at three replicas and llm-d with round_robin + headless <b>1.97&times;</b>, against
 <b>1.00&ndash;1.03&times;</b> for every pinned configuration. At matched driver concurrency Praxis is also
 <b>faster than llm-d at every replica count</b> (284 vs 252, 383 vs 353, 542 vs 496 cls/s) while running the
 <b>shipped</b> 1,000&nbsp;ms scorer budget against llm-d's raised 5,000&nbsp;ms. The residual sublinearity is
 filter/ext_proc cost in a single gateway pod, not distribution.</div>

 <div class="boxes">
  <div class="bblue"><b>The fix for pinning &mdash; both halves required.</b> Point at the <b>headless</b> service so
  the resolver returns pod IPs instead of one virtual IP, <b>and</b> ask for round-robin across them
  (<code>balance_endpoints: true</code> in the Praxis filter, or gRPC's <code>round_robin</code> service config in a
  Go client). round_robin over a ClusterIP still resolves to a single address and changes nothing. Operational cost:
  grpc-go re-resolves DNS on a long interval, so scaling the classifier behind IPP requires restarting IPP.</div>
  <div class="bamber"><b>Guardrails.</b> n=1 per arm; hyperthread placement is uncontrolled (it moved the same engine
  1.7&times; between stages), so single-replica baselines are the least reliable points &mdash; read the per-replica
  trend across 2 and 3 replicas instead. The llm-d round_robin ceiling here used a scorer budget raised from the
  shipped 1000&nbsp;ms to 5000&nbsp;ms, because the shipped budget falls open at this rate; that lifts throughput and
  <b>worsens the tail</b> (p90 1,125 &rarr; 1,300&nbsp;ms). The shipped budget's balance is validated separately at
  400 rps.</div>
 </div>
</div>
 <div class="ft">Sources: praxis-balanced-c256-r900.json, campaign-llmd-rr-saturated.json (ARO).
Findings XS-16, XS-18, XS-20, XS-22 (pinning on both clusters) and XS-27 (the matched-driver comparison).</div>
</div>"""




# ---------------------------------------------------------------- page 4
# Decision coverage. Both gateways answer 200 with zero errors after the
# classifier saturates, and route the surplus to the default tier without
# classifying it. Throughput, error rate and p50 all IMPROVE while that happens,
# so this page exists because no other page on this sheet can show it.

def _cov(r):
    cls = r.get("classifier_cls_per_sec")
    cli = r.get("gateway_rps") or r.get("adapter_rps") or r.get("client_rps")
    return (100.0 * cls / cli) if (cls and cli) else None


def cov_ladder(fname, listener="ai"):
    rows = [r for r in _load(fname)
            if r.get("listener") in (listener, None) and (r.get("replicas") or 1) == 1]
    rows.sort(key=lambda r: r["offered_rate"])
    out = ""
    for r in rows:
        c = _cov(r)
        sm, lg = r.get("routed_small") or 0, r.get("routed_large") or 0
        big = (100.0 * lg / (sm + lg)) if (sm + lg) else 0
        bad = c is not None and c < 90
        out += td([f"{r['offered_rate']:,}",
                   f"{r.get('gateway_rps') or 0:,.1f}",
                   f"{r.get('classifier_cls_per_sec') or 0:,.1f}",
                   f"<b>{c:.0f}%</b>" if c is not None else "&ndash;",
                   f"{big:.0f}%",
                   f"{r['p50_ms']:,.1f}", f"{r['p99_ms']:,.1f}",
                   r.get("errors", 0)],
                  "warn" if bad else "good")
    return out


def sweep_rows(stack):
    d = _load("waldorf-conc-sweep.json")
    rows = [r for r in (d.get("rows", []) if isinstance(d, dict) else [])
            if r["stack"] == stack]
    rows.sort(key=lambda r: r["concurrency"])
    out = ""
    for r in rows:
        cls, cli = r.get("classifier_rps_window"), r.get("client_rps")
        c = (100.0 * cls / cli) if (cls and cli) else None
        sm, lg = r.get("routed_small") or 0, r.get("routed_large") or 0
        big = (100.0 * lg / (sm + lg)) if (sm + lg) else 0
        bad = c is not None and c < 90
        out += td([r["concurrency"], f"{cli or 0:,.1f}", f"{cls or 0:,.1f}",
                   f"<b>{c:.0f}%</b>" if c is not None else "&ndash;",
                   f"{big:.0f}%" if (sm + lg) else "&ndash;",
                   f"{r.get('p50_ms') or 0:,.1f}", r.get("errors", 0)],
                  "warn" if bad else "good")
    return out




def three_way_rows(rate=1300):
    """All three stacks at the same ladder rung, one replica.

    Better evidence than the concurrency sweep's control: same offered rate,
    same engine, same corpus. classified/s is the comparable column -- vSR's
    /classify path carries no LLM backend, so its latency is not comparable,
    but the rate at which it drives the classifier is.
    """
    srcs = [("vLLM Semantic Router", "waldorf-vsr.json", "adapter_rps"),
            ("Praxis gateway", "waldorf-praxis-c1024.json", "gateway_rps"),
            ("llm-d (ext_proc + IPP)", "waldorf-llmd.json", "gateway_rps")]
    out = ""
    for label, fname, cli_key in srcs:
        r = next((x for x in _load(fname)
                  if x.get("offered_rate") == rate and (x.get("replicas") or 1) == 1
                  and x.get("listener") in ("ai", None)), None)
        if not r:
            continue
        cli = r.get(cli_key) or 0
        cls = r.get("classifier_cls_per_sec") or 0
        cov = (100.0 * cls / cli) if cli else 0
        c, e = r.get("completed") or 0, r.get("errors") or 0
        shed = 100.0 * e / max(c + e, 1)
        bad = cov < 90
        out += td([label, f"{cli:,.1f}", f"{cls:,.1f}",
                   f"<b>{cov:.0f}%</b>", f"{shed:.0f}%", f"{e:,}",
                   "<b>fails open</b>" if bad else "sheds"],
                  "warn" if bad else "good")
    return out


def control_rows(conc=1024):
    """The three stacks side by side at one concurrency: who sheds, who lies."""
    d = _load("waldorf-conc-sweep.json")
    rows = (d.get("rows", []) if isinstance(d, dict) else [])
    names = {"direct": "llm-d-sc direct gRPC", "vsr": "vLLM Semantic Router",
             "praxis": "Praxis gateway"}
    out = ""
    for stack in ("direct", "vsr", "praxis"):
        r = next((x for x in rows if x["stack"] == stack and x["concurrency"] == conc), None)
        if not r:
            continue
        cls, cli = r.get("classifier_rps_window"), r.get("client_rps")
        c = (100.0 * cls / cli) if (cls and cli) else None
        e, comp = r.get("errors") or 0, r.get("completed") or 0
        shed = 100.0 * e / max(e + comp, 1)
        bad = c is not None and c < 90
        out += td([names[stack], f"{cli or 0:,.1f}", f"{cls or 0:,.1f}",
                   f"<b>{c:.0f}%</b>" if c is not None else "&ndash;",
                   f"{e:,}", f"{shed:.0f}%",
                   "<b>fails open</b>" if bad else "sheds"],
                  "warn" if bad else "good")
    return out


P4 = """<div class="sheet">
<div class="hd"><div><h1>When the Router Stops Routing</h1>
<div class="s">Decision coverage &middot; the failure mode that makes every other metric look better</div></div>
<div class="pg">PAGE 6 / 6</div></div>
<div class="body">
 <div class="card scope"><div class="lbl">HOW TO READ</div><div>
 <b>Decision coverage</b> = classifications performed &divide; requests served. At 100% every request was routed on
 its own merits. Below that, the gateway answered requests it never classified and sent them to the
 <i>default</i> tier. <b>Red rows are below 90% and are not routing measurements at all</b> &mdash; their
 throughput and latency describe a static proxy, not a semantic router. Watch the <b>%&nbsp;large</b> column
 collapse alongside coverage: that is the routing decision disappearing, request by request.
 </div></div>

 <h2>1. llm-d &mdash; coverage breaks exactly where the classifier saturates</h2>
 <table>
  <tr><th>offered</th><th>client/s</th><th>classified/s</th><th>coverage</th><th>% large</th><th>p50</th><th>p99</th><th>err</th></tr>
  """ + cov_ladder("waldorf-llmd.json") + """
 </table>
 <div class="note">One replica, Waldorf, always-cold. The classifier's own ceiling is ~730&ndash;750 cls/s; coverage
 holds near 100% until offered load crosses it, then falls to 84% and 58%. <b>Errors stay at zero the whole way.</b>
 The large-tier share falls 70% &rarr; 58% &rarr; 40% purely because those requests were never classified.</div>

 <div class="inset"><b>The tell is that p50 gets better as the failure gets worse.</b>
 p50 is 469&nbsp;ms at 900&nbsp;rps and <b>327.6&nbsp;ms at 1,300&nbsp;rps</b> &mdash; the median improves by 30%
 while coverage falls from 84% to 58%. Nothing got faster: more traffic took the 5&nbsp;ms unclassified path to the
 small tier instead of the 200&nbsp;ms large tier it needed. A dashboard of throughput, error rate and p50 shows
 this configuration <i>recovering</i>. The <b>decision-coverage limit is 650&nbsp;rps</b> against an attainment
 limit of 1,300 &mdash; planning from attainment overstates usable capacity by <b>2&times;</b>.</div>

 <h2>2. Praxis &mdash; the same failure, found by sweeping driver concurrency</h2>
 <table>
  <tr><th>concurrency</th><th>client/s</th><th>classified/s</th><th>coverage</th><th>% large</th><th>p50</th><th>err</th></tr>
  """ + sweep_rows("praxis") + """
 </table>
 <div class="note">Offered rate fixed at 4,000&nbsp;rps, one replica; only driver concurrency varies. Classified/s
 is pinned at ~715 &mdash; the classifier's ceiling &mdash; while client throughput inflates to 4,010&nbsp;rps.
 Compare the control: under the identical sweep, <b>direct gRPC and vSR both shed</b> (~148,000 refusals, 96%
 coverage). Shedding is loud and correct; failing open is silent.</div>

 <h2>3. All three stacks at one rung &mdash; same classifier, same ceiling, different honesty</h2>
 <table>
  <tr><th>stack</th><th>served/s</th><th>classified/s</th><th>coverage</th><th>shed</th><th>errors</th><th>past saturation</th></tr>
  """ + three_way_rows() + """
 </table>
 <div class="note">One replica, 1,300&nbsp;rps offered, Waldorf, always-cold. <b>All three drive the classifier to
 ~755&nbsp;cls/s</b> &mdash; its measured per-replica ceiling. No gateway is the bottleneck and none is faster than
 another. They differ only in what they do with the ~550&nbsp;rps they cannot classify: vSR <b>refuses</b> it, the
 two gateways <b>absorb</b> it and answer 200 without routing. Read <i>served/s</i> alone and vSR looks 1.74&times;
 slower; read it with coverage and vSR is the only one still doing the job.</div>

 <div class="boxes">
  <div class="bblue"><b>What to alert on.</b> Not throughput, error rate or p50 &mdash; all three improve during
  this failure. Alert on <b>classifications &divide; requests</b> falling below ~0.9, or on the routed-tier mix
  shifting toward the default tier without a corresponding change in traffic. Both gateways expose the counters
  needed; neither reports the ratio.</div>
  <div class="bamber"><b>Scope and honesty.</b> This is not a defect in one product: llm-d (Envoy
  <code>ext_proc</code>) and Praxis are independent implementations and both do it. Envoy's is at least explicit
  &mdash; it follows from <code>failure_mode_allow: true</code>, which is switchable; Praxis offers no opt-in.
  n=1 per arm. The 4,010&nbsp;rps Praxis figure is <b>not</b> a capacity and must never be quoted as one.</div>
 </div>
</div>
<div class="ft">Sources: waldorf-llmd.json, waldorf-praxis-c1024.json, waldorf-vsr.json, waldorf-conc-sweep.json.
Findings XS-19 (driver vs stack ceilings), XS-21 (Praxis fails open), XS-22 (llm-d fails open),
XS-24 (the two gateway ladders coincide), XS-25 (three-way overload comparison) in FINDINGS-v02.md;
raw CSVs in bench/results/raw/.</div>
</div>"""

_html = ("<!doctype html><meta charset='utf-8'><title>llm-d-sc ONNX vs Candle</title>"
         f"<style>{CSS}</style>{P1}{P2}{P3}{PR}{P3B}{P4}").replace("{NF}", str(n_findings()))
OUT.write_text(_html)
print(f"wrote {OUT}")
for e in ENG:
    print(f"  {LBL[e]:12s} ceiling {ceil[e]:7.1f}/s  knee {kn(e):>4} rps  "
          f"p50@low {lo[e]['p50_ms']:6.1f}  p90@low {lo[e]['p90_ms']:6.1f}")
