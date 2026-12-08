#!/usr/bin/env python3
"""llm-d arm: Envoy ext_proc -> Inference Payload Processor -> llm-d-sc.

Structure is deliberately identical to campaign-gw.py so the two gateways are
read side by side:
  :8080 ai       -> ext_proc calls IPP, IPP scores via llm-d-sc, Envoy re-routes
  :8081 baseline -> same Envoy, same upstreams, NO ext_proc filter, static route

The :8080 - :8081 delta is the cost of deciding semantically through the ext_proc
contract. It is reported with the routed_small/routed_large split, because the
delta conflates the classification round trip with the fact that semantic routing
deliberately sends some traffic to the slower tier.

CONC is 256, not the 64 the first Praxis ladder used. With 64 workers and a mean
latency near 125ms, Little's Law caps the driver at ~508 rps, which silently
became the measurement at the top of the ladder. 256 workers moves that ceiling
to ~2000 rps, well clear of anything these stacks reach.
"""
import json, os, re, statistics, subprocess, sys, time

NS = os.environ.get("BENCH_NS", "cnuland-dev")
KCTL = [os.environ.get("BENCH_KUBECTL", "kubectl"), "-n", NS]
DRIVER = os.environ.get("BENCH_DRIVER", "onnx-driver")
DEPLOY = os.environ.get("BENCH_DEPLOY", "llm-d-sc-onnx")
DUR = int(os.environ.get("BENCH_DUR", "35"))
WARM = int(os.environ.get("BENCH_WARM", "8"))
CONC = int(os.environ.get("BENCH_CONC", "256"))
RATES = [int(x) for x in os.environ.get("BENCH_RATES", "50,100,200,300,450,650,900,1300").split(",")]
OUT = os.environ.get("LLMD_OUT", "bench/results/waldorf-llmd.json")
# The frozen benchmark corpus.
#
# /work/corpus.jsonl is NOT shuffled -- it is length-stratified by position.
# Measured over 3000-row windows: mean text length is 539 chars at offset 0,
# 1353 at 50k, 1628 at 120k and 1718 at 190k, and the median goes 77 -> 582.
# Classification cost tracks token count up to the model's sequence cap, so the
# slice you read IS most of the workload definition.
#
# Two defects followed from that. campaign.py drew a per-arm offset from
# `hash(label) % 190000`, which (a) gave every rung of the rate ladder a
# different workload, so the ladder confounded offered rate with input size,
# and (b) is not even reproducible, because Python randomises string hashes per
# process. The gateway and vSR campaigns meanwhile pinned offset 0, the
# shortest texts in the file, so their numbers were comparable to each other
# but not to the direct arm and not representative of the corpus.
#
# corpus-bench.jsonl is a deterministic (fixed-seed) shuffle of the whole file,
# read from offset 0 by every arm of every stack. One workload definition, the
# same for all of them, representing the real length mixture.
CORPUS = os.environ.get("BENCH_CORPUS", "/work/corpus-bench.jsonl")

# Always-cold by default.
#
# llm-d-sc runs with LLM_D_SC_CACHE=exact, and the driver reuses corpus indices
# across arms, so without --unique a rate ladder measures a progressively warmer
# cache as well as a progressively heavier load -- a bias that grows along the
# ladder and pushes the apparent knee later and softer. Verified on an idle
# classifier against one identical 250-char corpus: p50 1.73ms cache-warm vs
# 11.46ms always-cold, a 6.6x gap, larger than most effects being resolved here.
#
# BENCH_UNIQUE=0 runs the cache-warm variant deliberately, as its own arm. The
# gap between the two IS the cache's value; neither number alone is the answer.
UNIQUE = os.environ.get("BENCH_UNIQUE", "1") not in ("0", "false", "no", "")
UNIQ_ARG = ["--unique"] if UNIQUE else []

COUNTER = re.compile(r"served=(\d+)")


def sh(a, t=600):
    return subprocess.run(a, capture_output=True, text=True, timeout=t)


def pods():
    o = sh(KCTL + ["get", "endpoints", os.environ.get("BENCH_HEADLESS", "llm-d-sc-onnx-headless"), "-o",
                   "jsonpath={.subsets[*].addresses[*].targetRef.name}"]).stdout
    return [x for x in o.split() if x]


def served(ps):
    """Total classifications served, summed over classifier pods.

    Read from the classifier's own counter rather than inferred from the client,
    because the whole point of the scaling arms is to see whether the work
    actually spread -- and a client-side number cannot tell you that.
    """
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
    """Wait until the classifier counter stops moving.

    Without this, an arm starts while the previous arm's backlog is still
    draining and inherits its queue: measured p50 went 1.2 -> 443 -> 32 -> 631ms
    across four arms that differed only in running order.
    """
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
    sp = round((max(rates) - min(rates)) / max(statistics.mean(rates), 1e-9) * 100, 1)
    return round(statistics.mean(mid), 1), sp


ENGINE = (None, None)


