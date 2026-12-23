#!/usr/bin/env python3
"""Driver-headroom sweep: is the Waldorf plateau the stack, or my load driver?

Several Waldorf ceilings sit exactly on concurrency/latency:
  direct  807 rps @ p50 311ms, 256 workers -> 256/0.311 = 824
  vSR     743 rps @ p50 344ms, 256 workers -> 256/0.344 = 744
  praxis  402 rps @ mean ~150ms, 64 workers -> 64/0.150 = 427

That agreement proves nothing on its own. Once a backlogged open-loop driver
saturates, every worker is always busy, so served = concurrency/latency becomes
an IDENTITY -- it holds whether the driver or the stack is the constraint. It is
the same trap already logged twice in METHOD.md; the ratio is not evidence.

The only test that separates them is to change the driver and watch the stack:
hold offered rate far above the plateau, raise concurrency, and see whether
throughput follows.
  throughput rises with concurrency  -> the DRIVER was the ceiling; the old
                                        number is a floor, not a result.
  throughput flat, latency rises     -> the STACK is the ceiling; number stands.
One variable per step, and mean_ms is recorded this time so the arithmetic can
be checked rather than inferred from a p50 that a bimodal backend makes useless.
"""
import json, os, re, statistics, subprocess, sys, time

NS = os.environ.get("BENCH_NS", "cnuland-dev")
KCTL = [os.environ.get("BENCH_KUBECTL", "kubectl"), "-n", NS]
DRIVER = os.environ.get("BENCH_DRIVER", "onnx-driver")
DEPLOY = os.environ.get("BENCH_DEPLOY", "llm-d-sc-onnx")
DUR = int(os.environ.get("BENCH_DUR", "35"))
WARM = int(os.environ.get("BENCH_WARM", "8"))
CORPUS = os.environ.get("BENCH_CORPUS", "/work/corpus-bench.jsonl")
OUT = os.environ.get("SWEEP_OUT", "bench/results/waldorf-conc-sweep.json")

# Offered rate is held far above every observed plateau for all three stacks, so
# the arrival schedule is never the limit and only concurrency varies.
RATE = int(os.environ.get("BENCH_RATE", "4000"))
LEVELS = [int(x) for x in os.environ.get("BENCH_LEVELS", "64,256,512,1024").split(",")]


def sh(c, t=900):
    return subprocess.run(c, capture_output=True, text=True, timeout=t)


def assert_target_is_ours():
    got = sh(KCTL + ["get", "deployment", DEPLOY, "-o",
                     "jsonpath={.metadata.labels.component}"]).stdout.strip()
    if got != "classifier-onnx":
        sys.exit(f"REFUSING to run: deployment '{DEPLOY}' has component label "
                 f"'{got}', expected 'classifier-onnx'")


def pods():
    o = sh(KCTL + ["get", "pods", "-l", f"app={DEPLOY}",
                   "-o", "jsonpath={.items[*].metadata.name}"]).stdout.split()
    return [p for p in o if p]


# Same counter source the campaigns use: the classifier's own cumulative
# `served=` line in its pod log. Deltas only -- raw totals across pods of
# different ages are meaningless.
COUNTER = re.compile(r"served=(\d+)")


def cls_total(ps):
    tot = 0
    for p in ps:
        m = COUNTER.findall(sh(KCTL + ["logs", p, "--tail=250"]).stdout)
        if not m:
            return None
        tot += int(m[-1])
    return tot


STACKS = {
    # name:      (extra driver args, target, needs classifier counter)
    "direct":  (["--target", f"{DEPLOY}.{NS}.svc.cluster.local:50051"], True),
    "praxis":  (["--mode", "http", "--target", f"praxis-onnx.{NS}.svc.cluster.local:8080",
                 "--path", "/v1/chat/completions"], True),
    "vsr":     (["--mode", "http", "--body", "classify",
                 "--target", f"vsr-adapter-onnx.{NS}.svc.cluster.local:8080",
                 "--path", "/classify"], True),
}


