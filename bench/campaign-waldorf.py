#!/usr/bin/env python3
"""llm-d-sc benchmark campaign: knees, scaling, percentiles, per engine.

Mirrors llm-d-sc-v0.2-benchmarking/harness/campaign3.py so results are
comparable to the v0.2 datasheet rather than to a freshly invented setup.

PHASE A  knee sweep   1 replica, offered rate ramped until throughput plateaus
                      and p99 departs. The knee is where the server stops
                      keeping up, and it can only be found OPEN-LOOP: a
                      closed-loop driver backs off exactly when the server
                      slows, so offered load is defined by the server's own
                      latency and saturation never appears.
PHASE B  scaling      replicas 1/2/4 at a fixed over-knee rate.

Throughput is the SERVER's counter sampled as a RATE. A counter delta over an
ASSUMED window overstated throughput by up to 3.6x earlier in this project.
Latency percentiles are the CLIENT's, nearest-rank, as v0.2 used.
"""
import json, os, re, statistics, subprocess, sys, time

NS = os.environ.get("BENCH_NS", "cnuland-dev")
KCTL = [os.environ.get("BENCH_KUBECTL", "kubectl"), "-n", NS]
# Explicit, not derived. This script was produced from campaign.py by regex
# substitution and the pattern missed this tuple assignment, so DEPLOY still
# pointed at the STANDING v0.2 deployment: configure() patched its model dir,
# added DISABLE_ONNX=1 and scaled it 4 -> 1 before the engine read-back aborted.
# A deployment name appears in more than one syntactic form; deriving it is not
# safe. The guard below refuses to touch anything this bench did not create.
DEPLOY = os.environ.get("BENCH_DEPLOY", "llm-d-sc-onnx")
DRIVER = os.environ.get("BENCH_DRIVER", "onnx-driver")
HEADLESS = os.environ.get("BENCH_HEADLESS", DEPLOY + "-headless")
DUR = int(os.environ.get("BENCH_DUR", "35"))
WARM = int(os.environ.get("BENCH_WARM", "10"))
# 64, not more: the driver spawns a tokio runtime per gRPC client and 128+
# hangs on connection setup. 64 workers at the measured latency still offer
# far more than this target admits, so it does not cap any arm.
# 256, not 64. Little's Law caps an open-loop driver at concurrency / mean
# latency, and the candle arm's p50 is ~85ms on this corpus: 64 workers would
# cap the driver at ~753 rps against a ladder whose top rung is 650, so the top
# arms would have measured the DRIVER, not the classifier. That is the same
# defect that previously made replica scaling look flat (64 workers / 126ms =
# 508 rps vs 495.9 observed). 256 workers moves the ceiling to ~3,000 rps.
CONC = int(os.environ.get("BENCH_CONC", "256"))
# Results file. The previous value was "/work/results", a leftover in-pod path
# that nothing read; the campaign wrote its JSON via a hardcoded literal. Phase
# re-runs need one authoritative name, so it is this.
OUT = os.environ.get("CAMPAIGN_OUT", "bench/results/waldorf-campaign.json")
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

# Waldorf model paths: staged from ARO byte-for-byte onto the shared PVC, so
# the weights, tokenizer and anchors are identical to the ARO campaign's. Only
# the CPU differs (EPYC 9274F Zen 4 WITH avx512_vnni, vs Xeon 8171M Skylake-SP
# WITHOUT it), which is the whole point of this run.
ENGINES = {
    "candle":    ("/work/onnx-models/cost",      "1"),
    "onnx":      ("/work/onnx-models/cost",      ""),
    "onnx-int8": ("/work/onnx-models/cost-int8", ""),
}
KNEE_RATES = [int(x) for x in os.environ.get(
    "BENCH_RATES", "40,80,120,160,200,280,400,600,900,1300").split(",")]


def sh(a, t=600):
    return subprocess.run(a, capture_output=True, text=True, timeout=t)