def resident_engine():
    """(model_dir, disable_onnx) of the classifier these arms will measure.

    The gateway campaigns never patch the classifier's env -- they only scale
    replicas -- so they inherit whatever engine the direct campaign left
    resident, which is `onnx-int8`, the last engine in its scale phase. That is
    the right choice (the fastest classifier makes the DATA PLANE the
    bottleneck, which is what these arms isolate) but it must be recorded
    rather than inferred, so it is stamped into every row.

    Scaling alone changes no pod template, so there is only ever one
    ReplicaSet and these arms cannot hit the mixed-fleet defect (XS-11).
    """
    ps = pods()
    if not ps:
        return (None, None)
    o = sh(KCTL + ["get", "pod", ps[0], "-o", "json"]).stdout
    try:
        env = {e["name"]: e.get("value")
               for e in json.loads(o)["spec"]["containers"][0].get("env", [])}
    except Exception:
        return (None, None)
    return (env.get("LLM_D_SC_MODEL_DIR"), env.get("LLM_D_SC_DISABLE_ONNX"))


def arm(listener, port, rate, replicas):
    ps = pods()
    drain(ps)
    before = per_pod(ps)
    label = f"llmd-{listener}-r{replicas}-rate{rate}"
    proc = subprocess.Popen(
        KCTL + ["exec", DRIVER, "--", "/work/onnx-bin/llm-d-sc-load", "--mode", "http",
                "--target", f"llmd-envoy-onnx.{NS}.svc.cluster.local:{port}",
                "--path", "/v1/chat/completions",
                "--concurrency", str(CONC), "--duration-secs", str(DUR),
                "--warmup-secs", str(WARM), "--rate", str(rate),
                *UNIQ_ARG, "--corpus", CORPUS, "--label", label],
        stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    time.sleep(WARM + 4)
    srate, spread = rate_sample(ps) if listener == "ai" else (None, None)
    try:
        cj = json.loads(proc.communicate(timeout=DUR + 300)[0].strip().splitlines()[-1])
    except Exception:
        cj = {}
        proc.kill()
    after = per_pod(ps)
    # Per-pod deltas, so a pinned channel is visible in the raw data rather than
    # inferred from flat aggregate throughput.
    delta = {k: (after.get(k) or 0) - (before.get(k) or 0) for k in after}
    # run_nonce comes from the driver and identifies the text sequence this arm
    # actually sent. Two arms with the same nonce would have sent identical
    # texts, which is exactly the cache-contamination bug this guards against.
    row = dict(unique_texts=UNIQUE, classifier_model_dir=ENGINE[0], classifier_onnx_off=ENGINE[1], run_nonce=cj.get("run_nonce"), stack="llmd-waldorf", listener=listener, replicas=replicas, offered_rate=rate,
               classifier_cls_per_sec=srate, spread_pct=spread,
               gateway_rps=cj.get("client_throughput_per_sec"),
               completed=cj.get("completed"), errors=cj.get("errors"),
               routed_small=cj.get("routed_small"), routed_large=cj.get("routed_large"),
               per_pod_served=delta,
               mean_ms=cj.get("mean_ms"), p50_ms=cj.get("p50_ms"), p90_ms=cj.get("p90_ms"),
               p95_ms=cj.get("p95_ms"), p99_ms=cj.get("p99_ms"), max_ms=cj.get("max_ms"))
    comp, errs = row["completed"] or 0, row["errors"] or 0
    if comp == 0 or errs > 0.01 * comp:
        raise SystemExit(f"ABORT: llmd {listener} rate={rate} reps={replicas} "
                         f"completed={comp} errors={errs} -- fix the arm, do not record it")
    print(json.dumps(row), flush=True)
    return row



def assert_target_is_ours():
    """Refuse to scale anything that is not the engine under test.

    This cluster also runs the maintainer's standing v0.2 deployment in the same
    namespace, and this script scales its target to 2 and 3 replicas. A wrong
    BENCH_DEPLOY would silently resize someone else's running service, so the
    target must carry the label only our deployment carries.
    """
    got = sh(KCTL + ["get", "deployment", DEPLOY, "-o",
                     "jsonpath={.metadata.labels.component}"]).stdout.strip()
    if got != "classifier-onnx":
        sys.exit(f"REFUSING to run: deployment '{DEPLOY}' has component label "
                 f"'{got}', expected 'classifier-onnx'")

def main():
    assert_target_is_ours()
    global ENGINE
    ENGINE = resident_engine()
    print(f"# classifier under test: model_dir={ENGINE[0]} disable_onnx={ENGINE[1]}", flush=True)
    rows = []
    # Throwaway first arm, not recorded: the first load a freshly rolled-out
    # replica sees pays page-cache, allocator and ONNX-session-build costs that
    # have nothing to do with offered rate, and it lands on the cheapest rung of
    # the ladder where it is most misleading.
    arm("ai", 8080, RATES[0], 1)

    for listener, port in (("ai", 8080), ("baseline", 8081)):
        for r in RATES:
            rows.append(arm(listener, port, r, len(pods())))
            json.dump(rows, open(OUT, "w"), indent=2)
    # Scaling on the semantic listener only; the static one never touches the
    # classifier, so replica count cannot move it.
    over = RATES[-1]
    for reps in (2, 3):
        sh(KCTL + ["scale", "deployment", DEPLOY, f"--replicas={reps}"])
        sh(KCTL + ["rollout", "status", "deployment/" + DEPLOY, "--timeout=600s"], t=660)
        time.sleep(15)
        rows.append(arm("ai", 8080, over, len(pods())))
        json.dump(rows, open(OUT, "w"), indent=2)
    print(f"\nwrote {OUT}")


if __name__ == "__main__":
    main()
