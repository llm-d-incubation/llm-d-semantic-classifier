#!/usr/bin/env python3
"""Consolidate every stack's campaign into one report plus flat raw data.

Reads whatever result files exist, so it can be run mid-campaign. Each stack's
ladder is rendered with the SAME knee rule, stated below, and the cross-stack
table is built only from arms that share a workload definition -- the frozen
corpus and the always-cold cache setting. Arms that differ on either are
reported separately rather than averaged in.
"""
import csv, json, os, statistics as st, sys

R = "bench/results"

# Three boundaries, not one "knee", because they fall in different places and
# conflating them is how a capacity number becomes a marketing number.
#
#   1. QUEUEING ONSET  -- the lowest offered rate where p90 exceeds 3x its best
#      observed value. This is the earliest sign the stack has started to queue.
#   2. ATTAINMENT LIMIT -- the highest offered rate still served at >= 95% of
#      offered. Past it, extra offered load buys no throughput.
#   3. DECISION-COVERAGE LIMIT -- the highest rate at which the stack still
#      classified what it served. Both gateways fail open past classifier
#      saturation: zero errors, better p50, unrouted traffic (XS-21).
#   4. OPERATIONAL KNEE -- the highest rate below the queueing onset, within the
#      attainment limit AND within the coverage limit. Plan capacity with this.
#
# p90 rather than p99 drives the onset test, and that choice matters here. The
# frozen corpus is strongly bimodal in length (p50 ~450 chars, p90 ~4600), and
# classification cost tracks length up to the model's sequence cap, so even an
# idle classifier shows p99 ~80ms -- the cost of a full-length input, not of
# load. A rule keyed on p99 is therefore nearly insensitive to the onset of
# queueing: measured on the vSR ladder, the 600 rps arm sat at 1.96x its
# baseline p99 (inside a 3x bound) while its p90 had already moved 35x.
#
# Baselines are the MINIMUM observed value for that percentile across the
# ladder, not the lowest-rate arm's value: the first arm after a drain carries
# session-warmup cost and is not a clean floor.
ATTAIN_MIN = 95.0

# Queueing onset is tested on SEVERAL percentiles, not one, and the report names
# whichever departed first.
#
# Picking a single percentile is not safe here, because the frozen corpus is
# bimodal in length and classification cost saturates at the model's sequence
# cap (METHOD.md §4.1). Wherever that plateau falls relative to a percentile,
# that percentile stops responding to load:
#   - On the ONNX-INT8 arms the plateau sits near p99 (idle p99 ~80ms), so a
#     p99 rule is nearly blind: the vSR 600 rps arm measured 1.96x its baseline
#     p99 while p90 had already moved 35x.
#   - On the candle arm the plateau reaches p90 (idle p90 ~250ms), so a 3x p90
#     rule would not fire until 750ms -- long past saturation. There, p50 is the
#     clean signal: 89.6ms at 40 rps -> 142.2ms at 100 rps.
# p50 gets a tighter multiplier because it is the least noisy and the least
# contaminated by the length tail; a median that moves at all means requests are
# waiting.
ONSET_TESTS = (("p50_ms", 1.5), ("p90_ms", 3.0), ("p99_ms", 3.0))

# Endpoint simulator latencies, from bench/deploy/praxis-stack.yaml and
# llmd-stack.yaml (MOCK_TTFT_MS). The tier penalty is a property of the test
# topology, not of any stack, so it is subtracted explicitly rather than left
# inside a "cost of deciding semantically" number.
TIER_SMALL_MS = 5.0
TIER_LARGE_MS = 200.0
TIER_DELTA_MS = TIER_LARGE_MS - TIER_SMALL_MS

# Files that belong in the shareable bundle but NOT in the ladder/knee analysis.
# These are rate-free scaling probes: they record replicas, per-pod splits and
# percentiles but no offered_rate, so every rate-based boundary is undefined for
# them. Shipping them through `ladder()` would not be a smaller answer, it would
# be a wrong one.
RAW_ONLY = [
    ("praxis-balanced-scaling.json",
     "Praxis balanced endpoints — ARO, driver concurrency 64 (DRIVER-LIMITED, see XS-19/XS-23)"),
    ("praxis-balanced-scaling-c256.json",
     "Praxis balanced endpoints — ARO, driver concurrency 256 (the comparable run)"),
    ("waldorf-cpu-pin.json",
     "Waldorf CPU-pinned control — Intel Xeon 8562Y+ (AMX) vs AMD EPYC 9274F, one variable (XS-28)"),
    ("waldorf-lencost.json",
     "Waldorf classification cost vs input length — idle replica, always-cold"),
    ("waldorf-routes-matrix.json",
     "Waldorf routes/s matrix — 3 engines x 3 routing stacks, usable + saturated (XS-29)"),
    ("waldorf-int8-quality.json",
     "INT8 quality — paired per-row, McNemar exact, tier-exact + deployed-decision planes (XS-30)"),
]

