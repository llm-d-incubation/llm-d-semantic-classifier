# End-to-end campaign: candle vs ONNX vs ONNX+INT8

Mirrors `llm-d-sc-v0.2-benchmarking/harness/campaign3.py` so results are
comparable to the **v0.2 datasheet** rather than to a freshly invented setup.

## Why this exists

Every ONNX figure measured so far is the embedding path **in-process**. The
forward is 99.4% of request latency (S-080) so it should transfer end to end --
but "should" is the assumption, and this project has been caught by exactly that
shape before (the ARM->x86 correction cost a 2.7x overstatement). This run tests
whether gRPC transport, admission control and the cache leave the gain intact.

## What it compares against

| v0.2 datasheet | value |
|---|---:|
| per-replica ceiling | **~463 cls/sec** |
| 3 replicas | **~1,390 cls/sec** |
| 1 -> 2 replicas | 2.04x |

## Layout

| Path | Purpose |
|---|---|
| `driver/` | `scbench` — closed-loop load driver (gRPC classify + HTTP gateway) |
| `manifests/` | everything deployed on the cluster, in apply order |
| `praxis/` | Praxis gateway config: measured (`:8080`) and control (`:8081`) listeners |
| `run-campaign.py` | the campaign matrix; one dimension per phase |
| `campaign-onnx.py` | the ONNX engine arms (candle / onnx-fp32 / onnx-int8) |
| `placement-evidence.py` | records controlled same-node and cross-node ClusterIP observations |
| `report.py` | generates the statistical report FROM the captured JSON |

The datasheet's own headline: *"THE CLASSIFIER DID NOT GET FASTER. THE SYSTEM
BECAME SCALABLE."* This campaign tests the other half.

## Prerequisites on the cluster

    /work/bin/llm-d-sc-server     built --release (onnx feature is default)
    /work/bin/llm-d-sc-load       the concurrent gRPC driver
    /work/lib/libonnxruntime.so   onnxruntime 1.30.0 linux-x64
    /work/models/cost             ModelCar + onnx/model.onnx
    /work/models/cost-int8        same ModelCar + onnx/model_int8.onnx

Build needs `protoc`; `ort` is `load-dynamic` so nothing is fetched at build
time. A pod labelled `component: driver` must exist as `sc-driver` -- pod
anti-affinity then forces the target onto a different node.

## Running

    BENCH_NS=user-cnuland ./bench/campaign-onnx.py              # all three arms
    BENCH_NS=user-cnuland ./bench/campaign-onnx.py candle onnx-fp32

## Method, and the two traps it avoids

- **Throughput is a sampled RATE**, five windows with the extremes dropped and
  per-window spread reported. A counter delta over an *assumed* window
  overstated throughput by up to 3.6x earlier in this project.
- **The engine is read back from the running pod**, not assumed from the patch.
  The campaign ABORTS if the candle arm loaded ONNX or vice versa. A
  silently-skipped export is indistinguishable from a working one from outside,
  and that is the failure mode this project keeps finding.
- Counters are summed across **all** ready pods, never `items[0]`.
- Distinct text per request, so the exact-match cache never serves a measured
  one.

Raw per-request samples are retained under `results/raw/<label>.csv` so any
published figure can be recomputed independently.

## Placement evidence

The high-load campaign deliberately keeps its driver off the target node. The
placement arm is separate and low-rate: it runs two otherwise identical
observers through the same ClusterIP Service, one scheduled with the target and
one on a different node. It is therefore evidence about network placement, not
a replacement throughput figure.

### Before running

This arm is intentionally tied to a maintainer-owned cluster. Before applying
the observer manifest, confirm all of the following:

1. Exactly one `llm-d-sc` target Pod is Ready and the `llm-d-sc` Service has
   exactly that Pod as its endpoint.
2. `bench-placement-same` selects the node on which that target is scheduled.
3. `bench-placement-cross` selects a different schedulable node.
4. The `bench-workspace` PVC contains the built `scbench` binary and has space
   for the JSON summary and raw samples.

The manifest carries the node selectors used for the documented cluster; adjust
them to the observed target node and a distinct available node before running in
another context. A runner failure is a failed precondition or measurement run,
not evidence that either placement is faster or slower.

```sh
kubectl apply -f manifests/21-placement-observers.yaml
python3 placement-evidence.py
```

Before any traffic, the runner requires exactly one Ready target and one Service
endpoint. It then reads the scheduler's actual Pod nodes and fails rather than
mislabel a run if the `same-node` or `cross-node` relationship is not true. The
result belongs at `results/json/placement-evidence.json`; its accompanying raw
samples remain on the campaign PVC under `results/raw/`. **That file is not yet
captured** — the arm is staged, not run, so no placement claim is available.

`make test-placement-guard` runs an offline check of that guard. It verifies
that only the matching relationship is accepted and that a mismatched or
unassigned observer is refused before a result can be labelled.
