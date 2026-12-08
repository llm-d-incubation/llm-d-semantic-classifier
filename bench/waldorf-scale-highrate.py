#!/usr/bin/env python3
"""Waldorf replica scaling at rates that actually SATURATE three replicas.

The first Waldorf scaling pass reused the knee ladder's top rung (1,300 rps) and
that is not past the 3-replica knee on this hardware: INT8 returned 101.6%
attainment at 2 replicas and 100.0% at 3, ONNX fp32 100.7% at 3. Those are
offered-limited arms, so their factors are floors rather than ceilings.

Rates are sized per engine at >=1.6x the measured 3-replica capacity, and
concurrency is raised for the fast engines. The reason is subtle: at saturation
an open-loop driver's own ceiling (concurrency / latency) converges on the
server's capacity, so with too few workers the two are indistinguishable. INT8
at 3 replicas does ~2,420 cls/s, which at 256 workers implies 106 ms and a
driver ceiling of ~2,415 -- identical to the server. 512 workers moves the
driver ceiling to ~4,830 and leaves the gap unambiguous.

512 is used deliberately despite the ARO overload collapse at that count: that
was a 16-core Skylake node, where 512 connections cost more than they bought
(candle lost 27% of throughput). Waldorf is 24c/48t at a much higher clock, and
the r1 control below re-measures each engine at the new concurrency so a
collapse would be visible rather than assumed.
"""
import json, os, re, statistics as st, subprocess, sys, time

NS = "cnuland-dev"
KCTL = ["kubectl", "-n", NS]
DEPLOY, DRIVER = "llm-d-sc-onnx", "onnx-driver"
HEADLESS = DEPLOY + "-headless"
DUR, WARM = 35, 10
CORPUS = "/work/corpus-bench.jsonl"
OUT = "bench/results/waldorf-scale-highrate.json"
COUNTER = re.compile(r"served=(\d+)")

# (model_dir, disable_onnx, offered_rate, client_workers)
ARMS = {
    "candle":    ("/work/onnx-models/cost",      "1", 1000, 256),
    "onnx":      ("/work/onnx-models/cost",      "0", 2000, 384),
    "onnx-int8": ("/work/onnx-models/cost-int8", "0", 3800, 512),
}


def sh(a, t=700):
    return subprocess.run(a, capture_output=True, text=True, timeout=t)


def pods():
    o = sh(KCTL + ["get", "endpoints", HEADLESS, "-o",
                   "jsonpath={.subsets[*].addresses[*].targetRef.name}"]).stdout
    return [x for x in o.split() if x]


def pod_cfg(p):
    o = sh(KCTL + ["get", "pod", p, "-o", "json"]).stdout
    try:
        env = {e["name"]: e.get("value")
               for e in json.loads(o)["spec"]["containers"][0].get("env", [])}
    except Exception:
        return (None, None)
    return (env.get("LLM_D_SC_MODEL_DIR"), env.get("LLM_D_SC_DISABLE_ONNX"))


def guard():
    got = sh(KCTL + ["get", "deployment", DEPLOY, "-o",
                     "jsonpath={.metadata.labels.component}"]).stdout.strip()
    if got != "classifier-onnx":
        sys.exit(f"REFUSING: {DEPLOY} has component label '{got}', expected "
                 f"'classifier-onnx'. This script patches and scales its target.")


def configure(engine, replicas):
    model, dis = ARMS[engine][0], ARMS[engine][1]
    want = (model, dis)
    sh(KCTL + ["patch", "deployment", DEPLOY, "--type", "strategic", "-p",
               json.dumps({"spec": {"template": {"spec": {"containers": [
                   {"name": "llm-d-sc",
                    "env": [{"name": "LLM_D_SC_MODEL_DIR", "value": model},
                            {"name": "LLM_D_SC_DISABLE_ONNX", "value": dis}]}]}}}})])
    # Drain to zero first: a rolling update that also changes replica count can
    # leave a Ready pod of the PREVIOUS engine in the endpoint set.
    sh(KCTL + ["scale", "deployment", DEPLOY, "--replicas=0"])
    for _ in range(80):
        if not pods():
            break
        time.sleep(3)
    sh(KCTL + ["scale", "deployment", DEPLOY, f"--replicas={replicas}"])
    sh(KCTL + ["rollout", "status", f"deployment/{DEPLOY}", "--timeout=600s"], t=660)
    for _ in range(100):
        ps = pods()
        if len(ps) == replicas and all(pod_cfg(p) == want for p in ps):
            return ps
        time.sleep(5)
    sys.exit(f"ABORT: {engine} r={replicas} never settled as {want}; "
             f"pods={[(p, pod_cfg(p)) for p in pods()]}")