STACKS = [
    # file, label, how to read served throughput, extra grouping key
    ("campaign.json",          "llm-d-sc direct gRPC",        "server_cls_per_sec",     "engine_arm"),
    ("campaign-gw.json",       "Praxis gateway",              "classifier_cls_per_sec", "listener"),
    ("campaign-llmd.json",     "llm-d (Envoy ext_proc + IPP)", "classifier_cls_per_sec", "listener"),
    ("waldorf-scale-highrate.json", "llm-d-sc direct — WALDORF scaling at saturation",
                                                              "server_cls_per_sec", "engine_arm"),
    ("waldorf-campaign.json",  "llm-d-sc direct gRPC — WALDORF (EPYC 9274F, has VNNI)",
                                                              "server_cls_per_sec", "engine_arm"),
    ("scale-highrate.json",    "llm-d-sc direct gRPC — scaling at saturation",
                                                              "server_cls_per_sec", "engine_arm"),
    ("waldorf-praxis.json", "Praxis — WALDORF, CONC=64 (DRIVER-LIMITED above ~400 rps, see XS-19 — retained, not a Praxis ceiling)",
                                                              "classifier_cls_per_sec", "listener"),
    ("waldorf-llmd.json", "llm-d (Envoy ext_proc + IPP) — WALDORF (EPYC 9274F, has VNNI)",
                                                              "classifier_cls_per_sec", "listener"),
    ("waldorf-praxis-c1024.json", "Praxis — WALDORF, CONC=1024 (praxis 0.5.2 pre-fix, ClusterIP) — THE VALID PRAXIS LADDER",
                                                              "classifier_cls_per_sec", "listener"),
    ("waldorf-vsr.json", "vLLM Semantic Router — WALDORF knee ladder (EPYC 9274F, has VNNI)",
                                                              "classifier_cls_per_sec", None),
    ("campaign-gw-scaling.json", "Praxis — scaling, CONC=64 (DRIVER-LIMITED at every replica count, see XS-27 — superseded by the 256-worker run)",
                                                              "classifier_cls_per_sec", "listener"),
    ("praxis-balanced-c256-r900.json", "Praxis — balanced scaling, CONC=256 (matched to llm-d round_robin) — THE VALID PRAXIS SCALING",
                                                              "classifier_cls_per_sec", "listener"),
    ("campaign-llmd-rr-shipped700.json", "llm-d round_robin — shipped 1000ms budget @ 700 rps (ALL arms saturated)",
                                                              "classifier_cls_per_sec", "listener"),
    ("campaign-llmd-rr-shipped600.json", "llm-d round_robin — shipped 1000ms budget, saturating",
                                                              "classifier_cls_per_sec", "listener"),
    ("campaign-llmd-rr-saturated.json", "llm-d round_robin — saturated (5000ms scorer budget)",
                                                              "classifier_cls_per_sec", "listener"),
    ("campaign-llmd-rr.json",  "llm-d (IPP + round_robin balancer)",
                                                              "classifier_cls_per_sec", "listener"),
    ("campaign-vsr.json",      "vLLM Semantic Router",        "classifier_cls_per_sec", None),
    ("waldorf-vsr-scaling.json", "vLLM Semantic Router — WALDORF scaling (XS-16 cross-cluster)",
                                                              "classifier_cls_per_sec", None),
    ("campaign-vsr-scaling.json", "vLLM Semantic Router — scaling with per-pod split",
                                                              "classifier_cls_per_sec", None),
    ("campaign-vsr-cachewarm.json", "vLLM Semantic Router (cache-warm control)",
                                                              "classifier_cls_per_sec", None),
]


def load(name):
    p = os.path.join(R, name)
    if not os.path.exists(p):
        return None
    try:
        return json.load(open(p))
    except Exception:
        return None


def n(x, p=1):
    return "–" if x is None else f"{x:,.{p}f}"


# Client-side throughput keys, in preference order, used when the server-side
# counter is absent. A BASELINE-listener arm has no classifier counter by
# design -- it routes statically and never calls llm-d-sc -- so keying
# attainment on the classifier counter left every baseline rung showing "-" and
# reported its knee as "below the lowest rate tested".
CLIENT_KEYS = ("gateway_rps", "adapter_rps", "client_rps")


def throughput(r, served_key):
    """(value, source) -- server counter if present, else client-side."""
    v = r.get(served_key)
    if v:
        return v, "server"
    for k in CLIENT_KEYS:
        if r.get(k):
            return r[k], "client"
    return None, None


COVERAGE_MIN = 90.0  # below this an arm is not a routing measurement (XS-21)


def cov_limit(rows):
    """Highest offered rate at which the stack still routed what it served.

    The fourth boundary. Both gateways keep returning 200s with zero errors
    after the classifier saturates -- they just stop consulting it and send the
    surplus to the default tier (XS-21). Throughput, error rate and even p50 all
    IMPROVE as that happens, so none of the other three boundaries can see it.
    """
    lim = None
    for r in sorted(rows, key=lambda r: r["offered_rate"]):
        c = coverage(r)
        if c is None:
            continue
        if c >= COVERAGE_MIN:
            lim = r["offered_rate"]
        else:
            break
    return lim


def attain(r, served_key):
    s, _ = throughput(r, served_key)
    o = r.get("offered_rate")
    return (s / o * 100) if (s and o) else None


def ladder_boundaries(rows, served_key):
    """The three boundaries, without printing. Shared with the exec summary so
    the headline knee and the table's knee cannot disagree."""
    rows = sorted(rows, key=lambda r: r["offered_rate"])
    best = {}
    for key, _ in ONSET_TESTS:
        vals = [r[key] for r in rows if r.get(key)]
        best[key] = min(vals) if vals else None
    marks, attain_lim = [], None
    for r in rows:
        dep = [key for key, lim in ONSET_TESTS
               if r.get(key) and best[key] and r[key] / best[key] > lim]
        marks.append((r["offered_rate"], bool(dep)))
        if (attain(r, served_key) or 0) >= ATTAIN_MIN:
            attain_lim = r["offered_rate"]
    onset = None
    for i, (rate, q) in enumerate(marks):
        if q and all(m[1] for m in marks[i:]):
            onset = rate
            break
    clim = cov_limit(rows)
    cands = [r for r in rows
             if (attain(r, served_key) or 0) >= ATTAIN_MIN
             and (onset is None or r["offered_rate"] < onset)
             # An arm that stopped routing is not a valid operating point, no
             # matter how good its throughput and latency look.
             and (clim is None or r["offered_rate"] <= clim)]
    return {"knee": cands[-1] if cands else None, "onset": onset,
            "attain_lim": attain_lim, "cov_lim": clim, "best": best}


