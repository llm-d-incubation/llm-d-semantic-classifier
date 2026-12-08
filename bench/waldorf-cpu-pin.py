#!/usr/bin/env python3
"""Is the Waldorf per-replica number an Intel-AMX number or an EPYC number?

Waldorf is HETEROGENEOUS and nothing in this campaign recorded which CPU an arm
ran on:
  gd91e84, gf48cf2, gf41fb2, gf49e9c -> Intel Xeon Platinum 8562Y+ (Emerald
                                        Rapids): avx512_vnni AND amx_int8
  gff1776                            -> AMD EPYC 9274F (Zen 4): avx512_vnni,
                                        no AMX
Every Waldorf figure in the report is labelled "EPYC 9274F", which is at best
unverified and probably wrong -- 4 of the 5 usable nodes are Intel, and the
classifier is on an Intel node right now. INT8 inference is exactly the
workload AMX accelerates, so this is not a cosmetic label.

This pins the classifier to one node at a time and runs the same arm, so the
CPU is the only thing that changes.
"""
import json, os, re, statistics, subprocess, sys, time

NS = "cnuland-dev"
KCTL = ["kubectl", "-n", NS]
DEPLOY = "llm-d-sc-onnx"
DRIVER = "onnx-driver"
DUR, WARM, CONC = 35, 8, 1024
CORPUS = "/work/corpus-bench.jsonl"
RATE = int(os.environ.get("BENCH_RATE", "2000"))
NODES = os.environ.get("BENCH_NODES", "gd91e84:intel-8562Y+-amx,gff1776:amd-epyc-9274F").split(",")
OUT = "bench/results/waldorf-cpu-pin.json"
COUNTER = re.compile(r"served=(\d+)")


def sh(c, t=900):
    return subprocess.run(c, capture_output=True, text=True, timeout=t)


def assert_target_is_ours():
    got = sh(KCTL + ["get", "deployment", DEPLOY, "-o",
                     "jsonpath={.metadata.labels.component}"]).stdout.strip()
    if got != "classifier-onnx":
        sys.exit(f"REFUSING: '{DEPLOY}' label is '{got}', expected 'classifier-onnx'")


def pods():
    return [p for p in sh(KCTL + ["get", "pods", "-l", f"app={DEPLOY}", "--field-selector",
                                  "status.phase=Running", "-o",
                                  "jsonpath={.items[*].metadata.name}"]).stdout.split() if p]


def served(ps):
    tot = 0
    for p in ps:
        m = COUNTER.findall(sh(KCTL + ["logs", p, "--tail=250"]).stdout)
        if not m:
            return None
        tot += int(m[-1])
    return tot


def pin(node):
    # Recreate, not RollingUpdate. The classifier requests 16 CPU and the target
    # nodes do not have 32 free, so a surge pod pinned to the same node waits
    # forever on the pod it is replacing. Observed: Pending for 4 minutes.
    sh(KCTL + ["patch", "deployment", DEPLOY, "--type", "merge", "-p",
               json.dumps({"spec": {"strategy": {"type": "Recreate",
                                                 "rollingUpdate": None},
                                    "template": {"spec": {
                   "nodeSelector": {"kubernetes.io/hostname": node}}}}})])
    sh(KCTL + ["rollout", "status", f"deployment/{DEPLOY}", "--timeout=600s"], t=660)
    time.sleep(12)


def cpu_of(pod):
    o = sh(KCTL + ["exec", pod, "--", "sh", "-c",
                   "grep -m1 'model name' /proc/cpuinfo; grep -c amx_int8 /proc/cpuinfo || true"]).stdout
    model = (re.search(r"model name\s*:\s*(.+)", o) or [None, "?"])[1].strip()
    amx = bool(re.search(r"^\s*[1-9]", o.splitlines()[-1])) if o.strip() else False
    return model, amx


def arm(node, label):
    ps = pods()
    if len(ps) != 1:
        sys.exit(f"expected exactly 1 pod, got {ps}")
    model, amx = cpu_of(ps[0])
    before, t0 = served(ps), time.time()
    cj = {}
    proc = subprocess.Popen(
        KCTL + ["exec", DRIVER, "--", "/work/onnx-bin/llm-d-sc-load",
                "--target", f"{DEPLOY}.{NS}.svc.cluster.local:50051",
                "--concurrency", str(CONC), "--duration-secs", str(DUR),
                "--warmup-secs", str(WARM), "--rate", str(RATE),
                "--unique", "--corpus", CORPUS, "--label", f"cpupin-{label}"],
        stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    try:
        cj = json.loads(proc.communicate(timeout=DUR + 400)[0].strip().splitlines()[-1])
    except Exception as e:
        proc.kill()
        sys.exit(f"arm failed on {node}: {e}")
    wall = time.time() - t0
    after = served(ps)
    srv = ((after - before) / wall) if (before is not None and after is not None) else None
    c, e = cj.get("completed") or 0, cj.get("errors") or 0
    row = dict(node=node, label=label, cpu_model=model, amx_int8=amx, pod=ps[0],
               offered_rate=RATE, concurrency=CONC,
               server_cls_per_sec=round(srv, 1) if srv else None,
               client_rps=cj.get("client_throughput_per_sec"),
               completed=c, errors=e, shed_pct=round(100 * e / max(c + e, 1), 1),
               mean_ms=cj.get("mean_ms"), p50_ms=cj.get("p50_ms"),
               p90_ms=cj.get("p90_ms"), p99_ms=cj.get("p99_ms"),
               run_nonce=cj.get("run_nonce"))
    print(f"  {label:22s} {model:34s} amx={amx!s:5s} served={srv or 0:7.1f}/s "
          f"p50={row['p50_ms'] or 0:7.1f} shed={row['shed_pct']}%", flush=True)
    return row


def main():
    assert_target_is_ours()
    original = sh(KCTL + ["get", "deployment", DEPLOY, "-o",
                          "jsonpath={.spec.template.spec.nodeSelector}"]).stdout.strip()
    rows = []
    try:
        for spec in NODES:
            node, label = spec.split(":", 1)
            print(f"--- pinning to {node} ({label})", flush=True)
            pin(node)
            rows.append(arm(node, label))
            json.dump(rows, open(OUT, "w"), indent=2)
    finally:
        # Always put the deployment back the way it was found.
        sh(KCTL + ["patch", "deployment", DEPLOY, "--type", "json", "-p",
                   '[{"op":"remove","path":"/spec/template/spec/nodeSelector"}]'])
        sh(KCTL + ["patch", "deployment", DEPLOY, "--type", "merge", "-p",
                   json.dumps({"spec": {"strategy": {"type": "RollingUpdate"}}})])
        sh(KCTL + ["rollout", "status", f"deployment/{DEPLOY}", "--timeout=600s"], t=660)
        print(f"# nodeSelector removed (was: {original or 'none'})", flush=True)
    if len(rows) == 2:
        a, b = rows
        if a["server_cls_per_sec"] and b["server_cls_per_sec"]:
            print(f"\n=== {a['label']} / {b['label']} = "
                  f"{a['server_cls_per_sec'] / b['server_cls_per_sec']:.2f}x")


main()
