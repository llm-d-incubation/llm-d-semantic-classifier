#!/usr/bin/env python3
"""Classification cost vs input length, on Waldorf.

Page 1 of the datasheet carried this table from ARO. Re-measured here so every
number on a Waldorf sheet is a Waldorf number.

Idle single replica, always-cold, 20 rps so queueing cannot contaminate the
latency -- this measures per-request work, not capacity.

Caveat recorded in the output: --unique prefixes a ~25-char nonce so the result
cache can never serve a measured request. That is negligible at 250 chars and
above, but inflates the 60-char bucket by roughly 40%; read that row as "short"
rather than as exactly 60 characters.
"""
import json, os, subprocess, sys

NS = "cnuland-dev"
KCTL = ["kubectl", "-n", NS]
DEPLOY = "llm-d-sc-onnx"
DRIVER = "onnx-driver"
LENS = [60, 250, 1000, 2000, 8000, 13000]
OUT = "bench/results/waldorf-lencost.json"


def sh(c, t=600):
    return subprocess.run(c, capture_output=True, text=True, timeout=t)


def assert_target_is_ours():
    got = sh(KCTL + ["get", "deployment", DEPLOY, "-o",
                     "jsonpath={.metadata.labels.component}"]).stdout.strip()
    if got != "classifier-onnx":
        sys.exit(f"REFUSING: '{DEPLOY}' label is '{got}'")


def main():
    assert_target_is_ours()
    env = sh(KCTL + ["get", "deployment", DEPLOY, "-o",
                     "jsonpath={.spec.template.spec.containers[0].env[?(@.name=='LLM_D_SC_MODEL_DIR')].value}"]).stdout
    print(f"# engine under test: {env}", flush=True)
    rows = []
    for n in LENS:
        p = subprocess.run(
            KCTL + ["exec", DRIVER, "--", "/work/onnx-bin/llm-d-sc-load",
                    "--target", f"{DEPLOY}.{NS}.svc.cluster.local:50051",
                    "--concurrency", "8", "--duration-secs", "20",
                    "--warmup-secs", "5", "--rate", "20", "--unique",
                    "--corpus", f"/work/lencorpus/len-{n}.jsonl",
                    "--label", f"lencost-{n}"],
            capture_output=True, text=True, timeout=400)
        try:
            cj = json.loads(p.stdout.strip().splitlines()[-1])
        except Exception as e:
            sys.exit(f"len={n} failed: {e}\n{p.stdout[-400:]}\n{p.stderr[-400:]}")
        if (cj.get("errors") or 0) > 0.01 * (cj.get("completed") or 1):
            sys.exit(f"len={n}: {cj.get('errors')} errors — not an idle-latency measurement")
        row = dict(input_chars=n, p50_ms=cj.get("p50_ms"), p90_ms=cj.get("p90_ms"),
                   p99_ms=cj.get("p99_ms"), mean_ms=cj.get("mean_ms"),
                   completed=cj.get("completed"), errors=cj.get("errors"),
                   engine_model_dir=env, nonce_overhead_chars=25)
        rows.append(row)
        print(f"  {n:6,} chars  p50={row['p50_ms']:7.2f}  p90={row['p90_ms']:7.2f}  "
              f"p99={row['p99_ms']:7.2f}  n={row['completed']}", flush=True)
        json.dump(rows, open(OUT, "w"), indent=2)
    print(f"\nwrote {OUT}")


main()
