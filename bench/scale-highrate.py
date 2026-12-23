#!/usr/bin/env python3
"""Replica scaling measured at a rate past the MULTI-replica knee.

The main campaign's scale arms reuse the top rung of the single-replica ladder
(650 rps), chosen to be comfortably past the single-replica knee. It is not past
the knee of a 2- or 3-replica fleet, so those arms measure ATTAINMENT rather
than a ceiling:

    onnx fp32, 650 rps offered:
      1 replica  152.5 cls/s   23% attained  <- ceiling
      2 replicas 409.9 cls/s   63% attained  <- ceiling
      3 replicas 629.5 cls/s   97% attained  <- NOT a ceiling, offered-limited

and for onnx-int8 (270.9 cls/s at one replica) a 3-replica fleet has roughly
810+ cls/s of capacity against 650 offered, so BOTH of its scale arms would be
offered-limited and show nothing about the ceiling at all.

This runs the replica sweep at a rate chosen per engine to exceed 3x the
single-replica ceiling with headroom, so every arm is saturated and every number
is a ceiling. Driver concurrency is checked against Little's Law per arm, since
a driver that cannot offer the rate would silently become the measurement.
"""
import json, os, re, statistics, subprocess, sys, time

NS = os.environ.get("BENCH_NS", "scbench")
KCTL = ["oc", "-n", NS]
DEPLOY = "llm-d-sc"
DUR = int(os.environ.get("BENCH_DUR", "35"))
WARM = int(os.environ.get("BENCH_WARM", "10"))
# 256, not 512. 512 was chosen to keep Little's Law from capping the driver at
# the higher rates, and it overshot into OVERLOAD COLLAPSE: candle at 1 replica
# served 81.7 cls/s with 512 workers against 112-115 in the 256-worker knee
# ladder -- same engine, same replica count, 27% WORSE throughput, with mean
# latency at 3.0 s. 512 connections on a 16-CPU pod cost context switches,
# memory and cache pressure that come out of the inference budget.
#
# 256 is sufficient for these rates: INT8 at 3 replicas (~800 cls/s) implies
# ~320 ms latency, so 256 workers cap the driver near 800 rps, above anything
# measured here. It also keeps these arms comparable to the knee ladders, which
# ran at 256.
CONC = int(os.environ.get("BENCH_CONC", "256"))
CORPUS = os.environ.get("BENCH_CORPUS", "/work/corpus-bench.jsonl")
OUT = "bench/results/scale-highrate.json"
COUNTER = re.compile(r"served=(\d+)")

# Offered rate per engine: >= 3x the measured single-replica ceiling, with
# headroom, so a 3-replica fleet is still saturated.
#   candle 114.6 -> 600 (5.2x)   onnx 152.5 -> 900 (5.9x)   int8 270.9 -> 1500 (5.5x)
RATES = {"candle": 600, "onnx": 900, "onnx-int8": 1500}
ENGINES = {
    "candle":    ("/local/models/cost",      "1"),
    "onnx":      ("/local/models/cost",      ""),
    "onnx-int8": ("/local/models/cost-int8", ""),
}


def sh(a, t=700):
    return subprocess.run(a, capture_output=True, text=True, timeout=t)


def pods():
    o = sh(KCTL + ["get", "endpoints", "llm-d-sc-headless", "-o",
                   "jsonpath={.subsets[*].addresses[*].targetRef.name}"]).stdout
    return [x for x in o.split() if x]


def pod_config(pod):
    o = sh(KCTL + ["get", "pod", pod, "-o", "json"]).stdout
    try:
        env = {e["name"]: e.get("value")
               for e in json.loads(o)["spec"]["containers"][0].get("env", [])}
    except Exception:
        return (None, None)
    return (env.get("LLM_D_SC_MODEL_DIR"), env.get("LLM_D_SC_DISABLE_ONNX"))


def configure(engine, replicas):
    """Patch, scale, and verify EVERY serving pod matches the request (XS-11)."""
    model, disable = ENGINES[engine]
    want = (model, disable if disable else "0")
    sh(KCTL + ["patch", "deployment", DEPLOY, "--type", "strategic", "-p",
               json.dumps({"spec": {"template": {"spec": {"containers": [
                   {"name": "llm-d-sc",
                    "env": [{"name": "LLM_D_SC_MODEL_DIR", "value": want[0]},
                            {"name": "LLM_D_SC_DISABLE_ONNX", "value": want[1]}]}]}}}})])
    sh(KCTL + ["scale", "deployment", DEPLOY, f"--replicas={replicas}"])
    sh(KCTL + ["rollout", "status", f"deployment/{DEPLOY}", "--timeout=600s"], t=660)
    deadline = time.time() + 420
    while time.time() < deadline:
        ps = pods()
        if len(ps) == replicas and all(pod_config(p) == want for p in ps):
            return ps
        time.sleep(5)
    sys.exit(f"ABORT: {engine} r={replicas} never settled as {want}; "
             f"pods={[(p, pod_config(p)) for p in pods()]}")


