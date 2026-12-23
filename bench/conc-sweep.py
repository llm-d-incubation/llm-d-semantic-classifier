#!/usr/bin/env python3
"""Is the single-replica ceiling set by inference, or by connection handling?

Verified scaling came out superlinear on the ONNX arms: one replica tops out at
~150 cls/s but two replicas reach 409.9 (205/replica) and the mixed-fleet defect
(XS-11) only accounted for part of it. Candle shows no such effect.

The hypothesis is that non-inference work competes for the pod's 16-CPU limit.
At one replica every one of the driver's 256 workers holds an HTTP/2 connection
to the SAME pod, so frame processing and tokio IO contend with the 16 inference
workers inside one CFS quota; at two replicas each pod sees half the connections.

The test holds everything constant except the number of driver connections
against ONE replica, at a rate well past the knee so the pod is always
saturated. If the ceiling rises as connections fall, the ceiling is partly
connection handling, and the single-replica knee understates per-replica
capacity. If it is flat, the hypothesis is wrong and the superlinearity is
something else.

Run with the classifier at 1 replica, nothing else driving it.
"""
import json, os, re, statistics, subprocess, sys, time

NS = os.environ.get("BENCH_NS", "scbench")
KCTL = ["oc", "-n", NS]
RATE = int(os.environ.get("SWEEP_RATE", "650"))
DUR = int(os.environ.get("SWEEP_DUR", "35"))
WARM = int(os.environ.get("SWEEP_WARM", "10"))
CONCS = [int(x) for x in os.environ.get("SWEEP_CONCS", "16,32,64,128,256").split(",")]
CORPUS = os.environ.get("BENCH_CORPUS", "/work/corpus-bench.jsonl")
OUT = os.environ.get("SWEEP_OUT", "bench/results/conc-sweep.json")
COUNTER = re.compile(r"served=(\d+)")


def sh(a, t=600):
    return subprocess.run(a, capture_output=True, text=True, timeout=t)


def pods():
    o = sh(KCTL + ["get", "endpoints", "llm-d-sc-headless", "-o",
                   "jsonpath={.subsets[*].addresses[*].targetRef.name}"]).stdout
    return [x for x in o.split() if x]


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


def rate_sample(ps, window=6, n=4):
    rates, prev, tp = [], served(ps), time.time()
    for _ in range(n):
        time.sleep(window)
        cur, tc = served(ps), time.time()
        if prev is None or cur is None:
            return None
        rates.append((cur - prev) / (tc - tp))
        prev, tp = cur, tc
    mid = sorted(rates)[1:-1] or rates
    return round(statistics.mean(mid), 1)


ENGINES = {"candle": ("/local/models/cost", "1"),
           "onnx": ("/local/models/cost", "0"),
           "onnx-int8": ("/local/models/cost-int8", "0")}


def set_engine(engine):
    """Pin the engine under test, verified per pod.

    The first run of this sweep measured whichever engine happened to be
    resident (onnx-int8) while the question it was written for was about onnx
    fp32 and candle. The engine is now an argument, and every serving pod's
    config is checked before any load is applied.
    """
    model, disable = ENGINES[engine]
    want = (model, disable)
    sh(KCTL + ["patch", "deployment", "llm-d-sc", "--type", "strategic", "-p",
               json.dumps({"spec": {"template": {"spec": {"containers": [
                   {"name": "llm-d-sc",
                    "env": [{"name": "LLM_D_SC_MODEL_DIR", "value": model},
                            {"name": "LLM_D_SC_DISABLE_ONNX", "value": disable}]}]}}}})])
    sh(KCTL + ["scale", "deployment", "llm-d-sc", "--replicas=1"])
    sh(KCTL + ["rollout", "status", "deployment/llm-d-sc", "--timeout=600s"], t=660)
    deadline = time.time() + 420
    while time.time() < deadline:
        ps = pods()
        if len(ps) == 1:
            o = sh(KCTL + ["get", "pod", ps[0], "-o", "json"]).stdout
            try:
                env = {e["name"]: e.get("value")
                       for e in json.loads(o)["spec"]["containers"][0].get("env", [])}
            except Exception:
                env = {}
            got = (env.get("LLM_D_SC_MODEL_DIR"), env.get("LLM_D_SC_DISABLE_ONNX"))
            if got == want:
                print(f"# engine verified: {engine} {got}", flush=True)
                return
        time.sleep(5)
    raise SystemExit(f"ABORT: {engine} never settled as {want}")


def main():
    if len(sys.argv) > 1 and sys.argv[1] in ENGINES:
        set_engine(sys.argv[1])
    ps = pods()
    if len(ps) != 1:
        raise SystemExit(f"ABORT: need exactly 1 replica, found {len(ps)}: {ps}")
    o = sh(KCTL + ["get", "pod", ps[0], "-o", "json"]).stdout
    env = {e["name"]: e.get("value")
           for e in json.loads(o)["spec"]["containers"][0].get("env", [])}
    model = env.get("LLM_D_SC_MODEL_DIR")
    print(f"# 1 replica, model_dir={model} disable_onnx={env.get('LLM_D_SC_DISABLE_ONNX')} "
          f"workers={env.get('LLM_D_SC_INFERENCE_WORKERS')} rate={RATE}", flush=True)

    rows = []
    for conc in CONCS:
        drain(pods())
        proc = subprocess.Popen(
            KCTL + ["exec", "sc-driver", "--", "/work/bin/llm-d-sc-load",
                    "--target", f"llm-d-sc.{NS}.svc.cluster.local:50051",
                    "--concurrency", str(conc), "--duration-secs", str(DUR),
                    "--warmup-secs", str(WARM), "--rate", str(RATE),
                    "--unique", "--corpus", CORPUS, "--label", f"conc{conc}"],
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        time.sleep(WARM + 4)
        srate = rate_sample(pods())
        try:
            cj = json.loads(proc.communicate(timeout=DUR + 300)[0].strip().splitlines()[-1])
        except Exception:
            cj = {}
            proc.kill()
        # Little's Law guard: a driver with too few workers cannot offer the
        # rate at all, and its "ceiling" is its own concurrency limit. Recorded
        # so the low-concurrency rows are not misread as a server result.
        mean = cj.get("mean_ms")
        cap = (conc / (mean / 1000.0)) if mean else None
        rows.append(dict(concurrency=conc, offered_rate=RATE,
                         classifier_cls_per_sec=srate,
                         client_rps=cj.get("client_throughput_per_sec"),
                         completed=cj.get("completed"), errors=cj.get("errors"),
                         mean_ms=mean, driver_ceiling_rps=cap,
                         driver_limited=(cap is not None and srate is not None
                                         and srate > 0.9 * cap),
                         p50_ms=cj.get("p50_ms"), p90_ms=cj.get("p90_ms"),
                         p99_ms=cj.get("p99_ms"), classifier_model_dir=model))
        print(json.dumps(rows[-1]), flush=True)
        json.dump(rows, open(OUT, "w"), indent=2)
    print(f"\nwrote {OUT}")


main()
