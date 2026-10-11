#!/usr/bin/env python3
"""candle vs ONNX vs ONNX+INT8, end to end over gRPC on a real cluster.

Mirrors llm-d-sc-v0.2-benchmarking/harness/campaign3.py: one knob varies per
arm, the driver lives in its own Pod on a different node, warmup is discarded,
and every arm is replicated. It exists because every ONNX number so far is the
embedding path measured IN-PROCESS -- the forward is 99.4% of request latency
(S-080) so it should transfer, but "should" is the assumption this run tests.

THROUGHPUT IS SAMPLED AS A RATE, not computed as a counter delta over an assumed
window. That distinction cost this project a 3.6x overstatement once already:
the window the driver actually ran for is not the window you think it ran for.

Usage: campaign-onnx.py [arms...]   (default: all three)
"""
import json, os, re, statistics, subprocess, sys, time

NS = os.environ.get("BENCH_NS", "user-cnuland")
KCTL = ["oc", "-n", NS]
DEPLOY = "llm-d-sc-onnx"
DRIVER = "sc-driver"
REPS = int(os.environ.get("BENCH_REPS", "3"))
DUR = int(os.environ.get("BENCH_DUR", "30"))
CONC = int(os.environ.get("BENCH_CONC", "64"))
COUNTER = re.compile(r"served=(\d+)")

# One knob differs. Everything else is pinned by the manifest.
ARMS = {
    "candle":     {"LLM_D_SC_DISABLE_ONNX": "1",  "model": "/work/models/cost"},
    "onnx-fp32":  {"LLM_D_SC_DISABLE_ONNX": None, "model": "/work/models/cost"},
    "onnx-int8":  {"LLM_D_SC_DISABLE_ONNX": None, "model": "/work/models/cost-int8"},
}


def sh(a, t=300):
    return subprocess.run(a, capture_output=True, text=True, timeout=t)


def ready_pods():
    out = sh(KCTL + ["get", "endpoints", f"{DEPLOY}-headless", "-o",
                     "jsonpath={.subsets[*].addresses[*].targetRef.name}"]).stdout
    return [x for x in out.split() if x]


def served(pods):
    """Summed served counter across the ready set.

    Summed across ALL pods, never items[0]: a one-pod read under-reports by the
    replica count and makes a healthy deployment look like it is failing open --
    the instrument manufacturing its own headline.
    """
    tot = 0
    for p in pods:
        out = sh(KCTL + ["logs", p, "--tail=200"]).stdout
        m = COUNTER.findall(out)
        if not m:
            return None
        tot += int(m[-1])
    return tot


def sample_rate(pods, window=5, samples=5):
    """classifications/sec as a sampled RATE, with per-window spread reported."""
    rates = []
    prev, t_prev = served(pods), time.time()
    for _ in range(samples):
        time.sleep(window)
        cur, t_cur = served(pods), time.time()
        if prev is None or cur is None:
            return None, None
        rates.append((cur - prev) / (t_cur - t_prev))
        prev, t_prev = cur, t_cur
    mid = sorted(rates)[1:-1] or rates   # drop the extremes
    spread = (max(rates) - min(rates)) / statistics.mean(rates) * 100
    return statistics.mean(mid), round(spread, 1)


def configure(arm):
    env = [{"name": "LLM_D_SC_MODEL_DIR", "value": ARMS[arm]["model"]}]
    dis = ARMS[arm]["LLM_D_SC_DISABLE_ONNX"]
    env.append({"name": "LLM_D_SC_DISABLE_ONNX", "value": dis} if dis
               else {"name": "LLM_D_SC_DISABLE_ONNX", "value": ""})
    patch = {"spec": {"template": {"spec": {"containers": [
        {"name": "llm-d-sc", "env": env}]}}}}
    sh(KCTL + ["patch", "deployment", DEPLOY, "--type", "strategic",
               "-p", json.dumps(patch)])
    sh(KCTL + ["rollout", "status", f"deployment/{DEPLOY}", "--timeout=420s"], t=480)
    # Read the engine back from the RUNNING pod rather than trusting the patch:
    # a silently-skipped ONNX export is indistinguishable from a working one
    # from the outside, which is the failure this project keeps finding.
    for p in ready_pods():
        log = sh(KCTL + ["logs", p, "--tail=200"]).stdout
        m = re.search(r"engine (\S+);", log)
        if m:
            return m.group(1)
    return "unknown"


def drive(arm, rep):
    label = f"{arm}-r{rep}"
    a = KCTL + ["exec", DRIVER, "--", "/work/bin/llm-d-sc-load",
                "--target", f"{DEPLOY}.{NS}.svc.cluster.local:50051",
                "--concurrency", str(CONC), "--duration-secs", str(DUR),
                "--warmup-secs", "8", "--label", label]
    return sh(a, t=DUR + 180)


def main():
    arms = sys.argv[1:] or list(ARMS)
    out = []
    for arm in arms:
        engine = configure(arm)
        print(f"\n=== {arm}: resident engine = {engine} ===", flush=True)
        if arm == "candle" and "candle" not in engine:
            sys.exit(f"ABORT: {arm} arm loaded {engine}; the arms are not what they claim")
        if arm.startswith("onnx") and "onnx" not in engine:
            sys.exit(f"ABORT: {arm} arm loaded {engine}; ONNX did not engage")
        for rep in range(REPS):
            pods = ready_pods()
            proc = subprocess.Popen(
                KCTL + ["exec", DRIVER, "--", "/work/bin/llm-d-sc-load",
                        "--target", f"{DEPLOY}.{NS}.svc.cluster.local:50051",
                        "--concurrency", str(CONC), "--duration-secs", str(DUR),
                        "--warmup-secs", "8", "--label", f"{arm}-r{rep}"],
                stdout=subprocess.PIPE, text=True)
            time.sleep(12)                    # past warmup, into steady state
            rate, spread = sample_rate(pods)
            client = proc.communicate(timeout=DUR + 180)[0]
            try:
                cj = json.loads(client.strip().splitlines()[-1])
            except Exception:
                cj = {}
            row = dict(arm=arm, engine=engine, rep=rep, replicas=len(pods),
                       server_classifications_per_sec=round(rate, 1) if rate else None,
                       spread_pct=spread, **{k: cj.get(k) for k in
                       ("client_throughput_per_sec", "p50_ms", "p90_ms", "p99_ms", "errors")})
            print(json.dumps(row), flush=True)
            out.append(row)
    os.makedirs("bench/results", exist_ok=True)
    with open("bench/results/onnx-campaign.json", "w") as f:
        json.dump(out, f, indent=2)
    print("\nwrote bench/results/onnx-campaign.json")


if __name__ == "__main__":
    main()
