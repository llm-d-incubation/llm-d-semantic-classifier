#!/usr/bin/env python3
"""Routes per second: every routing stack x every engine.

The gap this fills: every gateway campaign in this project ran against
`cost-int8` only, and every engine comparison ran against the DIRECT gRPC path
only. Nothing measured what a routing stack actually delivers when the engine
behind it changes, which is the number you size a deployment with.

"Routes per second" is deliberately NOT the client's request rate. Both gateways
fail open past classifier saturation -- they keep answering 200 while sending
unclassified traffic to the default tier (XS-21/XS-22), so client rps overstates
routing by up to 1.7x. Routes/s here is the CLASSIFIER's own counter delta: the
number of requests that actually received a routing decision.

Two rates per cell:
  ~1.0x the engine's measured direct ceiling -> the usable rate, coverage ~100%
  ~2.0x                                      -> saturated, the hard ceiling
Engine switching reuses campaign-waldorf.configure(), which verifies EVERY
serving pod's model dir rather than trusting the rollout -- llm-d-sc logs
`engine onnxruntime` for both fp32 and INT8, so the directory is the only
distinguishing evidence.
"""
import importlib.util, json, os, re, subprocess, sys, time

spec = importlib.util.spec_from_file_location("cw", "bench/campaign-waldorf.py")
cw = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cw)

NS, KCTL, DRIVER = cw.NS, cw.KCTL, cw.DRIVER
DUR, WARM = 35, 8
CONC = int(os.environ.get("BENCH_CONC", "1024"))
CORPUS = "/work/corpus-bench.jsonl"
OUT = os.environ.get("MATRIX_OUT", "bench/results/waldorf-routes-matrix.json")

# Measured direct ceilings on this cluster (waldorf-campaign.json, 1 replica).
CEIL = {"candle": 249, "onnx": 438, "onnx-int8": 807}

STACKS = {
    "praxis": dict(deploy="praxis-onnx",
                   args=["--mode", "http", "--path", "/v1/chat/completions",
                         "--target", f"praxis-onnx.{NS}.svc.cluster.local:8080"]),
    "llm-d":  dict(deploy="llmd-envoy-onnx",
                   args=["--mode", "http", "--path", "/v1/chat/completions",
                         "--target", f"llmd-envoy-onnx.{NS}.svc.cluster.local:8080"]),
    "vsr":    dict(deploy="vsr-adapter-onnx",
                   args=["--mode", "http", "--body", "classify", "--path", "/classify",
                         "--target", f"vsr-adapter-onnx.{NS}.svc.cluster.local:8080"]),
}


def restart(dep):
    """Fresh gateway channel after an engine swap.

    The classifier pod is replaced by configure(); a gateway holding a
    long-lived gRPC channel to the old pod would otherwise spend the arm
    reconnecting, and the pinning work (XS-16/18/20/22) showed these channels
    are exactly where stale state hides.
    """
    cw.sh(KCTL + ["rollout", "restart", f"deployment/{dep}"])
    cw.sh(KCTL + ["rollout", "status", f"deployment/{dep}", "--timeout=300s"], t=330)



def prime():
    """Make the classifier emit its counter line before anything is measured.

    `served()` parses `served=N` out of the pod log. A pod that has just been
    rolled by configure() has served nothing and logged nothing, so the
    pre-arm read returns None and the whole arm reports a blank routes/s --
    which is exactly what the first run produced.
    """
    subprocess.run(
        KCTL + ["exec", DRIVER, "--", "/work/onnx-bin/llm-d-sc-load",
                "--target", f"{cw.DEPLOY}.{NS}.svc.cluster.local:50051",
                "--concurrency", "4", "--duration-secs", "6", "--warmup-secs", "2",
                "--rate", "20", "--unique", "--corpus", CORPUS, "--label", "prime"],
        capture_output=True, text=True, timeout=200)
    for _ in range(20):
        if cw.served(cw.pods()) is not None:
            return True
        time.sleep(3)
    return False


def arm(engine, stack, rate):
    cfg = STACKS[stack]
    ps = cw.pods()
    cw.drain(ps)
    before, t0 = cw.served(ps), time.time()
    proc = subprocess.Popen(
        KCTL + ["exec", DRIVER, "--", "/work/onnx-bin/llm-d-sc-load", *cfg["args"],
                "--concurrency", str(CONC), "--duration-secs", str(DUR),
                "--warmup-secs", str(WARM), "--rate", str(rate),
                "--unique", "--corpus", CORPUS,
                "--label", f"matrix-{engine}-{stack}-{rate}"],
        stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    try:
        cj = json.loads(proc.communicate(timeout=DUR + 400)[0].strip().splitlines()[-1])
    except Exception as e:
        proc.kill()
        print(f"  !! {engine}/{stack}@{rate} driver failed: {e}", flush=True)
        return None
    wall = time.time() - t0
    after = cw.served(ps)
    routes = ((after - before) / wall) if (before is not None and after is not None) else None
    client = cj.get("client_throughput_per_sec") or 0
    comp, errs = cj.get("completed") or 0, cj.get("errors") or 0
    sm, lg = cj.get("routed_small") or 0, cj.get("routed_large") or 0
    row = dict(engine=engine, stack=stack, offered_rate=rate, concurrency=CONC,
               replicas=len(ps),
               routes_per_sec=round(routes, 1) if routes else None,
               client_rps=round(client, 1),
               coverage_pct=round(100 * routes / client, 1) if (routes and client) else None,
               completed=comp, errors=errs,
               shed_pct=round(100 * errs / max(comp + errs, 1), 1),
               routed_small=sm, routed_large=lg,
               pct_large=round(100 * lg / max(sm + lg, 1), 1),
               mean_ms=cj.get("mean_ms"), p50_ms=cj.get("p50_ms"),
               p90_ms=cj.get("p90_ms"), p99_ms=cj.get("p99_ms"),
               run_nonce=cj.get("run_nonce"))
    if row["routes_per_sec"] is None:
        print(f"  !! {engine}/{stack}@{rate}: classifier counter unreadable, cell dropped",
              flush=True)
        return None
    print(f"  {engine:10s} {stack:7s} offered={rate:5d}  routes/s={row['routes_per_sec'] or 0:7.1f}  "
          f"client={client:7.1f}  cover={row['coverage_pct'] or 0:5.1f}%  "
          f"p50={row['p50_ms'] or 0:7.1f}  shed={row['shed_pct']:4.1f}%", flush=True)
    return row


def main():
    cw.assert_target_is_ours()
    rows = []
    for engine in ("candle", "onnx", "onnx-int8"):
        print(f"--- engine {engine}", flush=True)
        cw.configure(engine, 1)
        if not prime():
            sys.exit(f"{engine}: classifier never emitted a served= line; "
                     f"routes/s would be unmeasurable")
        for dep in {v["deploy"] for v in STACKS.values()}:
            restart(dep)
        for stack in STACKS:
            for rate in (int(CEIL[engine] * 0.7), CEIL[engine] * 2):
                r = arm(engine, stack, rate)
                if r:
                    rows.append(r)
                    json.dump(rows, open(OUT, "w"), indent=2)
    print(f"\nwrote {OUT} ({len(rows)} cells)")


if __name__ == "__main__":
    main()
