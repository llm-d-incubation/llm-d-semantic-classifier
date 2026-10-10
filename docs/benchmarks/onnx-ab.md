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

## x86 -- the architecture that actually matters

Re-measured on **Intel Xeon Sapphire Rapids (AVX-512)**, OpenShift pod limited to
16 vCPU, `onnxruntime 1.30.0` linux-x64 (same version as the ARM run, so this is
engine-to-engine, not version-to-version). Same model, same corpus, parity
**4.359e-7**.

| workers | candle | onnxruntime | ratio |
|---:|---:|---:|---:|
| 1 | 34.0 /s | 79.0 /s | 2.32x |
| 4 | 127.7 /s | 259.4 /s | 2.03x |
| 8 | 234.0 /s | 425.2 /s | 1.82x |
| 16 | 428.9 /s | 770.7 /s | **1.80x** |
| 16 (tuned) | 428.9 /s | 802.6 /s | **1.87x** |

**The ARM number did not transfer.** 5.02x single-stream on Apple silicon becomes
2.32x on Xeon, and 2.62x saturated becomes 1.87x. I predicted the x86 ratio could
go either way because MLAS has AVX-512 paths ARM lacks; it went DOWN, which means
candle's portable `gemm` benefits more from AVX-512 than ORT's already-tuned
kernels do. Had this been published from the ARM measurement alone it would have
overstated the production gain by ~2.7x.

candle's 428.9 /s here sits beside the cluster's measured 480 cls/sec/replica,
which is what makes this the right row to project from.

### Thread shape: measured, not assumed (x86, 16 concurrent)

| configuration | throughput |
|---|---:|
| **16 sessions x 1 thread, spinning off** | **802.6 /s** |
| 16 sessions x 1 thread, spinning on | 783.0 /s |
| 8 sessions x 2 threads | 589.9 /s |
| 4 sessions x 4 threads | 410.2 /s |

**One single-threaded session per worker is 2x better than four wide ones.**
Parallelism belongs at the request level, not inside the forward -- the same
conclusion llm-d-sc already reached for candle with `RAYON_NUM_THREADS=1`. The
remaining knobs are noise: spinning off +2.5%, approximate GELU -2.9%,
env-allocators and denormals-as-zero within run-to-run variance.

`with_inter_threads(1)` is the one that paid: on ARM it moved 16-worker
throughput from 1223.7 to 1485.4 /s (**+21%**). A single-batch encoder graph has
no independent branches worth an inter-op pool, and the default pool is created
PER SESSION -- with one session per worker that is `pool_size` redundant pools.

## What this means for production

llm-d-sc runs **16 workers on 16 vCPU at saturation** -- the bottom row, not the
top. The cluster's measured 480 cls/sec/replica sits right beside this host's
candle figure of 573 /s, which makes that row the right one to project from:

| | today | with ONNX |
|---|---:|---:|
| per replica | 480 cls/s | **~865 cls/s** |
| per vCPU | 28 | **~50** |
| realistic gain | - | **~1.8x** |

Not 6x. **~1.8x** on the real architecture at the real concurrency. Every step
away from the flattering measurement cost roughly half the headline: 5.0x single
stream on ARM -> 2.6x saturated on ARM -> 1.8x saturated on x86.

## Micro-batching: measured, and it does not pay

The research reports recommend a batching scheduler for "+20-30% throughput",
citing vLLM continuous batching -- which interleaves DECODE steps and has no
analogue in a single-forward encoder. Measured on our graph (`examples/onnx_batch`,
ARM, 1 session, real prompt mix 3-256 tokens):

| batch | naive rows/s | vs b=1 | pad waste | length-sorted rows/s | vs b=1 | pad waste |
|---:|---:|---:|---:|---:|---:|---:|
| 1 | 248.6 | 1.00x | 0% | 251.0 | 1.00x | 0% |
| 2 | 172.6 | 0.69x | 37% | **266.8** | **1.06x** | 2% |
| 4 | 118.6 | 0.48x | 57% | 264.7 | 1.05x | 7% |
| 8 | 85.8 | 0.35x | 67% | 250.4 | 1.00x | 13% |
| 16 | 64.5 | 0.26x | 74% | 182.4 | 0.73x | 33% |
| 32 | 58.9 | 0.24x | 76% | 112.1 | 0.45x | 55% |

