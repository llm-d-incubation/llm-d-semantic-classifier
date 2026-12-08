#!/usr/bin/env python3
"""Does the XS-16 endpoint-pinning defect reproduce on Waldorf?

The defect is architectural: the vSR adapter holds ONE long-lived
`tonic::transport::Channel` to the ClusterIP, and kube-proxy balances at connect
time, so that multiplexed channel pins to a single classifier pod for its whole
life. On ARO this produced per-pod deltas of 12,110/0 at two replicas and
12,104/0/0 at three -- added replicas served exactly zero.

Nothing about that mechanism is hardware-dependent, so it should reproduce here
on different silicon, a different kube-proxy and a different Kubernetes
distribution. If it does, "three independent codebases" stops being arguably
environmental. If it does NOT, the ARO result needs a narrower claim.
"""
import json, re, statistics as st, subprocess, sys, time

NS = "cnuland-dev"
KCTL = ["kubectl", "-n", NS]
DEPLOY, DRIVER = "llm-d-sc-onnx", "onnx-driver"
HEADLESS = DEPLOY + "-headless"
ADAPTER = "vsr-adapter-onnx.cnuland-dev.svc.cluster.local:8080"
RATE, CONC, DUR, WARM = 1500, 256, 35, 10
CORPUS = "/work/corpus-bench.jsonl"
OUT = "bench/results/waldorf-vsr-scaling.json"
COUNTER = re.compile(r"served=(\d+)")


def sh(a, t=700):
    return subprocess.run(a, capture_output=True, text=True, timeout=t)


def pods():
    o = sh(KCTL + ["get", "endpoints", HEADLESS, "-o",
                   "jsonpath={.subsets[*].addresses[*].targetRef.name}"]).stdout
    return [x for x in o.split() if x]


def per_pod(ps):
    out = {}
    for p in ps:
        m = COUNTER.findall(sh(KCTL + ["logs", p, "--tail=250"]).stdout)
        out[p] = int(m[-1]) if m else None
    return out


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
            return None, None
        rates.append((cur - prev) / (tc - tp))
        prev, tp = cur, tc
    mid = sorted(rates)[1:-1] or rates
    return round(st.mean(mid), 1), round(
        (max(rates) - min(rates)) / max(st.mean(rates), 1e-9) * 100, 1)


def scale_to(n):
    """Scale and restart the ADAPTER so its channel re-resolves.

    Without the restart the adapter keeps a channel opened when the pod set was
    different, which confounds "pinned" with "stale". Restarting gives the
    defect its best possible chance to NOT appear -- which is the right way to
    test for it.
    """
    sh(KCTL + ["scale", "deployment", DEPLOY, f"--replicas={n}"])
    sh(KCTL + ["rollout", "status", f"deployment/{DEPLOY}", "--timeout=600s"], t=660)
    for _ in range(80):
        if len(pods()) == n:
            break
        time.sleep(5)
    sh(KCTL + ["rollout", "restart", "deployment/vsr-adapter-onnx"])
    sh(KCTL + ["rollout", "status", "deployment/vsr-adapter-onnx", "--timeout=300s"], t=360)
    time.sleep(10)
    return pods()


def arm(ps, label):
    drain(ps)
    before = per_pod(ps)
    proc = subprocess.Popen(
        KCTL + ["exec", DRIVER, "--", "/work/onnx-bin/llm-d-sc-load",
                "--mode", "http", "--body", "classify",
                "--target", ADAPTER, "--path", "/classify",
                "--concurrency", str(CONC), "--duration-secs", str(DUR),
                "--warmup-secs", str(WARM), "--rate", str(RATE),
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
    return dict(stack="vsr-waldorf", phase="scale", replicas=len(ps), offered_rate=RATE,
                concurrency=CONC, classifier_cls_per_sec=srate, spread_pct=spread,
                adapter_rps=cj.get("client_throughput_per_sec"),
                completed=cj.get("completed"), errors=cj.get("errors"),
                per_pod_served=delta, unique_texts=True, run_nonce=cj.get("run_nonce"),
                mean_ms=cj.get("mean_ms"), p50_ms=cj.get("p50_ms"), p90_ms=cj.get("p90_ms"),
                p95_ms=cj.get("p95_ms"), p99_ms=cj.get("p99_ms"), max_ms=cj.get("max_ms"))


def main():
    rows = []
    for n in (1, 2, 3):
        ps = scale_to(n)
        if len(ps) != n:
            sys.exit(f"ABORT: wanted {n} classifier endpoints, got {len(ps)}")
        print(f"\n### vsr waldorf r={n}: {len(ps)} endpoints, adapter restarted", flush=True)
        arm(ps, f"warm-vsr-r{n}")          # discarded
        row = arm(ps, f"vsr-waldorf-r{n}")
        rows.append(row)
        pp = [v for v in (row["per_pod_served"] or {}).values() if v is not None]
        tot = sum(pp) or 1
        split = ", ".join(f"{v / tot * 100:.0f}%" for v in sorted(pp, reverse=True))
        print(json.dumps(row), flush=True)
        print(f"  per-pod split: {split}"
              + ("   <- PINNED, added replicas served ZERO"
                 if len(pp) > 1 and min(pp) == 0 else ""), flush=True)
        json.dump(rows, open(OUT, "w"), indent=2)
    print(f"\nwrote {OUT}")


main()