def ladder(rows, served_key, title, note=""):
    """One ladder table plus the three boundaries. Returns a dict of them."""
    rows = sorted(rows, key=lambda r: r["offered_rate"])
    if not rows:
        return None
    best = {}
    for key, _ in ONSET_TESTS:
        vals = [r[key] for r in rows if r.get(key)]
        best[key] = min(vals) if vals else None
    base90, base99 = best["p90_ms"], best["p99_ms"]

    out = [f"\n#### {title}\n"]
    if note:
        out.append(note + "\n")
    out.append("| offered rps | served cls/s | attain | cover | p50 ms | p90 ms | p95 ms | p99 ms | max ms | errors | departed |")
    out.append("|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|:--|")

    marks = []         # (rate, p90-departed?) per arm, for onset detection
    attain_lim = None  # last rate meeting attainment
    knee = None        # last rate meeting both
    for r in rows:
        a = attain(r, served_key)
        # Which percentiles have departed, and by how much.
        dep = []
        for key, mult_limit in ONSET_TESTS:
            v, b = r.get(key), best[key]
            if v and b and v / b > mult_limit:
                dep.append(f"{key[:3]} {v / b:.1f}x")
        queued = bool(dep)
        marks.append((r["offered_rate"], queued, tuple(d.split()[0] for d in dep)))
        met_attain = a is not None and a >= ATTAIN_MIN
        if met_attain:
            attain_lim = r["offered_rate"]
        if met_attain and not queued:
            knee = r  # refined below once `onset` is known
        tp, src = throughput(r, served_key)
        out.append(
            f"| {r['offered_rate']:,} | {n(tp)}{'' if src == 'server' else ' (c)'} | {n(a)}% | "
            f"{cov_cell(r)} | "
            f"{n(r.get('p50_ms'), 2)} | {n(r.get('p90_ms'), 2)} | {n(r.get('p95_ms'), 2)} | "
            f"{n(r.get('p99_ms'), 2)} | {n(r.get('max_ms'), 2)} | {r.get('errors', '-')} | "
            f"{('⚠ ' + ', '.join(dep)) if dep else '–'} |")

    # Onset = the lowest rate from which p90 stays departed for every arm above
    # it. A single spike does not count. This matters because the FIRST arm of a
    # ladder routinely spikes for a reason unrelated to load: llm-d-sc evicts
    # idle ONNX sessions, so after the inter-arm drain the first requests rebuild
    # them behind the pool's build lock. On the vSR ladder that showed as a 42.9x
    # p90 at 25 rps which then returned to 1.2x at 50 rps -- read naively it put
    # "queueing onset" at the lowest rate tested.
    onset, onset_by = None, ()
    for i, (rate, q, which) in enumerate(marks):
        if q and all(m[1] for m in marks[i:]):
            onset, onset_by = rate, which
            break
    spikes = [rate for i, (rate, q, _) in enumerate(marks)
              if q and not all(m[1] for m in marks[i:])]

    out.append("")
    if any(throughput(r, served_key)[1] == "client" for r in rows):
        out.append("- `(c)` marks a client-side throughput figure: this arm has no "
                   "classifier counter because it never calls the classifier.")
    out.append(f"- Best-case p90 {n(base90, 2)} ms, best-case p99 {n(base99, 2)} ms "
               f"(the floor this ladder is measured against).")
    thr = ", ".join(f"{k[:3]}>{m:g}x" for k, m in ONSET_TESTS)
    onset_str = f"{onset:,} rps" if onset else "not reached"
    by = f" — first departed on {', '.join(onset_by)}" if onset_by else ""
    out.append(f"- **Queueing onset**: {onset_str}{by} "
               f"(lowest rate from which any of {thr} best stays departed).")
    if spikes:
        out.append(f"- Non-persistent p90 spikes at {', '.join(f'{x:,}' for x in spikes)} rps "
                   f"— transient, not load-driven; see the session-eviction note in the method.")
    out.append(f"- **Attainment limit**: {f'{attain_lim:,} rps' if attain_lim else 'below the lowest rate tested'} "
               f"(highest rate served at >= {ATTAIN_MIN:g}% of offered).")
    clim = cov_limit(rows)
    if any(coverage(r) is not None for r in rows):
        out.append(f"- **Decision-coverage limit**: "
                   f"{f'{clim:,} rps' if clim else 'below the lowest rate tested'} "
                   f"(highest rate at which >= {COVERAGE_MIN:g}% of served requests were "
                   f"actually classified). Above it the stack still returns 200s with zero "
                   f"errors, but routes the surplus to the default tier unclassified.")
    # Re-pick the knee against the persistent onset rather than per-arm spikes,
    # and never above the coverage limit.
    cands = [r for r in rows
             if (attain(r, served_key) or 0) >= ATTAIN_MIN
             and (onset is None or r["offered_rate"] < onset)
             and (clim is None or r["offered_rate"] <= clim)]
    knee = cands[-1] if cands else None
    if knee:
        out.append(f"- **Operational knee**: **{knee['offered_rate']:,} rps** offered, "
                   f"{n(throughput(knee, served_key)[0])} rps served, "
                   f"p50 {n(knee.get('p50_ms'), 1)} / p90 {n(knee.get('p90_ms'), 1)} / "
                   f"p99 {n(knee.get('p99_ms'), 1)} ms.")
    else:
        out.append("- **Operational knee**: below the lowest rate tested - no arm met both conditions.")
    print("\n".join(out))
    return {"knee": knee, "onset": onset, "attain_lim": attain_lim, "cov_lim": clim}


def cov_cell(r):
    c = coverage(r)
    if c is None:
        return "–"
    return f"**{c:.0f}%**" if c < 90 else f"{c:.0f}%"


def coverage(r):
    """Fraction of served requests that were actually classified.

    A routing stack that stops consulting the classifier under load still
    returns 200s, still reports zero errors and gets FASTER, because unrouted
    traffic lands on the cheap default tier (XS-21). Throughput without this
    number is not a routing measurement.
    """
    cls = r.get("classifier_cls_per_sec")
    cli = r.get("gateway_rps") or r.get("adapter_rps") or r.get("client_rps")
    if not cls or not cli:
        return None
    return 100.0 * cls / cli


def shed_pct(r):
    """Percentage of offered requests the server refused.

    A bounded inference queue sheds instead of queueing without limit, so a high
    value is the server reporting it is at capacity -- not a broken arm. It is
    still never omissible: `served` means something different at 0% and at 83%.
    """
    e = r.get("errors") or 0
    c = r.get("completed") or 0
    return 100.0 * e / max(c + e, 1)