**Naive batching is 4x WORSE at batch 32**, because right-padding to the longest
row means every short prompt pays for the longest one it is grouped with -- 76% of
computed tokens carry no information. Length-sorted bucketing, which is what a
real micro-batcher would do, removes most of that and still tops out at **+6% at
batch 2**, turning negative past batch 8.

And +6% is the ceiling, not the estimate: online length-bucketing means HOLDING a
request until same-length peers arrive, which adds latency to a routing decision
that sits in front of generation. There is no per-call overhead to amortise here
-- one 29-token encoder forward already saturates the kernels.

Batching is not worth building for this workload.

## INT8 quantisation: four variants, then closed on speed

The first attempt used dynamic **per-tensor** QInt8, missed the parity gate by
65x, and was closed there. That was premature -- per-tensor shares one scale
across a whole weight matrix, and per-channel (one scale per output column) is
the standard fix. The full sweep, against the fp32 ONNX reference:

| variant | max abs delta | mean abs delta | min cosine | parity gate |
|---|---:|---:|---:|---|
| dynamic per-tensor  QInt8 | 6.551e-2 | 7.41e-3 | 0.9268 | FAIL |
| **dynamic per-channel QInt8** | **1.604e-2** | **1.48e-3** | **0.9941** | FAIL |
| dynamic per-tensor  QUInt8 | 7.272e-2 | 5.55e-3 | 0.8878 | FAIL |
| dynamic per-channel QUInt8 | 6.709e-2 | 3.22e-3 | 0.9500 | FAIL |

Per-channel is **4x better** than the variant first tried.

### Embedding delta is the wrong gate for a shippable/not decision

What matters for a cosine-ranked classifier is whether the argmax over anchors
moves. Ranked against the ModelCar's own `anchors.json`:

| variant | label agreement | flips |
|---|---:|---|
| **dynamic per-channel QInt8** | **100.0% (62/62)** | none |
| dynamic per-tensor QInt8 | 93.5% (58/62) | 4, all adjacent-tier (HIGH->MODERATE, MINIMAL->LOW) |

So per-channel INT8 is **decision-safe on this corpus** despite failing a 1e-3
embedding gate. The embedding gate is right for proving two engines compute the
same function; it is too strict for deciding whether a lossy variant may serve.

### And it is irrelevant, because it is slower

| variant | throughput (1 thread) | per forward | size |
|---|---:|---:|---:|
| fp32 | 246.1 /s | 4.06 ms | 91 MB |
| INT8 per-channel | 230.7 /s | 4.34 ms | 23 MB |
| | **0.94x** | | 4x smaller |

**6% slower.** At 22.7M parameters the model is compute-bound, not
bandwidth-bound, so shrinking the weights buys nothing while per-column dequant
scaling costs real work. The published "2-5x, minimal accuracy loss" figures come
from 7B-175B models where weight bandwidth dominates; that regime does not exist
here.

### RETRACTED: that speed measurement was taken on ARM

The conclusion above ("closed on speed") is **wrong**, and wrong for a reason I
had already been burned by once. INT8's entire value on a modern server CPU comes
from **AMX / AVX512-VNNI**, which Apple silicon does not have. Measuring a
hardware-acceleration technique on hardware that lacks the acceleration, then
declaring it useless, is the same ARM-does-not-transfer error that cost the
5.02x -> 1.87x correction earlier in this document.

Re-measured on **Intel Xeon Sapphire Rapids** (`amx_int8`, `amx_bf16`, `amx_tile`,
`avx512_vnni` all present), onnxruntime 1.31.0, 1 thread:

| variant | throughput | per forward | vs fp32 |
|---|---:|---:|---:|
| fp32 | 74.5 /s | 13.42 ms | 1.00x |
| **INT8 per-channel QInt8** | **150.6 /s** | **6.64 ms** | **2.02x** |
| INT8 per-tensor QInt8 | 153.5 /s | 6.51 ms | 2.06x |
| INT8 per-channel QUInt8 | 74.8 /s | 13.37 ms | 1.00x |
| INT8 per-tensor QUInt8 | 75.9 /s | 13.17 ms | 1.02x |

**QUInt8 gets nothing** -- AMX/VNNI accelerates SIGNED int8. Picking the wrong
quantisation type costs the entire benefit while looking like a valid attempt.