def pods():
    o = sh(KCTL + ["get", "endpoints", HEADLESS, "-o",
                   "jsonpath={.subsets[*].addresses[*].targetRef.name}"]).stdout
    return [x for x in o.split() if x]


def served(ps):
    """Summed counter across the READY set. Never items[0]: a one-pod read
    under-reports by the replica count and makes a healthy deployment look like
    it is failing open -- the instrument manufacturing its own headline."""
    tot = 0
    for p in ps:
        m = COUNTER.findall(sh(KCTL + ["logs", p, "--tail=250"]).stdout)
        if not m:
            return None
        tot += int(m[-1])
    return tot


def rate_sample(ps, window=6, n=4):
    rates, prev, tp = [], served(ps), time.time()
    for _ in range(n):
        time.sleep(window)
        cur, tc = served(ps), time.time()
        if prev is None or cur is None:
            return None, None
        rates.append((cur - prev) / (tc - tp))
        prev, tp = cur, tc
    if not rates:
        return None, None
    mid = sorted(rates)[1:-1] or rates
    spread = round((max(rates) - min(rates)) / max(statistics.mean(rates), 1e-9) * 100, 1)
    return round(statistics.mean(mid), 1), spread


def pod_config(pod):
    """(model_dir, disable_onnx) as the POD is actually running them.

    Read from the pod spec, not the deployment, because during a rollout those
    disagree -- which is the whole point of checking.
    """
    o = sh(KCTL + ["get", "pod", pod, "-o", "json"]).stdout
    try:
        spec = json.loads(o)["spec"]["containers"][0].get("env", [])
    except Exception:
        return (None, None)
    env = {e["name"]: e.get("value") for e in spec}
    return (env.get("LLM_D_SC_MODEL_DIR"), env.get("LLM_D_SC_DISABLE_ONNX"))


def assert_target_is_ours():
    """Refuse to mutate a deployment this bench did not create.

    The campaign PATCHES env and SCALES its target, which is destructive to
    anything else living in the namespace. cnuland-dev holds a standing v0.2
    environment, and this script already damaged it once by pointing at the
    wrong deployment. The marker label is set only by waldorf-onnx-sc.yaml.
    """
    got = sh(KCTL + ["get", "deployment", DEPLOY, "-o",
                     "jsonpath={.metadata.labels.component}"]).stdout.strip()
    if got != "classifier-onnx":
        sys.exit(f"REFUSING to run: deployment '{DEPLOY}' has component label "
                 f"'{got}', expected 'classifier-onnx'. This campaign patches env "
                 f"and scales its target; it must only ever touch the deployment "
                 f"this bench created (bench/deploy/waldorf-onnx-sc.yaml).")
    print(f"# target verified: {DEPLOY} (component=classifier-onnx), driver={DRIVER}",
          flush=True)


