# ADR-0008: Whether to adopt the ONNX Runtime backend

Status: **ACCEPTED 2026-12-23 — INT8 by default, Candle as fallback** (maintainer decision; see *Decision* below)
Date: 2026-10-09
Supersedes nothing. Detail: `docs/adr/0007`, numbers: `docs/benchmarks/onnx-ab.md`

## What is on the table

One thing changes: which library executes the encoder forward. Same checkpoint
(`cnuland/llm-d-sc-cost` @ `685354650683…`), same tokenizer, same pooling, same
anchors. The two engines are verified to agree to **6.8e-7** before any timing
was recorded, and a committed parity test enforces it on every commit.

## The numbers that matter

x86 Sapphire Rapids, 16 workers / 16 vCPU, saturated — production shape:

| | per replica | vs main |
|---|---:|---:|
| main (candle) | 428.9 /s | 1.00× |
| this branch, fp32 | 826.9 /s | **1.93×** |
| this branch + INT8 export | 1,551 /s | **3.62×** |

Against the v0.2 datasheet, which reached ~1,390/s using **three** replicas at
~463/s each: this reaches that on **one** replica — a 3× hardware reduction for
equal capacity, or ~4,650/s keeping all three. It multiplies with v0.2's
horizontal scaling rather than competing with it; v0.2 made capacity
*reachable* and explicitly did not make the classifier faster.

Memory, same pool: **77 MB** below peak (was 745 MB eager), and a replica that
bursts to 16 returns 280 MB of 449 MB on `evict_idle()`.

## What it costs

- A second artifact per ModelCar (`hack/export-onnx`, optionally `--int8`),
  built from the same pinned revision, ~23–91 MB.
- A runtime dependency on ONNX Runtime, resolved explicitly via
  `ORT_DYLIB_PATH`; absent, the service falls back to candle and says so.
- A parity gate per model before it may serve.
- Two serving paths to keep in step — mitigated by the shared seam: pooling,
  normalisation, head and ranking are the *same code* for both engines, so a
  divergence can only be the encoder.

INT8 is a **build-time** choice: 2.06× on x86 with AMX/VNNI, **0.94× on ARM**,
which has neither.

## What was built and then rejected, with numbers

Recorded so nobody re-proposes them from the same papers:

| technique | measured | why not |
|---|---:|---|
| batching on the request path | **0.24×** naive, +6% length-sorted ceiling | padding dominates a single-forward encoder; an online coalescer must *hold* a request for same-length peers |
| distillation (3-layer student, trained) | **2.00×** | identical speed to INT8, 5× more prediction changes (36 vs 7), plus a training pipeline and a second checkpoint per signal |
| accelerator offload (CoreML) | **0.37×** | launch + transfer dominate at 22.7M params; architecture-independent |
| kernel fusion / FlashAttention | **1.00×**, all fusions off is 2.3% *faster* | fused kernels carry setup cost tuned for larger shapes |
| shared external initializers | no dedup, and `api-18` costs **3×** | ORT copies initializers per session regardless of origin |

The 1.93× is therefore **entirely MLAS GEMM kernels** — candle is built here with
neither `mkl` nor `accelerate`, so its matrix multiply is the portable fallback.

## Not measured

- **CUDA / TensorRT.** EPs implemented and compiling; never executed. The only
  reachable cluster grants `nvidia.com/gpu` quota **0**. Needs an admin grant.
- ~~**End-to-end gRPC through Praxis.**~~ Measured 2026-12-23; see *Decision*. Original note: all figures are the embedding path
  measured in-process. The forward is 99.4% of request latency (S-080) so it
  should transfer closely — but "should" is doing work, and the ARM→x86
  correction in this same effort cost a 2.7× overstatement.

## The decision

1. **Adopt fp32 only** — 1.93×, no accuracy question, one new artifact.
2. **Adopt with INT8** — 3.62×, per-architecture ModelCar builds. Accuracy
   validated: 427 gold + 168 contested, McNemar p=0.125 / p=0.453, no
   significant difference.
3. **Decline** — v0.2's replica scaling already provides capacity; this is a
   cost/density optimisation, not a capability one.

**Recommended before any of them:** the deployed 3-replica A/B through Praxis,
same harness as the v0.2 campaign. It is the one measurement that would change
these numbers, and it is a day's work.

## Decision (2026-12-23)

**Adopt ONNX Runtime with the INT8 export as the default serving engine; Candle
remains the fallback.** This is option 2, taken as the default rather than
opt-in. Decided by the maintainer after the end-to-end campaign this ADR
recommended (v0.3 Waldorf campaign: same harness as v0.2, through Praxis, on the
`complexity` model the original numbers never covered).