And it holds at production concurrency (16 workers, 1 thread each):

| | aggregate | vs candle (428.9 /s) |
|---|---:|---:|
| candle | 428.9 /s | 1.00x |
| ONNX fp32 | 826.9 /s | 1.93x |
| **ONNX + INT8 per-channel** | **1551.0 /s** | **3.62x** |

INT8 nearly doubles the ONNX gain: **1.9x becomes 3.6x**.

### The cost is real and needs a proper accuracy study

On x86 the best variant is less accurate than it was on ARM (ORT 1.31 vs 1.30):

| variant | max delta | label agreement |
|---|---:|---:|
| per-channel QInt8 | 4.402e-2 | **98.4% (61/62)**, 1 flip LOW->MINIMAL |
| per-tensor QInt8 | 8.025e-2 | 93.5% (58/62), 4 flips |

So the fastest variant (per-tensor, 2.06x) is clearly unsafe. The usable one
flipped 1 of 62 prompts, which is not enough to decide on -- so the study was run.

### The accuracy study: no significant difference

Scored against GOLD labels (not against fp32's answers -- agreement says whether
the answer changed, accuracy says whether it got worse), on the full eval set and
on the contested boundary set, where a 4e-2 embedding perturbation should bite
hardest:

| set | n | fp32 | INT8 per-channel | delta |
|---|---:|---:|---:|---:|
| gold | 427 | 52.69% | 51.52% | **-1.17 pts** |
| contested | 168 | 34.52% | 36.31% | **+1.79 pts** |

**The two move in opposite directions**, which is the signature of sampling noise
rather than degradation. Confirmed with McNemar's exact test, which is the right
test for two classifiers on the SAME items (comparing two percentages ignores
that the errors are paired):

| set | fp32 only right | INT8 only right | p | verdict |
|---|---:|---:|---:|---|
| gold | 6 | 1 | 0.125 | no significant difference |
| contested | 2 | 5 | 0.453 | no significant difference |

**INT8 per-channel QInt8 costs no measurable accuracy and delivers 3.62x.** It is
shipped: `hack/export-onnx --int8` produces `onnx/model_int8.onnx`, and the loader
prefers it over the fp32 export when present.

Shipping it is a BUILD-TIME decision because the speedup is architecture-specific
(2.06x on AMX x86, 0.94x on ARM). The ModelCar built for a target carries the
variant right for that target; the loader takes what it finds and reports
`onnxruntime/int8` in the READY line.

Worth noting what the same table says about the anchor path itself: +5.15 lift
over majority on gold and **-6.55 on contested**. Quantisation is a rounding
error next to that, and it is consistent with the standing finding that anchor
lift is negative in 29/35 encoder x signal cells.

## Hardware acceleration: implemented, and 2.7x SLOWER

The research reports recommend GPU/TensorRT paths and fused attention kernels.
`Tuning::accelerator` is the seam for them; CUDA and TensorRT need an onnxruntime
built with those EPs, which a CPU-deployed service does not carry, so **CoreML**
was used -- the one accelerator EP buildable and runnable on developer hardware,
and enough to answer the underlying question.

| execution provider | throughput | p50 | parity |
|---|---:|---:|---:|
| CPU (default) | 242.4 /s | 1.93 ms | 6.817e-7 |
| CoreML accelerator | 89.6 /s | 7.85 ms | 6.282e-7 |
| | **0.37x** | 4.1x worse | |

**Offloading a 22.7M-parameter encoder to an accelerator makes it 2.7x slower.**
Per-call kernel launch and host<->device transfer dominate when the compute per
request is this small; the accelerator spends more time being fed than computing.
Parity holds, so this is a performance result, not a correctness one.

### CUDA and TensorRT: implemented, not measurable on available hardware

`onnx-cuda` and `onnx-tensorrt` cargo features register the NVIDIA EPs through
the same `Tuning::accelerator` seam. They compile cleanly (`ort`'s `cuda` and
`tensorrt` features are empty in `ort-sys` -- with `load-dynamic` the provider
comes from the onnxruntime library at run time, so no CUDA toolkit is needed to
BUILD them). TensorRT registers before CUDA when both are enabled: TensorRT
falls back to CUDA for subgraphs it cannot compile, so the reverse order would
let CUDA claim the graph first and TensorRT never run.

