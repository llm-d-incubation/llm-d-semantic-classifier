#!/usr/bin/env python3
"""vLLM Semantic Router arm: llm-d-sc over the http_classify contract.

Same ladder and method as the other stacks. The adapter is transport-only, so
this isolates what vSR's remote-classifier path costs ON TOP of llm-d-sc: no
endpoint simulators, no routing decision, just POST /classify -> label list.
That makes it the cleanest of the three stacks for reading classifier cost,
because nothing downstream contributes latency.
"""
import json, os, sys, re, statistics, subprocess, time

NS = os.environ.get("BENCH_NS", "cnuland-dev")
KCTL = [os.environ.get("BENCH_KUBECTL", "kubectl"), "-n", NS]
DUR = int(os.environ.get("BENCH_DUR", "35"))
WARM = int(os.environ.get("BENCH_WARM", "8"))
CONC = int(os.environ.get("BENCH_CONC", "1024"))
DEPLOY = os.environ.get("BENCH_DEPLOY", "llm-d-sc-onnx")
ADAPTER = os.environ.get("BENCH_ADAPTER", "vsr-adapter-onnx")
RATES = [int(x) for x in os.environ.get("BENCH_RATES", "50,100,200,300,450,650,900,1300").split(",")]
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

# Output path is overridable. It used to be hardcoded, so every rerun of this
# script -- the cache-warm control, the per-pod scaling arms -- overwrote the
# always-cold ladder, which then had to be rebuilt from vsr.log. Twice. A caller
# that wants a different arm set now sets VSR_OUT instead of juggling files
# around a script that always writes the same name.
OUT = os.environ.get("VSR_OUT", "bench/results/waldorf-vsr.json")

COUNTER = re.compile(r"served=(\d+)")


def sh(a, t=600):
    return subprocess.run(a, capture_output=True, text=True, timeout=t)