def scaling(rows, served_key, title):
    """One row per replica count at the top rate.

    Deduplication matters: the top rate appears BOTH as the last rung of the
    single-replica knee ladder and (where a campaign labels phases) as a
    `scale` arm. Including both put two "1 replica" rows in the table and let
    the `vs 1 replica` baseline latch onto whichever came first, which produced
    nonsense like a 0.71x speedup from adding a replica.
    """
    by_reps = {}
    for r in rows:
        k = r.get("replicas") or 1
        # Prefer an explicit scale-phase arm; fall back to the knee arm, which
        # is the only source for the 1-replica point in campaigns that do not
        # re-measure it.
        cur = by_reps.get(k)
        if cur is None or (r.get("phase") == "scale" and cur.get("phase") != "scale"):
            by_reps[k] = r
    rows = [by_reps[k] for k in sorted(by_reps)]
    if len(rows) < 2:
        return
    print(f"\n#### {title}\n")
    print("| replicas | offered rps | served cls/s | attain | shed | p50 ms | p90 ms | p99 ms | vs 1 replica |")
    print("|---:|---:|---:|---:|---:|---:|---:|---:|---:|")
    base = next((throughput(r, served_key)[0] for r in rows
                 if (r.get("replicas") or 1) == 1), None)
    for r in rows:
        sv = throughput(r, served_key)[0]
        rel = f"{sv / base:.2f}x" if (sv and base) else "–"
        print(f"| {r.get('replicas')} | {r['offered_rate']:,} | {n(sv)} | "
              f"{n(attain(r, served_key))}% | {shed_pct(r):.0f}% | {n(r.get('p50_ms'), 2)} | "
              f"{n(r.get('p90_ms'), 2)} | {n(r.get('p99_ms'), 2)} | {rel} |")
    sheds = [shed_pct(r) for r in rows]
    if max(sheds) - min(sheds) > 20:
        print(f"\n> **Shed rates are not comparable across these rows "
              f"({min(sheds):.0f}%–{max(sheds):.0f}%).** A fixed offered rate that "
              f"saturates the largest configuration overdrives the smallest one, so "
              f"the low-replica arms spend CPU refusing connections that the "
              f"high-replica arms do not. The `vs 1 replica` ratio is therefore an "
              f"upper bound on scaling efficiency, not a clean measurement; the "
              f"single-replica capacity measured without shedding on the knee "
              f"ladder is the number to check it against.")

    # Per-pod split, where the campaign recorded it: flat aggregate throughput
    # and a single pod doing all the work look identical until you look here.
    for r in rows:
        pp = r.get("per_pod_served")
        if pp and len(pp) > 1:
            vals = sorted(pp.values(), reverse=True)
            tot = sum(vals) or 1
            share = ", ".join(f"{v / tot * 100:.0f}%" for v in vals)
            print(f"\n- {r.get('replicas')} replicas, per-pod share of classifications: {share}")


def decision_cost(fname, label):
    """The :8080 - :8081 delta: what deciding semantically costs.

    Both listeners are the same proxy with the same upstreams; the only
    difference is whether the route is chosen by the classifier or statically.
    The delta is reported per rate rather than as one number because it is not
    constant: below the knee it is the classification round trip, and above it
    the two listeners are queueing differently and the delta stops meaning
    "decision cost" at all.

    The routed-large share is printed alongside, because the delta conflates two
    things -- the cost of ASKING, and the cost of having been sent to the slower
    tier as a result of the answer. A reader cannot separate them without it.
    """
    rows = load(fname)
    if not rows:
        return
    ai = {r["offered_rate"]: r for r in rows
          if r.get("listener") == "ai" and (r.get("replicas") or 1) == 1}
    base = {r["offered_rate"]: r for r in rows
            if r.get("listener") == "baseline" and (r.get("replicas") or 1) == 1}
    shared = sorted(set(ai) & set(base))
    if not shared:
        return
    print(f"\n### Cost of deciding semantically — {label}\n")
    print(f"""The raw delta is **not** the cost of classifying, and reading it that way
overstates classification by roughly 7x. The baseline routes everything to
`ep-small` ({TIER_SMALL_MS:g} ms by configuration); the semantic listener sends most traffic to
`ep-large` ({TIER_LARGE_MS:g} ms). Where the large share exceeds 50% the median request on the
semantic side *is* a large-tier request while the median on the static side is a
small-tier one, so every delta carries a fixed **{TIER_DELTA_MS:g} ms tier penalty** that has
nothing to do with the classifier:

    delta = classification + ({TIER_LARGE_MS:g} - {TIER_SMALL_MS:g})  ->  classification = delta - {TIER_DELTA_MS:g}

The last three columns do that subtraction. They are only meaningful while the
large share is above 50% (flagged if not), and they are a floor on the semantic
path's own cost since they also absorb the filter's gRPC round trip.\n""")
    print("| offered rps | p50 static | p50 semantic | Δ p50 | Δ p90 | Δ p99 | routed to large "
          "| implied classify p50 | p90 | p99 |")
    print("|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|")
    for rate in shared:
        a, b = ai[rate], base[rate]
        deltas = {}
        for k in ("p50_ms", "p90_ms", "p99_ms"):
            av, bv = a.get(k), b.get(k)
            deltas[k] = (av - bv) if (av is not None and bv is not None) else None
        sm, lg = a.get("routed_small") or 0, a.get("routed_large") or 0
        frac = (lg / (sm + lg)) if (sm + lg) else None
        share = f"{frac * 100:.0f}%" if frac is not None else "–"
        if frac is None or frac <= 0.5:
            share += " ⚠"       # decomposition below does not hold
            implied = ["n/a"] * 3
        else:
            implied = [(f"{deltas[k] - TIER_DELTA_MS:,.1f}" if deltas[k] is not None else "–")
                       for k in ("p50_ms", "p90_ms", "p99_ms")]
        print(f"| {rate:,} | {n(b.get('p50_ms'), 2)} | {n(a.get('p50_ms'), 2)} | "
              + " | ".join(f"**+{deltas[k]:,.1f}**" if deltas[k] and deltas[k] > 0
                           else n(deltas[k], 1) for k in ("p50_ms", "p90_ms", "p99_ms"))
              + f" | {share} | " + " | ".join(implied) + " |")


def engine_compare(fname):
    """Engine A/B at matched offered rates, on one workload.

    Worth stating separately from the ladders because the earlier version of
    this comparison was run with a per-arm random corpus slice (METHOD.md §4.1),
    so it compared engines on different workloads. This one does not.
    """
    rows = load(fname)
    if not rows:
        return
    knee = [r for r in rows if r.get("phase") == "knee" and (r.get("replicas") or 1) == 1]
    engines = sorted({r.get("engine_arm") for r in knee if r.get("engine_arm")})
    if len(engines) < 2:
        return
    rates = sorted({r["offered_rate"] for r in knee})
    idx = {(r.get("engine_arm"), r["offered_rate"]): r for r in knee}
    ref = "candle" if "candle" in engines else engines[0]
    print(f"\n### Engine comparison at matched offered rates (1 replica, always-cold)\n")
    print(f"Reference engine for the ratio column is `{ref}`. "
          f"Note §2.1: INT8 runs here without VNNI or AMX.\n")
    head = "| offered rps |" + "".join(f" {e} p50 | {e} p90 | {e} served |" for e in engines)
    head += "".join(f" {e}/{ref} p50 |" for e in engines if e != ref)
    print(head)
    print("|---:|" + "---:|" * (3 * len(engines) + len(engines) - 1))
    for rate in rates:
        cells = []
        for e in engines:
            r = idx.get((e, rate))
            cells += ([n(r.get("p50_ms"), 1), n(r.get("p90_ms"), 1),
                       n(throughput(r, "server_cls_per_sec")[0])] if r else ["–"] * 3)
        for e in engines:
            if e == ref:
                continue
            a, b = idx.get((e, rate)), idx.get((ref, rate))
            if a and b and a.get("p50_ms") and b.get("p50_ms"):
                cells.append(f"**{b['p50_ms'] / a['p50_ms']:.2f}x**")
            else:
                cells.append("–")
        print(f"| {rate:,} | " + " | ".join(cells) + " |")