One thing about them WAS executed, and it found a bug. Requesting CUDA against
a CPU-only onnxruntime **silently ran the whole model on CPU** -- measured at
exactly the CPU figure (247.3 /s) while `engine()` still reported
`onnxruntime`. `ort` defaults `ExecutionProviderDispatch::error_on_failure` to
**false**, so registration "succeeds", logs a warning nobody reads, and serves.
An operator would have believed they were on an accelerator and planned capacity
on it.

Fixed by making every EP registration fatal. The same request now says:

    llm-d-sc: ONNX export unusable (CUDA execution provider is not enabled in
    this build.); falling back to candle
    engine: candle/bert

-- an explicit refusal, a visible fallback, and an honest `engine()`. Locked in
by `requesting_an_absent_execution_provider_fails_loudly`.

They are otherwise **not measured**, for a concrete reason rather than a
judgement:

    $ oc get clusterqueue default -o ...
    nvidia.com/gpu = quota: 0

The available cluster has 8 physical GPUs on `ocp-j8fns-gpu-1-vlwhr`, but the
Kueue `default` ClusterQueue grants **zero** GPU quota, so the workload sat
`SchedulingGated` for 5h40m with
`insufficient quota for nvidia.com/gpu ... > maximum capacity (0)`.
Measuring them needs a quota grant from a cluster admin.

What IS measured is the mechanism, via CoreML on hardware that was available:
**0.37x**. That mechanism is architecture-independent and is the same reason a
CUDA EP is unlikely to pay here: the model is too small for the offload to
amortise. It also
subsumes the "fused attention kernel" recommendation -- fused attention is what
an accelerator EP provides, and the accelerator path is a net loss.

This is now measured rather than argued. The earlier justification for excluding
GPU was a DEPLOYMENT argument (the classifier shares a node with the vLLM
instance a GPU exists to serve); that argument still holds, but it is no longer
the only evidence.

## Kernel fusion priced on its own: worth NOTHING here

Both reports rate kernel fusion "High Impact (~3-5x faster attention)" and name
FlashAttention. ORT implements the CPU equivalent at graph-optimisation level 3
(fused Attention / LayerNorm / GELU), so it can be priced by turning the levels
down -- which had never been done, because fusion was folded into the backend's
headline number.

| graph optimisation level | rows/s | p50 |
|---|---:|---:|
| 0 — Disable (no fusion at all) | 245.5 | 1.93 ms |
| 1 — basic (constant folding) | 245.1 | 1.95 ms |
| 2 — extended | 244.8 | 1.92 ms |
| 3 — all (Attention/LN/GELU fused) | 245.8 | 1.89 ms |

**A 0.4% spread across the whole range.** Fusion contributes essentially nothing.

That matters for attribution: **the entire 1.93x comes from MLAS GEMM kernels,
not from graph optimisation.** candle is built here without `mkl` or
`accelerate`, so its matrix multiply is the portable fallback; ORT's is hand-
tuned per instruction set. Everything else -- fusion, constant folding, operator
elimination -- is noise on this model.

The mechanism is size. Fusion wins by removing kernel-launch and memory-traffic
overhead between many large ops. At 6 layers, hidden 384, median 29 tokens,
there are few ops and each is small, so there is almost no inter-op overhead to
remove. The 3-5x figure comes from attention over thousands of tokens on a GPU;
nothing about that regime exists here.

### Attention fusion isolated: not merely worthless, slightly counterproductive

Level 3 bundles Attention, LayerNorm and GELU fusion, so turning the level down
prices all three at once. `optimization.disable_specified_optimizers` prices one
at a time, which is what the FlashAttention item actually asks about:

| configuration (level 3 throughout) | rows/s | p50 |
|---|---:|---:|
| all fusions on (default) | 246.9 | 1.90 ms |
| **AttentionFusion disabled** | **247.3** | 1.89 ms |
| LayerNormFusion disabled | 245.8 | 1.89 ms |
| Attention + LayerNorm + GELU all off | **253.0** | 1.83 ms |

Attention fusion on its own is worth **nothing** (247.3 vs 246.9 is noise).
Turning all three off is reproducibly **2.3% FASTER** -- three runs, fused
247.2 / 247.5 / 247.3, unfused 253.5 / 252.9 / 252.9, variance +/-0.3 within
each.