def pods():
    o = sh(KCTL + ["get", "endpoints", os.environ.get("BENCH_HEADLESS", "llm-d-sc-onnx-headless"), "-o",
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


def per_pod(ps):
    """Per-pod counters, sampled before and after an arm; the DELTA is the data.

    vSR's pinning claim rested only on flat client-side throughput
    (262.6 -> 265.4 -> 268.3 rps across 1/2/3 replicas) plus a NULL server
    counter, because `served()` returns None when any pod lacks a `served=`
    line and a pod receiving zero traffic never emits one. That is suggestive
    but indirect. llm-d's identical claim has per-pod deltas showing added pods
    served exactly 0; this gives vSR the same grade of evidence.
    """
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
    return (round(statistics.mean(mid), 1),
            round((max(rates) - min(rates)) / max(statistics.mean(rates), 1e-9) * 100, 1))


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


BEST_SERVED = 0.0  # high-water successful throughput seen in this ladder


def arm(rate, replicas):
    ps = pods()
    drain(ps)
    before = per_pod(ps)
    proc = subprocess.Popen(
        KCTL + ["exec", os.environ.get("BENCH_DRIVER", "onnx-driver"), "--", "/work/onnx-bin/llm-d-sc-load", "--mode", "http",
                # vSR's http_classify contract: {"inputs": "<text>"}. Without
                # this the driver sends an OpenAI chat-completions body and the
                # adapter 400s every request -- the arm runs and measures nothing.
                "--body", "classify",
                "--target", f"vsr-adapter-onnx.{NS}.svc.cluster.local:8080", "--path", "/classify",
                "--concurrency", str(CONC), "--duration-secs", str(DUR),
                "--warmup-secs", str(WARM), "--rate", str(rate),
                *UNIQ_ARG, "--corpus", CORPUS, "--label", f"vsr-r{replicas}-{rate}"],
        stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    time.sleep(WARM + 4)
    srate, spread = rate_sample(ps)
    try:
        cj = json.loads(proc.communicate(timeout=DUR + 300)[0].strip().splitlines()[-1])
    except Exception:
        cj = {}
        proc.kill()
    # run_nonce comes from the driver and identifies the text sequence this arm
    # actually sent. Two arms with the same nonce would have sent identical
    # texts, which is exactly the cache-contamination bug this guards against.
    after = per_pod(ps)
    delta = {k: (after.get(k) or 0) - (before.get(k) or 0) for k in after}
    row = dict(per_pod_served=delta, unique_texts=UNIQUE, classifier_model_dir=ENGINE[0], classifier_onnx_off=ENGINE[1], run_nonce=cj.get("run_nonce"), stack="vsr-waldorf", replicas=len(ps), offered_rate=rate,
               classifier_cls_per_sec=srate, spread_pct=spread,
               adapter_rps=cj.get("client_throughput_per_sec"),
               completed=cj.get("completed"), errors=cj.get("errors"),
               mean_ms=cj.get("mean_ms"), p50_ms=cj.get("p50_ms"), p90_ms=cj.get("p90_ms"),
               p95_ms=cj.get("p95_ms"), p99_ms=cj.get("p99_ms"), max_ms=cj.get("max_ms"))
    # Round 1 of this arm recorded 1366 errors / 0 completions at every rate
    # because the driver sent a chat-completions body to an http_classify
    # endpoint. The numbers were all nulls, but nothing STOPPED -- the campaign
    # ran the full ladder and wrote a file of nothing. A failed arm must abort
    # the campaign, not be quietly serialised next to the good ones.
    # Refusals are not automatically a broken arm.
    #
    # llm-d-sc has a BOUNDED inference queue: past capacity it refuses work
    # rather than queueing without limit, and those refusals reach the driver as
    # errors. That is the behaviour being measured here -- it is what separates
    # vSR and the direct path (which shed) from the gateways (which fail open
    # and silently stop classifying, XS-21/XS-22). Aborting on it would discard
    # exactly the arms that prove the point, which is what happened at 900 rps:
    # 26,129 completed, 7,116 refused, killed as "broken".
    #
    # So the guard now fires on a *configuration* fault, which looks different:
    # no completions at all, or errors appearing while the stack is still
    # keeping up with offered load. Once an arm has fallen below the attainment
    # floor it is saturated by construction and refusals are expected; the shed
    # rate is reported alongside the throughput instead (see METHOD.md).
    # Distinguishing shedding from breakage: capacity does not go DOWN.
    #
    # An arm that refuses work because the bounded queue is full still completes
    # at least as much as the best rung below it -- that is what being at
    # capacity means. An arm that is misconfigured completes less AND errors.
    # So the test is successful throughput against the best already achieved in
    # this ladder, not the raw error count.
    global BEST_SERVED
    comp, errs = row["completed"] or 0, row["errors"] or 0
    served_now = comp / DUR if DUR else 0
    shedding_at_capacity = served_now >= 0.90 * BEST_SERVED
    if comp == 0 or (errs > 0.01 * comp and not shedding_at_capacity):
        raise SystemExit(
            f"ABORT: vsr arm rate={rate} reps={row['replicas']} "
            f"completed={comp} errors={errs} served={served_now:.1f}/s vs best "
            f"{BEST_SERVED:.1f}/s -- errors with throughput BELOW a lower rung is "
            f"a broken arm, not shedding"
        )
    print(json.dumps(row), flush=True)
    BEST_SERVED = max(BEST_SERVED, served_now)

    return row



def assert_target_is_ours():
    """Refuse to scale anything but the engine under test.

    The maintainer's standing v0.2 deployment shares this namespace and this
    script scales its target to 2 and 3 replicas.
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
    arm(RATES[0], len(pods()))

    for r in RATES:
        rows.append(arm(r, len(pods())))
        json.dump(rows, open(OUT, "w"), indent=2)
    for reps in (2, 3):
        sh(KCTL + ["scale", "deployment", DEPLOY, f"--replicas={reps}"])
        sh(KCTL + ["rollout", "status", "deployment/" + DEPLOY, "--timeout=600s"], t=660)
        # Restart the adapter so its gRPC channel re-resolves against the new
        # pod set: this gives the pinning defect its best chance NOT to appear,
        # which is the point (XS-18).
        sh(KCTL + ["rollout", "restart", "deployment/" + ADAPTER])
        sh(KCTL + ["rollout", "status", "deployment/" + ADAPTER, "--timeout=300s"], t=330)
        time.sleep(15)
        rows.append(arm(RATES[-1], len(pods())))
        json.dump(rows, open(OUT, "w"), indent=2)
    print(f"\nwrote {OUT}")


main()