def served(ps):
    tot = 0
    for p in ps:
        m = COUNTER.findall(sh(KCTL + ["logs", p, "--tail=250"]).stdout)
        if not m:
            return None
        tot += int(m[-1])
    return tot


def per_pod(ps):
    out = {}
    for p in ps:
        m = COUNTER.findall(sh(KCTL + ["logs", p, "--tail=250"]).stdout)
        out[p] = int(m[-1]) if m else None
    return out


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
    return (round(st.mean(mid), 1),
            round((max(rates) - min(rates)) / max(st.mean(rates), 1e-9) * 100, 1))


def arm(engine, ps, label):
    rate, conc = ARMS[engine][2], ARMS[engine][3]
    drain(ps)
    before = per_pod(ps)
    proc = subprocess.Popen(
        KCTL + ["exec", DRIVER, "--", "/work/onnx-bin/llm-d-sc-load",
                "--target", f"{DEPLOY}.{NS}.svc.cluster.local:50051",
                "--concurrency", str(conc), "--duration-secs", str(DUR),
                "--warmup-secs", str(WARM), "--rate", str(rate),
                "--unique", "--corpus", CORPUS, "--label", label],
        stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    time.sleep(WARM + 4)
    srate, spread = rate_sample(ps)
    try:
        cj = json.loads(proc.communicate(timeout=DUR + 400)[0].strip().splitlines()[-1])
    except Exception:
        cj = {}
        proc.kill()
    after = per_pod(ps)
    delta = {k: (after.get(k) or 0) - (before.get(k) or 0) for k in after}
    mean = cj.get("mean_ms")
    dcap = (conc / (mean / 1000.0)) if mean else None
    att = (srate / rate * 100) if srate else None
    return dict(phase="scale", engine_arm=engine, replicas=len(ps), offered_rate=rate,
                concurrency=conc, server_cls_per_sec=srate, spread_pct=spread,
                client_rps=cj.get("client_throughput_per_sec"),
                completed=cj.get("completed"), errors=cj.get("errors"),
                mean_ms=mean, driver_ceiling_rps=dcap,
                attainment_pct=(round(att, 1) if att else None),
                saturated=(att is not None and att < 90),
                driver_headroom_ratio=(round(dcap / srate, 2) if (dcap and srate) else None),
                per_pod_served=delta, unique_texts=True, run_nonce=cj.get("run_nonce"),
                classifier_model_dir=ARMS[engine][0],
                p50_ms=cj.get("p50_ms"), p90_ms=cj.get("p90_ms"),
                p95_ms=cj.get("p95_ms"), p99_ms=cj.get("p99_ms"), max_ms=cj.get("max_ms"))


def main():
    guard()
    engines = [a for a in sys.argv[1:] if not a.startswith("-")] or list(ARMS)
    rows = []
    if os.path.exists(OUT):
        rows = json.load(open(OUT))
    for e in engines:
        for reps in (1, 2, 3):
            ps = configure(e, reps)
            print(f"\n### {e} r={reps} @ {ARMS[e][2]} rps, {ARMS[e][3]} workers: "
                  f"{len(ps)} pods verified", flush=True)
            arm(e, ps, f"warm-{e}-r{reps}")          # discarded
            row = arm(e, ps, f"hr-{e}-r{reps}")
            rows = [r for r in rows if not (r["engine_arm"] == e
                                            and r["replicas"] == reps)] + [row]
            print(json.dumps(row), flush=True)
            if not row["saturated"]:
                print(f"  NOTE: attainment {row['attainment_pct']}% — still "
                      f"offered-limited, this is a FLOOR not a ceiling", flush=True)
            if row["driver_headroom_ratio"] and row["driver_headroom_ratio"] < 1.2:
                print(f"  WARNING: driver headroom only "
                      f"{row['driver_headroom_ratio']}x — raise concurrency", flush=True)
            json.dump(rows, open(OUT, "w"), indent=2)
    print(f"\nwrote {OUT}")


main()
