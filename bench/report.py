#!/usr/bin/env python3
"""Turn campaign.json into the report tables, matching the v0.2 round-3 format.

Knee definition, stated so it is arguable rather than asserted: the knee is the
highest offered rate at which the server still keeps up -- served throughput
within 5% of offered -- AND p99 has not yet departed from its unloaded value by
more than 3x. Past it, additional offered load buys no throughput and only
queueing. Reporting a single "max throughput" without the knee hides the fact
that the last stable point is often far below the peak.
"""
import json, sys

rows = json.load(open(sys.argv[1] if len(sys.argv) > 1 else "results/campaign.json"))
knee = [r for r in rows if r.get("phase") == "knee"]
scale = [r for r in rows if r.get("phase") == "scale"]
engines = sorted({r["engine_arm"] for r in rows})

def f(x, p=1):
    return "-" if x is None else f"{x:,.{p}f}"

print("# llm-d-sc benchmark campaign\n")
for e in engines:
    rs = sorted([r for r in knee if r["engine_arm"] == e], key=lambda r: r["offered_rate"])
    if not rs:
        continue
    base_p99 = next((r["p99_ms"] for r in rs if r.get("p99_ms")), None)
    print(f"\n## Knee sweep — {e} (1 replica)\n")
    print("| offered rps | served cls/s | attain | spread | p50 ms | p90 ms | p95 ms | p99 ms | max ms | errors |")
    print("|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|")
    kneepoint = None
    for r in rs:
        att = (r["server_cls_per_sec"] / r["offered_rate"] * 100
               if r.get("server_cls_per_sec") and r["offered_rate"] else None)
        stable = (att is not None and att >= 95.0 and base_p99
                  and r.get("p99_ms") and r["p99_ms"] <= base_p99 * 3)
        if stable:
            kneepoint = r
        mark = "" if stable else "  ⚠"
        print(f"| {r['offered_rate']:,}{mark} | {f(r['server_cls_per_sec'])} | "
              f"{f(att)}% | {f(r.get('spread_pct'))}% | {f(r.get('p50_ms'),2)} | "
              f"{f(r.get('p90_ms'),2)} | {f(r.get('p95_ms'),2)} | {f(r.get('p99_ms'),2)} | "
              f"{f(r.get('max_ms'),2)} | {r.get('errors','-')} |")
    peak = max((r["server_cls_per_sec"] or 0) for r in rs)
    if kneepoint:
        print(f"\n**Knee: {kneepoint['offered_rate']:,} rps** — last rate holding ≥95% "
              f"attainment with p99 within 3× of unloaded "
              f"({f(kneepoint.get('p99_ms'),2)} ms). Peak served: {f(peak)} cls/s. "
              f"Rows marked ⚠ are past the knee: offered load buys queueing, not throughput.")
    else:
        print(f"\n**No stable knee found** — saturated at or below the lowest rate tested. "
              f"Peak served: {f(peak)} cls/s.")

if scale:
    print("\n\n## Horizontal scaling\n")
    print("| engine | replicas | offered rps | served cls/s | factor | per replica | p50 ms | p99 ms |")
    print("|---|---:|---:|---:|---:|---:|---:|---:|")
    for e in engines:
        rs = [r for r in knee if r["engine_arm"] == e and r["replicas"] == 1]
        base = max((r["server_cls_per_sec"] or 0) for r in rs) if rs else None
        for r in sorted([x for x in scale if x["engine_arm"] == e], key=lambda x: x["replicas"]):
            fac = (r["server_cls_per_sec"] / base) if base and r.get("server_cls_per_sec") else None
            per = (r["server_cls_per_sec"] / r["replicas"]) if r.get("server_cls_per_sec") else None
            print(f"| {e} | {r['replicas']} | {r['offered_rate']:,} | "
                  f"{f(r['server_cls_per_sec'])} | {f(fac,2)}× | {f(per)} | "
                  f"{f(r.get('p50_ms'),2)} | {f(r.get('p99_ms'),2)} |")

print("\n\n## Engine comparison at peak (1 replica)\n")
print("| engine | peak served cls/s | vs candle |")
print("|---|---:|---:|")
peaks = {}
for e in engines:
    rs = [r for r in knee if r["engine_arm"] == e]
    if rs:
        peaks[e] = max((r["server_cls_per_sec"] or 0) for r in rs)
cb = peaks.get("candle")
for e, p in peaks.items():
    print(f"| {e} | {f(p)} | {f(p/cb,2)+'×' if cb else '-'} |")
