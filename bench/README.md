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