def validate():
    """Refuse to present data that cannot mean what its filename claims.

    This exists because a runner renamed a file INTO a legitimate name: the
    cache-warm control was run at 2-3 replicas (the llmd-rr arm left the
    deployment scaled up and the cache-warm block did not reset it), and
    run-rest.sh then moved it to campaign-vsr-cachewarm.json, where the report
    presented it beside a 1-replica cold ladder as though the two were
    comparable. Filename conventions alone are not a safeguard, because the
    thing that writes the filenames is the thing that was wrong.
    """
    problems = []
    for fname, label, served_key, groupby in STACKS:
        rows = load(fname)
        if not rows:
            continue
        # A knee ladder must be single-replica; a file with no 1-replica arm at
        # all cannot carry one.
        ladder_rows = [r for r in rows if r.get("phase", "knee") != "scale"]
        if ladder_rows and not any((r.get("replicas") or 1) == 1 for r in ladder_rows):
            problems.append(f"`{fname}` ({label}): no 1-replica arms, so its ladder "
                            f"is not a single-instance measurement "
                            f"(replicas present: {sorted({r.get('replicas') for r in ladder_rows})})")
        # Mixed cache settings inside one file make its ladder incoherent.
        uniq = {r.get("unique_texts") for r in rows}
        if len(uniq) > 1:
            problems.append(f"`{fname}` ({label}): mixes always-cold and cache-warm arms "
                            f"({uniq}) — its ladder cannot be read as one workload")
        # Arms measured against different classifiers are not comparable.
        mds = {r.get("classifier_model_dir") for r in rows if r.get("classifier_model_dir")}
        if len(mds) > 1:
            problems.append(f"`{fname}` ({label}): arms span multiple classifiers "
                            f"({sorted(mds)}) — not comparable")
    if problems:
        print("> **VALIDATION WARNINGS — read before using the tables below**\n>")
        for x in problems:
            print(f"> - {x}")
        print()
    return problems


def exec_summary():
    """Headline numbers, computed from the JSON rather than retyped.

    Every figure a reader is likely to quote is derived here, so the summary
    cannot drift from the tables below it. Anything not yet measured prints as
    "pending" rather than being omitted, so a partial run is obviously partial.
    """
    print("## Executive summary\n")

    # Engine comparison, direct gRPC, 1 replica, from the knee ladders.
    rows = load("campaign.json") or []
    knee = [r for r in rows if r.get("phase") == "knee" and (r.get("replicas") or 1) == 1]
    if knee:
        print("**Classifier engine, direct gRPC, 1 replica, always-cold** "
              "(no data plane, no endpoints):\n")
        print("| engine | throughput ceiling | operational knee | p50 / p90 at 20 rps |")
        print("|---|---:|---:|---:|")
        for e in ("candle", "onnx", "onnx-int8"):
            rs = [r for r in knee if r.get("engine_arm") == e]
            if not rs:
                continue
            ceil = max((r.get("server_cls_per_sec") or 0) for r in rs)
            b = ladder_boundaries(rs, "server_cls_per_sec")
            lo = min(rs, key=lambda r: r["offered_rate"])
            kn = (f"{b['knee']['offered_rate']:,} rps" if b.get("knee")
                  else "below lowest tested")
            print(f"| `{e}` | {ceil:,.1f} cls/s | {kn} | "
                  f"{n(lo.get('p50_ms'), 1)} / {n(lo.get('p90_ms'), 1)} ms |")
        print()

    # Per-stack operational knee.
    print("**Data plane, 1 replica** — each routes via the SAME classifier over "
          "the same gRPC contract; only the caller differs:\n")
    print("| stack | operational knee | served at knee | p50 / p90 / p99 at knee |")
    print("|---|---:|---:|---:|")
    any_stack = False
    for fname, label, served_key, groupby in STACKS:
        # The saturation-scaling file is a replica sweep at one rate, so it has
        # no ladder and no knee; the cache-warm run is a control with a
        # different workload definition and is reported in its own paragraph.
        # Neither belongs in a table of data-plane knees.
        if "saturation" in label or "cache-warm" in label:
            continue
        rs_all = load(fname)
        if not rs_all:
            print(f"| {label} | _pending_ | – | – |")
            continue
        sel = [r for r in rs_all
               if (r.get("replicas") or 1) == 1
               and r.get("phase", "knee") != "scale"
               and (groupby != "listener" or r.get("listener") == "ai")]
        if groupby == "engine_arm":
            sel = [r for r in sel if r.get("engine_arm") == "onnx-int8"]
            label += " (onnx-int8)"
        if len(sel) < 2:
            print(f"| {label} | _pending_ | – | – |")
            continue
        b = ladder_boundaries(sel, served_key)
        k = b.get("knee")
        any_stack = True
        if k:
            print(f"| {label} | **{k['offered_rate']:,} rps** | "
                  f"{n(throughput(k, served_key)[0])} | "
                  f"{n(k.get('p50_ms'), 1)} / {n(k.get('p90_ms'), 1)} / "
                  f"{n(k.get('p99_ms'), 1)} ms |")
        else:
            print(f"| {label} | below lowest tested | – | – |")
    print()
    if not any_stack:
        print("_No stack has enough arms yet._\n")

    # The cache's value, if both vSR ladders exist.
    cold, warm = load("campaign-vsr.json"), load("campaign-vsr-cachewarm.json")
    if cold and warm:
        ci = {r["offered_rate"]: r for r in cold if (r.get("replicas") or 1) == 1}
        wi = {r["offered_rate"]: r for r in warm if (r.get("replicas") or 1) == 1}
        shared = sorted(set(ci) & set(wi))
        if shared:
            lo = shared[0]
            cp, wp = ci[lo].get("p50_ms"), wi[lo].get("p50_ms")
            if cp and wp:
                print(f"**Exact-result cache**: at {lo:,} rps, p50 is "
                      f"{n(wp, 2)} ms cache-warm vs {n(cp, 2)} ms always-cold "
                      f"({cp / wp:.1f}x). Every other number in this report is "
                      f"always-cold, because real traffic cannot be assumed to "
                      f"repeat.\n")
    else:
        print("**Exact-result cache**: _pending the cache-warm control arm._\n")

    print("Read §2.1 (no VNNI/AMX on this CPU), §4 (four preconditions that "
          "changed the numbers) and the findings register before quoting any "
          "figure above.\n")
    print("---\n")