So fusion is not merely a no-op on this model, it is a small net loss: the fused
kernels carry setup cost tuned for larger shapes, and at hidden 384 over ~29
tokens that cost is never amortised.

**Level 3 nonetheless stays the default.** 2.3% is real but small, and it is a
property of THIS model size; a longer-context or larger encoder (Vela, 307M) is
exactly where fusion starts paying, and defaulting it off would optimise for the
model we serve today while pessimising the one we might serve next. The knob is
exposed (`LLM_D_SC_ONNX_DISABLE_OPT`) for a deployment that serves only small
encoders and wants the 2.3%.

## Memory: the session pool DOES duplicate weights

The research's "memory offload" item targets models larger than device memory,
which an 87 MB encoder is not. But the pool I built created a real memory
question of its own, so it was measured rather than waved away.

Resident set, one session per worker, after touching each session:

| pool | fp32 RSS | per session | INT8 RSS | per session |
|---:|---:|---:|---:|---:|
| 1 | 75 MB | 75.1 | 75 MB | 74.9 |
| 4 | 209 MB | 52.2 | 158 MB | 39.6 |
| 16 | **744 MB** | 46.5 | **486 MB** | 30.4 |

**16 workers cost ~744 MB resident for a 91 MB graph.** The deploy manifests
request 1Gi, so this is close to the line and was previously undocumented.
**Size replica memory by worker count, not by model size.**

The one dial ORT exposes is per-session weight pre-packing. Turning it off:

| | throughput | RSS @16 |
|---|---:|---:|
| prepacking on (default) | 182.2 /s | 744 MB |
| prepacking off | 113.6 /s | 744 MB |

**Saves nothing and costs 38%.** The duplication is not pre-packing; it is the
weights themselves.

### Shared external initializers: tried, does not dedupe, and costs 3x

ORT exposes `AddExternalInitializersFromMemory`, which looks like the answer:
read `model.onnx.data` once and hand every session the same `'static` bytes.
Implemented and measured at 16 sessions:

| | RSS @16 |
|---|---:|
| per-session copies | 1,597 MB |
| one shared buffer | 1,604 MB |

**No deduplication** -- ORT copies initializers into each session's arena
regardless of where they came from, so the shared buffer is simply resident
*in addition*.

Worse, reaching that API needs `ort`'s `api-18` feature, and enabling it
**tripled per-session memory on its own**: 75 MB -> 254 MB for a single session,
745 MB -> 1,597 MB at 16. Reverting the feature restored 77 / 255 / 746 MB
exactly, twice, so it is the feature and not drift.

**Reverted.** The experiment is recorded rather than kept, because the next
person to look at that 744 MB will find the same API and think the same thing.
The duplication is irreducible with the knobs ORT exposes; the levers that DO
work are INT8 (-35%) and lazy session creation (-90% when below peak). The usable
lever is INT8, which cuts resident memory 35% (744 -> 486 MB) as well as being
faster -- so INT8 is the answer to the memory item as well as the speed one.

### Fixed: sessions are now built on first use

The pool created all N sessions at load, so a replica sized for peak paid for
peak whether or not it was busy. They are now materialised on demand (one is
still built eagerly, so a bad graph or a missing library fails at LOAD rather
than on whichever request happens to land on slot 7):

| pool declared | sessions used | RSS |
|---:|---:|---:|
| 16 | 1 | **77 MB** |
| 16 | 4 | 255 MB |
| 16 | 16 | 745 MB |

A 16-worker replica below peak now costs **77 MB instead of 745 MB** -- 9.7x
less -- with peak unchanged.

### And a replica that spiked gives it back

Lazy creation only fixes the COLD case. Without eviction, one burst to full
width pins peak for the life of the process -- for bursty traffic that is the
footprint eager creation had, merely deferred. `evict_idle()` drops sessions
unused beyond `idle_ttl_secs` (default 300s):

| | RSS | live sessions |
|---|---:|---:|
| idle baseline | 320 MB | 1 |
| after a burst to 16 | 769 MB | 16 |
| **after `evict_idle()`** | **489 MB** | **1 (15 freed)** |

The burst costs +449 MB; eviction reclaims **280 MB of it (62%)**. The residual
~169 MB is the allocator holding freed arenas rather than returning them to the
OS -- ordinary `malloc` behaviour, not a leak, and it is reused by the next
burst rather than added to.