def served(ps):
    tot = 0
    for p in ps:
        m = COUNTER.findall(sh(KCTL + ["logs", p, "--tail=250"]).stdout)
        if not m:
            return None
        tot += int(m[-1])
    return tot


def drain(ps, quiet=6, timeout=180):
    t0, last, stable = time.time(), served(ps), 0
    while time.time() - t0 < timeout:
        time.sleep(3)
        cur = served(ps)
        if cur is not None and cur == last:
            stable += 3
            if stable >= quiet:
                return
        else:
            stable = 0
        last = cur


def per_pod(ps):
    out = {}
    for p in ps:
        m = COUNTER.findall(sh(KCTL + ["logs", p, "--tail=250"]).stdout)
        out[p] = int(m[-1]) if m else None
    return out


def rate_sample(ps, window=6, n=4):
    rates, prev, tp = [], served(ps), time.time()
    for _ in range(n):
        time.sleep(window)
        cur, tc = served(ps), time.time()
        if prev is None or cur is None:
            return None, None
        rates.append((cur - prev) / (tc - tp))
        prev, tp = cur, tc
    mid = sorted(rates)[1:-1] or rates
    return (round(statistics.mean(mid), 1),
            round((max(rates) - min(rates)) / max(statistics.mean(rates), 1e-9) * 100, 1))


def arm(engine, ps, rate, label):
    drain(ps)
    before = per_pod(ps)
    proc = subprocess.Popen(
        KCTL + ["exec", "sc-driver", "--", "/work/bin/llm-d-sc-load",
                "--target", f"{DEPLOY}.{NS}.svc.cluster.local:50051",
                "--concurrency", str(CONC), "--duration-secs", str(DUR),
                "--warmup-secs", str(WARM), "--rate", str(rate),
                "--unique", "--corpus", CORPUS, "--label", label],
        stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    time.sleep(WARM + 4)
    srate, spread = rate_sample(ps)
    try:
        cj = json.loads(proc.communicate(timeout=DUR + 300)[0].strip().splitlines()[-1])
    except Exception:
        cj = {}
        proc.kill()
    after = per_pod(ps)
    delta = {k: (after.get(k) or 0) - (before.get(k) or 0) for k in after}
    mean = cj.get("mean_ms")
    cap = (CONC / (mean / 1000.0)) if mean else None
    # phase="scale" matters for the report: without it these rows default to
    # the knee bucket, and the 1-replica arm becomes a one-point "knee ladder"
    # that emits an operational knee derived from a single measurement. These
    # arms are a replica sweep at a fixed rate, not a rate ladder.
    return dict(phase="scale", engine_arm=engine, replicas=len(ps), offered_rate=rate,
                server_cls_per_sec=srate, spread_pct=spread,
                client_rps=cj.get("client_throughput_per_sec"),
                completed=cj.get("completed"), errors=cj.get("errors"),
                mean_ms=mean, driver_ceiling_rps=cap,
                driver_limited=(cap is not None and srate is not None and srate > 0.9 * cap),
                attainment_pct=(round(srate / rate * 100, 1) if srate else None),
                saturated=(srate is not None and srate < 0.9 * rate),
                per_pod_served=delta, unique_texts=True, run_nonce=cj.get("run_nonce"),
                classifier_model_dir=ENGINES[engine][0],
                p50_ms=cj.get("p50_ms"), p90_ms=cj.get("p90_ms"),
                p95_ms=cj.get("p95_ms"), p99_ms=cj.get("p99_ms"), max_ms=cj.get("max_ms"))


def main():
    engines = [a for a in sys.argv[1:] if not a.startswith("--")] or list(ENGINES)
    rows = []
    for e in engines:
        rate = RATES[e]
        for reps in (1, 2, 3):
            ps = configure(e, reps)
            print(f"\n### {e} r={reps} @ {rate} rps: {len(ps)} pods verified", flush=True)
            arm(e, ps, rate, f"warmup-{e}-r{reps}")        # discarded
            row = arm(e, ps, rate, f"hr-{e}-r{reps}")
            rows.append(row)
            print(json.dumps(row), flush=True)
            if not row["saturated"]:
                print(f"  NOTE: attainment {row['attainment_pct']}% -- this arm is "
                      f"offered-limited, so it is a FLOOR on the ceiling, not the ceiling",
                      flush=True)
            if row["driver_limited"]:
                print(f"  WARNING: driver-limited (Little's Law cap "
                      f"{row['driver_ceiling_rps']:.0f} rps) -- raise BENCH_CONC", flush=True)
            json.dump(rows, open(OUT, "w"), indent=2)
    print(f"\nwrote {OUT}")


main()