# Scaling arms with FULL percentiles, in the v0.2 reference datasheet's shape
# (replicas | served/s | factor | attainment | p50 | p90 | p99). Reporting
# scaling as ratios and per-pod splits alone hides the latency story: the
# llm-d round_robin arm with a 5000ms scorer budget improves p50 from 1004 to
# 263 ms while its p90 WORSENS from 1125 to 1300 ms, because a longer budget
# makes slow classify calls wait instead of failing open.
SCALING_SETS = [
    ("llm-d-sc direct — onnx-int8", "scale-highrate.json",
     lambda r: r.get("engine_arm") == "onnx-int8", "server_cls_per_sec"),
    ("llm-d-sc direct — onnx fp32", "scale-highrate.json",
     lambda r: r.get("engine_arm") == "onnx", "server_cls_per_sec"),
    ("llm-d-sc direct — candle fp32", "scale-highrate.json",
     lambda r: r.get("engine_arm") == "candle", "server_cls_per_sec"),
    ("Praxis — WALDORF, CONC=64 (driver-limited; read the per-pod split, not the rate)", "waldorf-praxis.json",
     lambda r: r.get("listener") == "ai", "classifier_cls_per_sec"),
    ("llm-d — WALDORF, pick_first as shipped (XS-18 cross-cluster)", "waldorf-llmd.json",
     lambda r: r.get("listener") == "ai", "classifier_cls_per_sec"),
    ("Praxis — WALDORF, conc=1024 re-run (XS-19)", "waldorf-praxis-c1024.json",
     lambda r: r.get("listener") == "ai", "classifier_cls_per_sec"),
    ("vSR — WALDORF knee ladder", "waldorf-vsr.json",
     lambda r: True, "classifier_cls_per_sec"),
    ("Praxis — balanced, 256 workers (matched to llm-d)", "praxis-balanced-c256-r900.json",
     lambda r: r.get("listener") == "ai", "classifier_cls_per_sec"),
    ("Praxis — balanced, 64 workers (driver-limited, XS-27)", "campaign-gw-scaling.json",
     lambda r: r.get("listener") == "ai", "classifier_cls_per_sec"),
    ("vSR — WALDORF (XS-16 cross-cluster check)", "waldorf-vsr-scaling.json",
     lambda r: True, "classifier_cls_per_sec"),
    ("vLLM Semantic Router", "campaign-vsr-scaling.json",
     lambda r: True, "classifier_cls_per_sec"),
    ("llm-d — pick_first (as shipped)", "campaign-llmd.json",
     lambda r: r.get("listener") == "ai" and r.get("offered_rate") == 900,
     "classifier_cls_per_sec"),
    ("llm-d — round_robin, shipped 1000 ms budget", "campaign-llmd-rr.json",
     lambda r: True, "classifier_cls_per_sec"),
    ("llm-d — round_robin, shipped 1000 ms budget @ 700 rps (all 3 arms saturated)",
     "campaign-llmd-rr-shipped700.json", lambda r: True, "classifier_cls_per_sec"),
    ("llm-d — round_robin, shipped 1000 ms budget @ 600 rps (SATURATING)",
     "campaign-llmd-rr-shipped600.json", lambda r: True, "classifier_cls_per_sec"),
    ("WALDORF direct — onnx-int8 (EPYC, VNNI)", "waldorf-scale-highrate.json",
     lambda r: r.get("engine_arm") == "onnx-int8", "server_cls_per_sec"),
    ("WALDORF direct — onnx fp32 (EPYC, VNNI)", "waldorf-scale-highrate.json",
     lambda r: r.get("engine_arm") == "onnx", "server_cls_per_sec"),
    ("WALDORF direct — candle fp32 (EPYC, VNNI)", "waldorf-scale-highrate.json",
     lambda r: r.get("engine_arm") == "candle", "server_cls_per_sec"),
    ("llm-d — round_robin, 5000 ms budget (MODIFIED config)",
     "campaign-llmd-rr-saturated.json", lambda r: True, "classifier_cls_per_sec"),
]


def scaling_percentiles():
    print("\n## Scaling with percentiles — every stack, every replica count\n")
    print("Same shape as the v0.2 reference datasheet's horizontal-scaling table. "
          "`(c)` marks a client-side throughput figure, which is what a PINNED arm "
          "leaves behind: `served()` returns null when any pod lacks a counter line, "
          "and a pod receiving zero traffic never emits one.\n")
    for label, fname, sel, key in SCALING_SETS:
        rs = sorted([r for r in (load(fname) or []) if sel(r)],
                    key=lambda r: r.get("replicas") or 0)
        if not rs:
            continue
        base = next((throughput(r, key)[0] for r in rs
                     if (r.get("replicas") or 1) == 1), None)
        print(f"\n#### {label} — {rs[0]['offered_rate']:,} rps offered\n")
        print("| replicas | served/s | factor | attain | p50 ms | p90 ms | p99 ms | per-pod split |")
        print("|---:|---:|---:|---:|---:|---:|---:|---|")
        for r in rs:
            v, src = throughput(r, key)
            fac = f"**{v / base:.2f}×**" if (v and base) else "–"
            pp = [x for x in (r.get("per_pod_served") or {}).values() if x is not None]
            tot = sum(pp) or 1
            split = ", ".join(f"{x / tot * 100:.0f}%" for x in sorted(pp, reverse=True)) or "–"
            print(f"| {r.get('replicas')} | {n(v)}{'' if src == 'server' else ' (c)'} | {fac} | "
                  f"{n(attain(r, key))}% | {n(r.get('p50_ms'), 1)} | {n(r.get('p90_ms'), 1)} | "
                  f"{n(r.get('p99_ms'), 1)} | {split} |")