def arm(stack, conc):
    args, want_counter = STACKS[stack]
    ps = pods()
    before = cls_total(ps) if want_counter else None
    t0 = time.time()
    proc = subprocess.Popen(
        KCTL + ["exec", DRIVER, "--", "/work/onnx-bin/llm-d-sc-load", *args,
                "--concurrency", str(conc), "--duration-secs", str(DUR),
                "--warmup-secs", str(WARM), "--rate", str(RATE),
                "--unique", "--corpus", CORPUS,
                "--label", f"sweep-{stack}-c{conc}"],
        stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    try:
        cj = json.loads(proc.communicate(timeout=DUR + 400)[0].strip().splitlines()[-1])
    except Exception as e:
        proc.kill()
        cj = {"_error": str(e)}
    after = cls_total(ps) if want_counter else None
    wall = time.time() - t0
    srv = ((after - before) / wall) if (before is not None and after is not None) else None

    mean = cj.get("mean_ms")
    thr = cj.get("client_throughput_per_sec")
    row = dict(stack=stack, replicas=len(ps), concurrency=conc, offered_rate=RATE,
               client_rps=thr, classifier_rps_window=srv,
               completed=cj.get("completed"), errors=cj.get("errors"),
               mean_ms=mean, p50_ms=cj.get("p50_ms"), p90_ms=cj.get("p90_ms"),
               p99_ms=cj.get("p99_ms"), max_ms=cj.get("max_ms"),
               routed_small=cj.get("routed_small"), routed_large=cj.get("routed_large"),
               run_nonce=cj.get("run_nonce"),
               # The identity, recorded so a reader can see it is satisfied in
               # EVERY row and therefore distinguishes nothing by itself.
               littles_law_rps=(conc / (mean / 1000.0)) if mean else None)
    print(f"  {stack:7s} conc={conc:5d} client={thr or 0:8.1f} cls={srv or 0:8.1f} "
          f"mean={mean or 0:7.1f} p50={cj.get('p50_ms') or 0:7.1f} "
          f"p99={cj.get('p99_ms') or 0:8.1f} err={cj.get('errors')}", flush=True)
    return row


def cov(r):
    """Served requests that were actually classified (XS-21)."""
    cls, cli = r.get("classifier_rps_window"), r.get("client_rps")
    return (cls / cli) if (cls and cli) else None


def verdict(rows):
    """Did we find the stack's ceiling, the driver's, or neither?

    Three traps, all hit by real data in this campaign:
      - reading the LAST level scores an overload collapse as a plateau, so the
        BEST level is used;
      - a sub-5% wobble between levels is noise, not collapse;
      - a stack that stops classifying under load reports a huge throughput with
        zero errors (Praxis at conc>=512: 4,010 rps at 18% coverage). That is
        not a capacity at all and must never be returned as one.
    """
    out = []
    for stack in STACKS:
        rs = [r for r in rows if r["stack"] == stack and r["client_rps"]]
        if len(rs) < 2:
            continue
        rs.sort(key=lambda r: r["concurrency"])

        # Arms that stopped routing are disqualified as capacity measurements.
        routed = [r for r in rs if (cov(r) is None or cov(r) >= 0.90)]
        dropped = [r for r in rs if r not in routed]
        if not routed:
            out.append(dict(stack=stack, best_rps=None, best_conc=None,
                            coverage_pct=None, plateaued=False,
                            note="NO VALID ARM: every level fell below 90% decision "
                                 "coverage; this stack stopped classifying under load"))
            continue

        best = max(routed, key=lambda r: r["client_rps"])
        prev = [r for r in routed if r["concurrency"] < best["concurrency"]]
        gain = ((best["client_rps"] - prev[-1]["client_rps"]) / prev[-1]["client_rps"]
                if prev else None)
        top = routed[-1]
        # Within 5% of the peak is the same number.
        fell = (best["client_rps"] - top["client_rps"]) / best["client_rps"] > 0.05
        at_top = best["concurrency"] == top["concurrency"]
        still_climbing = at_top and (gain is None or gain >= 0.05)

        if still_climbing:
            note = ("STILL CLIMBING at the highest valid level -- the DRIVER is "
                    "still the ceiling; this figure is a floor, sweep higher")
        elif fell:
            note = (f"peaked at conc={best['concurrency']} then fell to "
                    f"{top['client_rps']:.0f} rps -- overload collapse past the "
                    f"peak; ceiling is the STACK")
        else:
            note = ("flat across levels -- ceiling is the STACK, and the driver "
                    "has headroom")
        if dropped:
            note += (f" | EXCLUDED {len(dropped)} arm(s) at conc="
                     f"{[d['concurrency'] for d in dropped]} for failing open "
                     f"(coverage {', '.join(f'{cov(d):.0%}' for d in dropped)})")

        out.append(dict(stack=stack, best_rps=best["client_rps"],
                        best_conc=best["concurrency"],
                        coverage_pct=round(100 * (cov(best) or 0), 1),
                        best_shed_pct=round(100 * (best["errors"] or 0) /
                                            max((best["completed"] or 0) + (best["errors"] or 0), 1), 1),
                        last_gain_pct=round(100 * gain, 1) if gain is not None else None,
                        plateaued=not still_climbing, note=note))
    return out


def main():
    assert_target_is_ours()
    sh(KCTL + ["scale", "deployment", DEPLOY, "--replicas=1"])
    sh(KCTL + ["rollout", "status", "deployment/" + DEPLOY, "--timeout=600s"], t=660)
    time.sleep(10)
    print(f"# sweep at offered rate {RATE}, 1 replica, levels {LEVELS}", flush=True)
    rows = []
    for stack in STACKS:
        print(f"--- {stack}", flush=True)
        for c in LEVELS:
            rows.append(arm(stack, c))
            json.dump({"rows": rows, "verdict": verdict(rows)}, open(OUT, "w"), indent=2)
    print("\n=== VERDICT")
    for v in verdict(rows):
        if v["best_rps"] is None:
            print(f"  {v['stack']:7s} {v['note']}")
        else:
            print(f"  {v['stack']:7s} best={v['best_rps']:8.1f} rps @ conc={v['best_conc']} "
                  f"coverage={v['coverage_pct']}% shed={v['best_shed_pct']}%  {v['note']}")


if __name__ == "__main__":
    main()