def configure(engine, replicas):
    """Patch, scale, and verify that EVERY serving pod is the engine asked for.

    Two defects this replaces, both of which produced believable numbers:

    1. The readiness gate was `len(pods()) == replicas`, which a MIXED fleet
       satisfies -- one old-ReplicaSet pod plus one new one is two pods. The
       engine read-back then returned on the FIRST pod it found and the scale
       phase discarded the result entirely. Measured consequence: an arm
       labelled `onnx, 2 replicas` reported 472.5 cls/s against 152.5 at one
       replica, a 3.1x "superlinear" result that was really 2 x 236 cls/s of
       onnx-INT8 pods left over from the previous ladder.

    2. The read-back could not have caught it anyway. llm-d-sc logs
       `engine onnxruntime` for BOTH the fp32 and the INT8 arm -- the string is
       identical -- so the only thing that distinguishes them is the model
       directory. Every pod's MODEL_DIR and DISABLE_ONNX are now checked
       against what was asked for.
    """
    model, disable = ENGINES[engine]
    # "" is NOT unset: std::env::var returns Ok("") for an empty value, so the
    # loader's `.is_err()` check reads it as "disabled" and the onnx arm quietly
    # runs candle. Set a value the loader treats as off instead.
    want = (model, disable if disable else "0")
    env = [{"name": "LLM_D_SC_MODEL_DIR", "value": want[0]},
           {"name": "LLM_D_SC_DISABLE_ONNX", "value": want[1]}]
    sh(KCTL + ["patch", "deployment", DEPLOY, "--type", "strategic", "-p",
               json.dumps({"spec": {"template": {"spec": {"containers": [
                   {"name": "llm-d-sc", "env": env}]}}}})])
    # Scale to ZERO before scaling up to the target. A rolling update that also
    # changes replica count can leave a Ready pod from the PREVIOUS engine in
    # the endpoint set, and the per-pod verification below then (correctly)
    # refuses to measure a mixed fleet -- which is exactly how the first Waldorf
    # scaling attempt aborted with
    #   "candle r=2 did not settle ... mismatched={...cost-int8...}".
    # Draining first makes the transition deterministic at the cost of one extra
    # cold start per arm, which the discarded warmup arm already absorbs.
    sh(KCTL + ["scale", "deployment", DEPLOY, "--replicas=0"])
    for _ in range(60):
        if not pods():
            break
        time.sleep(3)
    sh(KCTL + ["scale", "deployment", DEPLOY, f"--replicas={replicas}"])
    rs = sh(KCTL + ["rollout", "status", f"deployment/{DEPLOY}", "--timeout=600s"], t=660)
    if rs.returncode != 0:
        print(f"  rollout status returned {rs.returncode}: {rs.stdout.strip()[-200:]}",
              flush=True)

    # Settle: exactly `replicas` Ready endpoints, and every one of them running
    # the requested config. A mixed fleet fails this even when the count is
    # right, which is what the old gate missed.
    deadline = time.time() + 420
    ps, bad = [], None
    while time.time() < deadline:
        ps = pods()
        if len(ps) == replicas:
            cfgs = {p: pod_config(p) for p in ps}
            bad = {p: c for p, c in cfgs.items() if c != want}
            if not bad:
                break
        time.sleep(5)
    else:
        return "unsettled", f"wanted {replicas} pods as {want}; got {len(ps)}, mismatched={bad}"
    if bad:
        return "mismatch", f"wanted {want}; mismatched pods {bad}"

    # Engine family from the running log, as a second, independent check. It
    # cannot distinguish fp32 from INT8 (same string) but it does catch a
    # silently-skipped ONNX export falling back to candle.
    for _ in range(60):
        seen = set()
        for pod in ps:
            # Read from the START of the log: the metrics line is emitted every
            # second, so any tail window scrolls the startup line away within a
            # minute and the engine reads as "unknown".
            out = sh(KCTL + ["logs", pod]).stdout
            m = re.search(r"engine (\S+);", out[:4000])
            if m:
                seen.add(m.group(1))
        if len(seen) == len(ps) or (seen and len(ps) == 1):
            return "ok", "/".join(sorted(seen))
        if seen and len(seen) == 1:
            return "ok", seen.pop()
        time.sleep(3)
    return "unknown", "no engine line found"


def drain(ps, quiet=6, timeout=180):
    """Wait until the target has stopped serving, i.e. the previous arm's queue
    is empty.

    Without this every arm measures its predecessor's backlog. It produced
    204% attainment at 20 rps and p50 bouncing 1.2 -> 443 -> 32 ms across a
    monotonic rate ladder -- the v0.2 harness settles for exactly this reason
    ("an idle settle period before the run drains any in-flight predecessor").
    """
    t0, last, stable = time.time(), served(ps), 0
    while time.time() - t0 < timeout:
        time.sleep(3)
        cur = served(ps)
        if cur is not None and cur == last:
            stable += 3
            if stable >= quiet:
                return True
        else:
            stable = 0
        last = cur
    return False