def cluster_compare():
    """ARO vs Waldorf: same model, same corpus bytes, same binary -- only the CPU.

    This is the cleanest experiment in the campaign because almost nothing
    varies. The `cost` model dirs were staged onto Waldorf byte-for-byte from
    ARO, the shuffled corpus has the same sha256 on both clusters
    (5e3d343763c3836512a73a373cd4cb1b5a6eba2f86a75cc1e561e954b13f80c4), the
    server binary is the same build, and both run a 16-CPU limit with 16
    inference workers. What differs is the CPU:
      ARO     Intel Xeon 8171M, Skylake-SP, 16c/32t, NO avx512_vnni
      Waldorf AMD EPYC 9274F,  Zen 4,      24c/48t, HAS avx512_vnni
    """
    aro = load("campaign.json") or []
    wal = load("waldorf-campaign.json") or []
    if not wal:
        print("\n## ARO vs Waldorf — same everything except the CPU\n")
        print("_Waldorf campaign pending._\n")
        return
    print("\n## ARO vs Waldorf — same everything except the CPU\n")
    print("| engine | metric | ARO (Skylake, no VNNI) | Waldorf (Zen 4, VNNI) | ratio |")
    print("|---|---|---:|---:|---:|")
    for e in ("candle", "onnx", "onnx-int8"):
        a = [r for r in aro if r.get("engine_arm") == e and r.get("phase") == "knee"
             and (r.get("replicas") or 1) == 1]
        w = [r for r in wal if r.get("engine_arm") == e and r.get("phase") == "knee"
             and (r.get("replicas") or 1) == 1]
        if not a or not w:
            continue
        # Ceiling = mean of the saturated rungs on each side.
        def ceil(rs):
            sat = [r["server_cls_per_sec"] for r in rs
                   if r.get("server_cls_per_sec")
                   and r["server_cls_per_sec"] / r["offered_rate"] < 0.9]
            return st.mean(sat) if sat else None
        ca, cw = ceil(a), ceil(w)
        if ca and cw:
            print(f"| `{e}` | throughput ceiling | {ca:,.1f} cls/s | **{cw:,.1f} cls/s** | "
                  f"**{cw / ca:.2f}×** |")
        la = min(a, key=lambda r: r["offered_rate"])
        lw = min(w, key=lambda r: r["offered_rate"])
        if la.get("p50_ms") and lw.get("p50_ms"):
            print(f"| `{e}` | p50 at the lowest rung | {la['p50_ms']:,.1f} ms "
                  f"({la['offered_rate']} rps) | **{lw['p50_ms']:,.1f} ms** "
                  f"({lw['offered_rate']} rps) | **{la['p50_ms'] / lw['p50_ms']:.2f}×** |")
    # The INT8-vs-candle ratio on each cluster -- does VNNI widen it?
    def ratio(rows):
        out = {}
        for e in ("candle", "onnx-int8"):
            rs = [r for r in rows if r.get("engine_arm") == e and r.get("phase") == "knee"
                  and (r.get("replicas") or 1) == 1]
            sat = [r["server_cls_per_sec"] for r in rs
                   if r.get("server_cls_per_sec")
                   and r["server_cls_per_sec"] / r["offered_rate"] < 0.9]
            if sat:
                out[e] = st.mean(sat)
        return (out["onnx-int8"] / out["candle"]
                if {"candle", "onnx-int8"} <= set(out) else None)
    ra, rw = ratio(aro), ratio(wal)
    if ra and rw:
        print(f"\n**INT8-vs-candle ratio: {ra:.2f}× on ARO (no VNNI) vs "
              f"{rw:.2f}× on Waldorf (VNNI).** "
              + ("VNNI widens the quantization advantage as expected."
                 if rw > ra else
                 "VNNI does NOT widen it here, which argues the INT8 win is "
                 "memory-bound rather than arithmetic-bound — consistent with "
                 "INT8 having won 2.3× on ARO *without* the extension.") + "\n")