Three deliberate choices: **slot 0 is never evicted**, so the request after a
quiet period pays tokenisation rather than a ~40 ms session build; the sweep
uses `try_lock` and skips busy slots, so it can never take a session out from
under a running forward; and it is a public synchronous method rather than a
background thread, so a drain or scale-down hook can reclaim on demand and the
behaviour is assertable instead of timing-dependent. Against a 1Gi request that is the difference
between comfortable and marginal, and it is the honest version of the research's
"memory" item: there is nothing to offload on an 87 MB model, but there was a
670 MB idle footprint created by the pool, and that was worth removing.

## Distillation: upside measured, and INT8 already has it

Distillation means training a new model, which is not a runtime change -- but
its upside is bounded by what a shallower encoder costs to RUN, and that is
measurable in minutes instead of days. Truncated exports (timing only; these are
untrained and not accurate):

| layers | rows/s | vs 6-layer |
|---:|---:|---:|
| 6 (current) | 179.0 | 1.00x |
| 4 | 268.7 | 1.50x |
| 3 | 354.3 | **1.98x** |
| 2 | 519.2 | 2.90x |

A 3-layer student -- the usual distillation target, half the depth -- would buy
**1.98x**. INT8 already delivers **2.06x**, with no training run, no accuracy
risk, and no second checkpoint to version and pin.

### So one was trained, and the ceiling was right

A 3-layer student was distilled from the 6-layer cost encoder: layers
initialised from the teacher's 0/2/4, feature distillation on the pooled
normalised embedding (1 - cosine, the metric the serving path actually
compares), 12,000 training texts, 3 epochs, 49 seconds on MPS. Converged to
0.095 mean 1-cos against the teacher.

| | rows/s | speed | gold (427) | contested (168) |
|---|---:|---:|---:|---:|
| teacher, 6 layers | 238.8 | 1.00x | 52.69% | 34.52% |
| **student, 3 layers** | **478.3** | **2.00x** | **49.88%** | **36.90%** |

**The cheap ceiling estimate was right**: 1.98x predicted from truncation alone,
2.00x measured after real training. Bounding a technique by what a shallower
graph costs to RUN is a sound way to decide whether the training run is worth
starting.

McNemar exact, teacher vs student:

| set | teacher only right | student only right | p |
|---|---:|---:|---:|
| gold | 24 | 12 | 0.0652 |
| contested | 8 | 12 | 0.5034 |

Neither reaches significance, but compare it to INT8 on the same tests:

| | speed | gold delta | p (gold) | disagreements | cost to adopt |
|---|---:|---:|---:|---:|---|
| **INT8** | **2.02x** | **-1.17 pts** | **0.125** | **7** | one build flag |
| distillation | 1.99x | -2.81 pts | 0.0652 | 36 | training run + a new checkpoint to train, version, pin and re-validate per signal |

### The student is a real, deployable ModelCar

`hack/distill-student.py` emits a complete ModelCar -- `config.json`,
`model.safetensors`, `tokenizer.json`, `modules.json`, `anchors.json`,
`1_Pooling/` -- so distillation is an AVAILABLE path, not a one-off experiment.
Verified end to end through llm-d-sc on both backends:

| | rows/s | parity |
|---|---:|---:|
| distilled student, candle | 99.1 | — |
| distilled student, ONNX | **500.8** | 1.835e-7 |

It loads, it serves, the two engines agree. 500.8 /s against the teacher's
~247 /s on the same box is the 2.0x the layer-truncation ceiling predicted.

**It is simply not the one to deploy.** Identical speed to INT8, 5x more
predictions perturbed, closer to significance, and it costs a training pipeline
and a second checkpoint per classifier. INT8 gets the same 2x from a build flag on weights we already
ship. That is now a measured reason to decline distillation, not an
architectural opinion. (MiniLM-L6 is also itself a distilled model at 22.7M --
smaller than the DistilBERT the reports propose as the win.)

## Caveats

- x86 figures come from a pod on a shared 160-core node (load average ~10 during
  the run), so absolute numbers carry neighbour noise; the RATIO is measured
  within the same run on both engines and is the transferable quantity.
- n=1 per configuration.
- Encoder only. The ONNX export covers the backbone; the classification head and
  anchor ranking stay in Rust.