def arm(engine, replicas, rate, phase):
    label = f"{phase}-{engine}-r{replicas}-rate{rate}"
    ps = pods()
    drain(ps)
    proc = subprocess.Popen(
        KCTL + ["exec", DRIVER, "--", "/work/onnx-bin/llm-d-sc-load",
                "--target", f"{DEPLOY}.{NS}.svc.cluster.local:50051",
                "--concurrency", str(CONC), "--duration-secs", str(DUR),
                "--warmup-secs", str(WARM), "--rate", str(rate),
                *UNIQ_ARG, "--corpus", CORPUS, "--label", label],
        stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    time.sleep(WARM + 4)
    srate, spread = rate_sample(ps)
    try:
        out = proc.communicate(timeout=DUR + 300)[0]
        cj = json.loads(out.strip().splitlines()[-1])
    except Exception:
        cj = {}
        proc.kill()
    # run_nonce comes from the driver and identifies the text sequence this arm
    # actually sent. Two arms with the same nonce would have sent identical
    # texts, which is exactly the cache-contamination bug this guards against.
    row = dict(unique_texts=UNIQUE, run_nonce=cj.get("run_nonce"), phase=phase, engine_arm=engine, replicas=len(ps), offered_rate=rate,
               server_cls_per_sec=srate, spread_pct=spread,
               client_rps=cj.get("client_throughput_per_sec"),
               completed=cj.get("completed"), errors=cj.get("errors"),
               mean_ms=cj.get("mean_ms"), p50_ms=cj.get("p50_ms"), p90_ms=cj.get("p90_ms"),
               p95_ms=cj.get("p95_ms"), p99_ms=cj.get("p99_ms"),
               max_ms=cj.get("max_ms"))
    print(json.dumps(row), flush=True)
    return row


def main():
    assert_target_is_ours()
    engines = [a for a in sys.argv[1:] if not a.startswith("--")]
    engines = engines or list(ENGINES)
    phases = ("knee", "scale")
    for a in sys.argv[1:]:
        if a.startswith("--phase="):
            phases = tuple(a.split("=", 1)[1].split(","))
    rows = []
    # Preserve arms from a previous run when only one phase is being redone, so
    # re-running the scale phase does not discard 30 valid knee arms.
    if os.path.exists(OUT) and set(phases) != {"knee", "scale"}:
        rows = [r for r in json.load(open(OUT)) if r.get("phase") not in phases]
        print(f"kept {len(rows)} arms from {OUT} outside phases {phases}", flush=True)

    def setup(e, reps):
        status, detail = configure(e, reps)
        print(f"\n### {e} r={reps}: {status} ({detail})", flush=True)
        if status != "ok":
            sys.exit(f"ABORT: {e} r={reps} did not settle: {detail}")
        if e == "candle" and "candle" not in detail:
            sys.exit(f"ABORT: {e} loaded {detail}")
        if e.startswith("onnx") and "onnx" not in detail:
            sys.exit(f"ABORT: {e} loaded {detail}")

    if "knee" in phases:
        for e in engines:
            setup(e, 1)
            # One throwaway arm against the freshly rolled-out pod, NOT recorded.
            arm(e, 1, KNEE_RATES[0], "warmup-discarded")
            for r in KNEE_RATES:
                rows.append(arm(e, 1, r, "knee"))
            json.dump(rows, open(OUT, "w"), indent=2)

    if "scale" in phases:
        over = KNEE_RATES[-1]
        for e in engines:
            for reps in (2, 3):
                setup(e, reps)
                arm(e, reps, over, "warmup-discarded")
                rows.append(arm(e, reps, over, "scale"))
                json.dump(rows, open(OUT, "w"), indent=2)
    print(f"\nwrote {OUT}")


if __name__ == "__main__":
    main()