def main():
    print("# llm-d-sc v0.2 cross-stack benchmark campaign\n")
    print("Generated by `bench/report-all.py`. Every number below comes from the "
          "JSON in `bench/results/`; nothing is retyped.\n")

    validate()
    exec_summary()

    knees = []
    for fname, label, served_key, groupby in STACKS:
        rows = load(fname)
        if not rows:
            continue
        print(f"\n### {label}\n")
        print(f"Source: `{R}/{fname}` ({len(rows)} arms)")
        uniq = {r.get("unique_texts") for r in rows}
        print(f"Cache: {'always-cold (--unique)' if uniq == {True} else 'cache-warm' if uniq == {False} else 'mixed — see raw data'}")
        # Which classifier the arms actually measured. The gateway campaigns do
        # not set the engine -- they inherit it -- so stating it per stack is the
        # only way the comparison is anchored.
        mds = {r.get("classifier_model_dir") for r in rows if r.get("classifier_model_dir")}
        if mds:
            print(f"Classifier: `{'`, `'.join(sorted(mds))}`"
                  + (" — **mixed, do not compare across arms**" if len(mds) > 1 else ""))
        print()

        groups = sorted({r.get(groupby) for r in rows}) if groupby else [None]
        for g in groups:
            sel = [r for r in rows if (groupby is None or r.get(groupby) == g)]
            single = [r for r in sel if (r.get("replicas") or 1) == 1
                      and r.get("phase", "knee") != "scale"]
            gl = f"{label}" + (f" — {g}" if g else "")
            b = ladder(single, served_key, f"Knee ladder: {gl}, 1 replica")
            if b:
                knees.append((gl, b, served_key))
            # Scaling: the top-rate arms across replica counts.
            top = max((r["offered_rate"] for r in sel), default=None)
            sc = [r for r in sel if r["offered_rate"] == top]
            if len({r.get("replicas") for r in sc}) > 1:
                scaling(sc, served_key, f"Scaling at {top:,} rps offered: {gl}")

    cluster_compare()
    scaling_percentiles()
    engine_compare("campaign.json")
    for fname, lbl in (("campaign-gw.json", "Praxis gateway"),
                       ("campaign-llmd.json", "llm-d (Envoy ext_proc + IPP)")):
        decision_cost(fname, lbl)

    if knees:
        print("\n\n## Knee summary\n")
        print("| stack / arm | queueing onset | attainment limit | coverage limit | operational knee | served at knee | p50 / p90 / p99 at knee |")
        print("|---|---:|---:|---:|---:|---:|---:|")
        for lbl, b, served_key in knees:
            k = b["knee"]
            onset = f"{b['onset']:,} rps" if b["onset"] else "not reached"
            alim = f"{b['attain_lim']:,} rps" if b["attain_lim"] else "–"
            clm = f"{b['cov_lim']:,} rps" if b.get("cov_lim") else "–"
            if k:
                kstr = f"**{k['offered_rate']:,} rps**"
                served = n(throughput(k, served_key)[0])
                pct = f"{n(k.get('p50_ms'), 1)} / {n(k.get('p90_ms'), 1)} / {n(k.get('p99_ms'), 1)}"
            else:
                kstr, served, pct = "below lowest tested", "–", "–"
            print(f"| {lbl} | {onset} | {alim} | {clm} | {kstr} | {served} | {pct} |")

    # Flat CSV for sharing, one row per arm, union of all keys.
    os.makedirs(f"{R}/raw", exist_ok=True)
    allrows = []
    for fname, label, served_key, _ in STACKS:
        rows = load(fname) or []
        for r in rows:
            r = dict(r)
            r["_source_file"] = fname
            r["_stack_label"] = label
            r["_served_cls_per_sec"] = r.get(served_key)
            r["_throughput_used"], r["_throughput_source"] = throughput(r, served_key)
            r["_attainment_pct"] = attain(r, served_key)
            allrows.append(r)
    for fname, label in RAW_ONLY:
        for r in (load(fname) or []):
            r = dict(r)
            r["_source_file"] = fname
            r["_stack_label"] = label
            r["_throughput_used"] = r.get("gateway_rps")
            r["_throughput_source"] = "client"
            allrows.append(r)
    if not allrows:
        return

    def write_csv(path, rows):
        keys = sorted({k for r in rows for k in r})
        with open(path, "w", newline="") as fh:
            w = csv.DictWriter(fh, fieldnames=keys, extrasaction="ignore")
            w.writeheader()
            for r in rows:
                w.writerow({k: (json.dumps(v) if isinstance(v, (dict, list)) else v)
                            for k, v in r.items()})
        return keys

    # Clear stale per-stack CSVs first. The generator only WRITES csvs for the
    # source files that currently exist, so a csv whose json was later voided
    # (renamed to *-void.json) survived in the shareable bundle and presented
    # retracted data as valid -- campaign-llmd-rr.csv carried the fail-open arm's
    # candle numbers for exactly this reason.
    import glob as _glob
    valid = {f"{R}/raw/{f.replace('.json', '')}.csv" for f, _, _, _ in STACKS}
    valid |= {f"{R}/raw/{f.replace('.json', '')}.csv" for f, _ in RAW_ONLY}
    valid |= {f"{R}/raw/all-arms.csv"}
    for stale in _glob.glob(f"{R}/raw/*.csv"):
        if stale not in valid or not os.path.exists(
                os.path.join(R, os.path.basename(stale).replace(".csv", ".json"))):
            os.remove(stale)
            print(f"removed stale {stale} (no live source json)", file=sys.stderr)

    keys = write_csv(f"{R}/raw/all-arms.csv", allrows)
    print(f"wrote {R}/raw/all-arms.csv ({len(allrows)} arms, {len(keys)} cols)",
          file=sys.stderr)

    # Per-stack CSVs as well as the union. The union is convenient for a
    # spreadsheet but its column set is the union of four schemas, so most cells
    # are empty for any given stack; a per-stack file is what someone actually
    # plots.
    for fname in [f for f, _, _, _ in STACKS] + [f for f, _ in RAW_ONLY]:
        rows = [r for r in allrows if r["_source_file"] == fname]
        if rows:
            out = f"{R}/raw/{fname.replace('.json', '')}.csv"
            write_csv(out, rows)
            print(f"wrote {out} ({len(rows)} arms)", file=sys.stderr)

    # A README so the bundle is self-describing when it leaves this repo.
    with open(f"{R}/raw/README.md", "w") as fh:
        fh.write(RAW_README.format(
            n=len(allrows),
            files="\n".join(
                f"| `{f.replace('.json', '')}.csv` | {l} |"
                for f, l, _, _ in STACKS
                if any(r["_source_file"] == f for r in allrows))))
    print(f"wrote {R}/raw/README.md", file=sys.stderr)


RAW_README = """# Raw benchmark data — llm-d-sc v0.2 cross-stack campaign

{n} arms. One row per arm; an arm is one (stack, listener/engine, replica count,
offered rate) measurement over a 35 s window after a 10 s discarded warmup.

| file | contents |
|---|---|
| `all-arms.csv` | every arm, union of all stack schemas (most cells empty per stack) |
{files}

## Columns that need explaining

| column | meaning |
|---|---|
| `offered_rate` | requests/s the driver was *asked* to generate (open-loop Poisson) |
| `_served_cls_per_sec` | classifications/s counted by the classifier itself |
| `_throughput_used` / `_throughput_source` | the figure used for attainment, and whether it came from the server counter or the client. Baseline-listener arms never call the classifier, so they are necessarily `client`. |
| `_attainment_pct` | served ÷ offered. Below ~95% the stack is not keeping up. |
| `p50_ms` … `p99_ms`, `max_ms` | client-observed end-to-end latency over the measured window |
| `spread_pct` | variation across the four 6 s server-counter samples; high values mean the rate reading is noisy, not that the stack is unstable |
| `unique_texts` | `true` = every request text is unique, so the exact-result cache cannot serve it. `false` = cache-warm control. |
| `run_nonce` | identifies the text sequence an arm sent. Two arms sharing a nonce sent identical texts — the cache-contamination bug this guards against. |
| `body_shape` | `chat` (OpenAI chat-completions) / `classify` (vSR `http_classify`) / `grpc` |
| `per_pod_served` | per-replica classification counts for the arm, where recorded. An uneven split means a pinned client connection, not uneven load. |
| `routed_small` / `routed_large` | tier split from the `X-Tier` response header. **ALL ZERO and unusable for `campaign-llmd*.json`** (finding XS-17): the driver matched the header name case-sensitively and Envoy lowercases it, while Praxis preserves case — so only the Praxis arms counted. Fixed in the driver after those arms were taken. **These two counters include warm-up requests, while `completed` is window-filtered, so `routed_small + routed_large` is normally LARGER than `completed`.** Compute the tier share as `routed_large / (routed_small + routed_large)` — never against `completed`, which gives a nonsense figure (e.g. 794/847 = 94% where the true share is 794/1169 = 68%). |
| `listener` | `ai` = routed semantically; `baseline` = identical chain, static route. The delta is the cost of deciding. |
| `phase` | `knee` (1 replica rate ladder), `scale` (replica sweep), `warmup-discarded` (never recorded) |

## Before using these numbers

Read `../METHOD.md`. In particular: the corpus is a fixed-seed shuffle
(§4.1 explains why position mattered), arms are always-cold by default
(§4.2 explains why that is not pessimism), and the CPU has no AVX512-VNNI or AMX
(§2.1), so the INT8 figures are lower bounds. `../FINDINGS-v02.md` lists the ten
findings with stable IDs.
"""


main()