### Evidence (v0.3 campaign, `complexity` @ `c5f55ef4`, x86, 16 workers / 16 vCPU)

| | Candle | ONNX fp32 | **ONNX INT8** |
|---|---:|---:|---:|
| verified-miss capacity, one replica | ~568 /s | ~1,385 /s (2.4×) | **~3,118 /s (5.5×)** |
| 100%-novel knee, end to end through Praxis | 250→500 rps | 1k→2k (4×) | **2k→4k (8×)** |
| CPU per classification | 28.3 ms | 11.5 ms | **5.2 ms** |
| in-process p50, one thread | 46.3 ms | 18.5 ms | **8.0 ms** |
| top label vs Candle (5,000 corpus prompts) | — | 100.00% | **97.26%** (137 flips) |
| accuracy vs corpus `expect` labels | 65.28% | 65.28% | **64.98%** (−0.30 pt) |
| cold start, scheduled→Ready | ~4–5 s | ~4–5 s | ~4–5 s, no first-request penalty |

This closes both "Not measured" items for the CPU path. End-to-end through
Praxis is now measured, and the ratios hold: the knee moves in proportion to the
forward speedup, confirming the forward, not the gateway, is the bottleneck.

### Why, and the trade-off accepted with it

- **The x86 gain is decisive:** 5.5× capacity per replica and 5.4× less CPU per
  classification, measured end to end. That is fewer replicas for the same
  coverage SLO, or 5× the headroom before fail-open begins.
- **INT8 is not numerically identical, and on `complexity` it costs more than it
  did on `cost`.** Embedding parity vs PyTorch: max |Δ| 0.083, min cosine 0.831
  (fails the 1e-3 embedding gate, as it did on `cost`). At the decision level
  2.74% of top labels change, mostly MEDIUM→SIMPLE (71 of 137). Against the
  corpus' synthetic `expect` labels that is −0.30 pt (of the 137 flips, Candle
  was right on 67, INT8 on 52, neither on 18). Accepted as a deliberate
  trade-off; the `expect` labels are generator-assigned, not adjudicated.
- **ARM (0.94×) is accepted as not significant.** ARM deployments either serve
  INT8 at roughly Candle speed or ship the fp32 export.

### What "default" means mechanically

Engine selection at load is already the decided order, unchanged:
`onnx/model_int8.onnx` → `onnx/model.onnx` → Candle. A ModelCar without an ONNX
export, or a host without a loadable ONNX Runtime (`ORT_DYLIB_PATH`), serves on
Candle and logs the engine; `LLM_D_SC_DISABLE_ONNX=1` forces Candle. The `onnx`
Cargo feature is already default.

### Required before INT8 ships as the default (follow-ups)

1. **`hack/export-onnx --int8` must quantize per-channel.** It calls
   `quantize_dynamic(..., weight_type=QInt8)` with the library default
   `per_channel=False` (per-tensor), which is **not** what was measured: every
   number above is dynamic **per-channel** QInt8, and per-tensor missed the
   parity gate by 65× on `cost`.
2. **`hack/fetch-model --onnx` should produce the INT8 export by default**, so a
   fetched ModelCar actually carries `model_int8.onnx`.
3. **The serving image must ship ONNX Runtime** (`libonnxruntime.so.1.30.0`) and
   set `ORT_DYLIB_PATH`; otherwise every pod silently falls back to Candle.
4. **The per-model gate for INT8 is label agreement, not embedding parity.**
   INT8 cannot meet the 1e-3 embedding gate by construction. Gate each INT8
   artifact on top-label agreement vs Candle over a fixed corpus sample (measured
   97.26% on `complexity`), with fp32 keeping the 1e-3 embedding gate.
5. **Coverage alerting stays mandatory**: a faster engine moves the knee, it does
   not remove fail-open.

## Fixed regardless of the decision

Three defects found while building this, all on the branch and all independent
of whether ONNX is adopted:

- `Embedder` built an **unconditional all-ones attention mask**. Safe only
  because every shipped ModelCar uses `BatchLongest`; a `Fixed`-padding
  checkpoint (stock `all-MiniLM-L6-v2`) would silently pool `[PAD]` into every
  embedding — 0.18/component, presenting as "accuracy regressed".
- A missing ONNX Runtime **aborted the process** instead of degrading to candle.
- A parallel-test race on the backend-selection env var.
