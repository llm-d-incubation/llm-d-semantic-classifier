# ONNX Runtime vs candle: A/B on the production cost classifier

Date 2026-10-08 · branch `onnx-experimentation` · host Apple M4-class, 16 logical /
12 performance cores · `onnxruntime 1.30`, `ort 2.0.0-rc.13`, candle 0.11

Model: **`cnuland/llm-d-sc-cost` @ `685354650683112d7a13209a90ced7e5656d1245`** --
the pinned production artifact, not a stand-in. Corpus: 62 real prompts from the
eval gold sets, **3-256 tokens, median 29**, `BatchLongest` padding, so these are
production-shaped variable-length forwards, not a fixed synthetic length.

Both engines run through `Embedder::embed_ids`, so tokenisation, pooling,
normalisation and error handling are shared and only the forward differs.

## Parity first

    PARITY  max |delta| over 62 texts = 6.817e-7      FP32  -> PASS (gate < 1e-3)
    PARITY  max |delta| over 62 texts = 6.551e-2      INT8  -> FAIL

The run aborts on failure before any timing is printed. A faster engine that
computes a different function is not a faster engine.

## Single stream (1 worker)

| engine | throughput | p50 | p90 | p99 | mean |
|---|---:|---:|---:|---:|---:|
| candle | 48.9 /s | 10.81 ms | 42.73 ms | 79.79 ms | 20.46 ms |
| **onnxruntime** | **245.6 /s** | **1.93 ms** | **8.40 ms** | **16.05 ms** | **4.07 ms** |
| gain | **5.02x** | 5.60x | 5.09x | 4.97x | 5.03x |

The predicted ~6x holds single-stream, on the real model, through the real path.

## Concurrency -- where the claim breaks

Session pool width = thread count, `intra_threads=1` (production shape: parallelism
comes from serving many requests, not from splitting one forward).

| workers | candle | onnxruntime | ratio |
|---:|---:|---:|---:|
| 1 | 48.0 /s | 245.1 /s | **5.11x** |
| 4 | 179.4 /s | 588.2 /s | 3.28x |
| 8 | 349.7 /s | 946.3 /s | 2.71x |
| 16 | 573.3 /s | 1223.7 /s | **2.13x** |

**The advantage decays as the box fills.** candle scales 11.9x from 1 to 16
threads because it starts so far from the hardware limit; ONNX scales only 5.0x
because each forward is already efficient, so it reaches the memory/compute wall
sooner. Both converge toward what the machine can do.

This was NOT session-pool contention. The first implementation scanned the pool
from index 0 every time and fell back to a single shared slot; replacing that with
a rotating start index moved 8-worker throughput from 946.3 to 946.3 /s -- i.e.
not at all. The hypothesis was wrong and the fix was kept only because it is
correct, not because it helped.

## What this means for production

llm-d-sc runs **16 workers on 16 vCPU at saturation** -- the bottom row, not the
top. The cluster's measured 480 cls/sec/replica sits right beside this host's
candle figure of 573 /s, which makes that row the right one to project from:

| | today | with ONNX |
|---|---:|---:|
| per replica | 480 cls/s | **~1,020 cls/s** |
| per vCPU | 28 | **~60** |
| realistic gain | - | **~2.1x** |

Not 6x. **~2x**, and only in the regime that matters.

## INT8 dynamic quantisation: rejected

90 MB -> 22.9 MB (4x smaller), but embeddings move by **6.55e-2 per component** --
five orders of magnitude worse than FP32's 6.8e-7. For a cosine-ranked classifier
that is enough to flip decisions near a taxonomy boundary. It cannot be adopted on
a parity gate; it would need a full accuracy re-evaluation per classifier, which
is the measurement the research reports assumed away when quoting "2-5x, minimal
accuracy loss" from LLM literature.

## Caveats

- ARM only. The x86 ratio must be re-measured before this informs planning;
  MLAS has AVX-512 paths that do not exist here. Blocked on waldorf RBAC.
- n=1 per configuration.
- Encoder only. The ONNX export covers the backbone; the classification head and
  anchor ranking stay in Rust.
