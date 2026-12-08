# v0.2 cross-stack campaign — findings register

Status: **open** · Last updated 2026-10-13 · Worktree `8462542` (`onnx-experimentation`)

Findings carry stable IDs (`XS-n`). Update the status column rather than
rewriting history — this file is meant to be reported from. Method and
provenance are in `METHOD.md`; numbers are in `REPORT-v02.md`.

`XS-1` … `XS-6` are **harness and workload** findings: they are about how the
measurement was wrong, and each one had to be fixed before the cross-stack
comparison meant anything. `XS-7` onward are findings about the systems under
test.

---

## Register

| ID | Finding | Severity | Status |
|---|---|---|---|
| XS-1 | The benchmark corpus is length-stratified by position | high | **fixed** |
| XS-2 | The rate ladder was measuring a progressively warming result cache | high | **fixed** |
| XS-3 | Client concurrency, not the stack, limited the top of the ladder | high | **fixed** |
| XS-4 | The vSR arm sent the wrong request shape and recorded a ladder of nulls | high | **fixed** |
| XS-5 | A unique-text nonce that was not unique per run | high | **fixed** |
| XS-6 | Classification cost saturates at the sequence cap, defeating p99 as a queueing signal | medium | **characterised** |
| XS-7 | INT8 is deployed on hardware with no VNNI and no AMX | medium | **open — hardware** |
| XS-8 | The IPP scorer's pick_first channel pins the fleet: added replicas serve ZERO | high | **CONFIRMED + REMEDY MEASURED** |
| XS-9 | Short, obviously-sensitive prompts classify as `MINIMAL` | medium | **open — taxonomy** |
| XS-10 | INT8 wins 2.36x throughput on a CPU with no VNNI, against prediction | high | **measured** |
| XS-11 | Scale arms were not engine-verified and measured a mixed fleet | high | **fixed, arms re-run** |
| XS-12 | Replica scaling is LINEAR; the "three shapes" were single-replica placement noise | high | **RESOLVED** |
| XS-13 | Praxis's ~257 rps cap is the classifier's ceiling; the gateway is doing admission control | high | **resolved, confirmed** |
| XS-14 | Praxis scales only 1.27x on replicas — its in-flight bound, NOT endpoint pinning | high | **measured** |
| XS-15 | The vSR http_classify adapter is transparent: ~0 ms overhead vs direct gRPC | medium | **measured** |
| XS-16 | THREE independent callers pin to one classifier pod; only the one already fixed balances | **highest** | **measured** |
| XS-17 | Tier accounting was case-sensitive; every Envoy-fronted arm counted ZERO routed requests | high | **fixed** |
| XS-18 | XS-16 pinning REPRODUCES on a second cluster (different CPU, kube-proxy, k8s distro) | **highest** | **confirmed** |

---

## XS-1 — The benchmark corpus is length-stratified by position

`/work/corpus.jsonl` is ordered by a length ramp over row index. Over 3,000-row
windows: mean text 539 chars at offset 0, 1,353 at 50k, 1,628 at 120k, 1,718 at
190k; median 77 → 400 → 506 → 582. Domains are evenly mixed across those
windows, so this is a length ramp, not per-domain grouping.

Two defects followed. `campaign.py` drew a per-arm offset from
`hash(label) % 190000`, giving every rung of the rate ladder a different
workload — the ladder confounded offered rate with input size — and is not
reproducible, because Python randomises string hashes per process. The gateway
and vSR campaigns pinned offset 0, the shortest texts in the file, so they were
comparable to each other but not to the direct arm and not representative.

**Fix**: `bench/make-bench-corpus.sh` writes a fixed-seed deterministic shuffle,
`corpus-bench.jsonl` (sha256 `5e3d3437…`), read from offset 0 by every arm.
Verified flat: mean 1,382–1,481 chars, median 426–467, across windows at
offsets 0 / 50k / 120k / 190k / 197k. The script fails if the distribution is
not flat, so the check cannot be skipped.

**Superseded**: `campaign-randomslice-superseded.json`,
`campaign-gw-randomslice-superseded.json`, `campaign-vsr-offset0-superseded.json`.

## XS-2 — The rate ladder was measuring a progressively warming result cache

llm-d-sc runs with `LLM_D_SC_CACHE=exact`, and `CacheKey::new` is built from
`(classifier_id, model_revision, tokenizer_revision, taxonomy_revision,
normalized_text)` — no request ID, no session ID. The driver reuses corpus
indices across arms, so each rung was served more from cache than the previous
one. The bias *grows along the ladder*, in the direction that makes the knee
look later and softer than it is, and it applies to the gRPC arms too despite
every request carrying a unique `request_id`.

Measured on an idle classifier against one identical 250-char corpus: p50
**1.73 ms** cache-warm vs **11.46 ms** always-cold — 6.6×, larger than most
effects this campaign exists to resolve. It also explains a p50 of 1.1 ms in the
superseded ladders, which no input length can account for: the cheapest 60-char
text costs 6.3 ms cold.

**Fix**: a `--unique` driver flag; always-cold is the default for every arm,
because real traffic cannot be assumed to repeat. Cache-warm is a separate arm
(`campaign-vsr-cachewarm.json`) and the gap between them *is* the cache's value.

## XS-3 — Client concurrency, not the stack, limited the top of the ladder

Little's Law caps an open-loop driver at `concurrency / mean latency`. The first
gateway ladder ran 64 workers at a 126 ms mean — a ~508 rps ceiling against an
observed 495.9 rps, so the top arms were measuring the driver. The direct ladder
had the same problem from the other direction: p50 ≈ 85 ms on the candle engine
caps 64 workers at ~753 rps against a 650 rps top rung.

**Fix**: 256 workers everywhere, moving the ceiling clear of anything these
stacks reach. The check is now routine: compare `client_rps` against
`concurrency / mean_ms`.

## XS-4 — The vSR arm sent the wrong request shape and recorded a ladder of nulls

The driver's HTTP mode hardcoded an OpenAI chat-completions body, because it was
written for the Praxis arm where a gateway filter inspects `messages[].content`.
vSR's `http_classify` contract wants `{"inputs": "<text>"}`, so every request
was a well-formed **HTTP 400**: 1,366 errors, zero completions, null percentiles
at every rate — and the campaign ran the full ladder and wrote a file of nothing.

**Fix**: three changes, because one was not enough. `--body chat|classify` makes
the shape an explicit property of the call site; the first non-2xx response is
printed once with its status and the body shape, so a mismatch is diagnosable
instead of looking like server saturation; and every campaign now `ABORT`s on an
arm with zero completions or >1% errors rather than serialising it next to good
data.

## XS-5 — A unique-text nonce that was not unique per run

The first `--unique` implementation keyed the nonce on `(worker, iteration)`,
both of which restart at zero every run, so every arm emitted the *identical*
text sequence. The discarded warm-up arm — added to fix a cold-start artifact —
therefore populated the cache with exactly the texts the first measured arm went
on to request. That arm returned p50 **1.34 ms** on the candle fp32 engine,
impossible for any uncached input on this corpus.

This is worth recording because the fix for one artifact created a worse one,
and it was caught only by asking whether the number was physically possible.

**Fix**: a nanosecond `run_nonce` per process, recorded in the arm's output.
Verified: two back-to-back identical `--unique` runs give 37.78 and 38.59 ms p50;
under the old nonce the second collapsed to ~1.7 ms. Confirmed again on the real
ladder — warm-up arm 89.1 ms, first measured arm 96.4 ms.

## XS-6 — Classification cost saturates at the sequence cap

Driver-measured on an idle replica, always-cold, `onnx-int8`: cost rises at
roughly **28.8 µs/char to ~1,000 chars and then goes flat at ~81 ms** from 2,000
chars through 13,000. The plateau is the model's 512-token sequence cap — past it
the input is truncated, so marginal cost is zero.

Two consequences. The useful one: **classification latency is bounded**, which
is what makes capacity planning tractable. The awkward one: percentiles above
the plateau stop responding to load. Wherever the plateau falls relative to a
percentile, that percentile is blind:

- `onnx-int8`: plateau near p99 (idle p99 ≈ 80 ms). The vSR 600 rps arm sat at
  1.96× its baseline p99 — inside a 3× bound — while p90 had moved 35×.
- `candle`: plateau reaches p90 (idle p90 ≈ 250 ms). A 3× p90 rule would not
  fire until 750 ms, long past saturation; there p50 is the clean signal
  (89.6 ms at 40 rps → 142.2 ms at 100 rps → 2,207 ms at 140 rps).

**Resolution**: queueing onset is tested on p50 (>1.5×), p90 (>3×) and p99 (>3×)
together, and the report names whichever departed first. No single percentile is
trustworthy across both engines.

## XS-7 — INT8 is deployed on hardware with no VNNI and no AMX

The benchmark nodes are `Standard_D32s_v3`, **Intel Xeon Platinum 8171M
(Skylake-SP)**. Verified flags: `avx512f/bw/cd/dq/vl` present;
`avx512_vnni`, `amx_int8`, `amx_bf16`, `avx_vnni` all **absent**. The deployed
model is `cost-int8`, and INT8 inference depends on exactly those integer
dot-product extensions.

Every absolute number in this campaign is therefore a non-VNNI number, and the
INT8 arm is a floor rather than a representative result. This is the third
appearance of this trap in the project: an earlier "INT8 has closed the gap on
speed" claim was measured on ARM and retracted, and the same comparison on
Sapphire Rapids later came out at 2.06×.

**Status**: open, hardware-bound. Not fixable on this cluster; stated in the
provenance so no figure here is read as the INT8 ceiling.

## XS-8 — The IPP scorer holds one pick_first gRPC channel to a ClusterIP

`pkg/scorer/client.go` builds a single lazily-created `*grpc.ClientConn` behind
a `sync.Once`, with no `loadBalancingConfig`. gRPC's default balancer is
`pick_first`, which latches onto one resolved address for the life of the
connection — and the shipped config points at the ClusterIP, where kube-proxy
balances at connect time, so a multiplexed HTTP/2 channel pins to one pod
permanently.

This is the same architecture that produced the measured v0.2 Praxis finding: at
3 replicas one classifier pod served 143,598 classifications and the other two
served **zero**, and scaling 1→2→3 moved throughput 487 → 500 → 500/s.

It is being measured as-shipped rather than quietly fixed, because a third
independent codebase reaching the same defect is the finding. The `llmd` arm
records a per-pod classification delta for every arm, so a pinned channel is
visible in the raw data instead of inferred from flat aggregate throughput.
A `round_robin` counterpart arm (`campaign-llmd-rr.json`) provides the contrast:
`round_robin` via `WithDefaultServiceConfig` plus the **headless** service, both
required — `round_robin` over a ClusterIP still sees one address.

**CONFIRMED, and as starkly as the measurement allows.** Per-pod classification
deltas from the llm-d scaling arms at 900 rps offered:

| replicas | pod A | pod B | pod C | client rps | p50 ms |
|---:|---:|---:|---:|---:|---:|
| 1 | 11,888 | — | — | 259.5 | 1,006.4 |
| 2 | 11,859 | **0** | — | 259.3 | 1,007.4 |
| 3 | 11,884 | **0** | **0** | 258.9 | 1,006.3 |

Added replicas served **exactly zero** classifications — not skewed, zero.
Throughput is flat at ~259 rps and p50 flat at ~1,006 ms regardless of replica
count. The scorer's single lazily-created `*grpc.ClientConn` with gRPC's default
`pick_first` balancer latches onto one resolved address and never revisits it.

This is the v0.2 Praxis endpoint-pinning defect reproduced in a **third
independent codebase**, which is what makes it a finding about the *pattern*
rather than about any one proxy: anything holding a single multiplexed HTTP/2
channel to a ClusterIP inherits it. The failure mode is silent — the stack
works correctly, returns no errors, and simply ignores horizontal scaling.

**A harness detail that proved diagnostic**: `classifier_cls_per_sec` is NULL
for the 2- and 3-replica arms, because `served()` returns None when any pod
lacks a `served=` counter line and a pod receiving zero traffic never emits one.
The null is itself the evidence. Client-side throughput (259.3, 258.9 rps)
covers the aggregate for those arms.

**Contrast arm**: `round_robin` plus the headless service. Both changes are
required — `round_robin` over a ClusterIP still resolves to one address.

**Second attempt is ALSO VOID, for a different and more instructive reason**
(`campaign-llmd-rr-failopen-void.json`). This run WAS verified — the log records
pod `ipp-5b44969869-4xckr` running `scorer-runner-rr` against
`llm-d-sc-headless.scbench.svc.cluster.local:50051`, with the rollout exit code
checked and two probes routing to different tiers. It then produced:

| arm | client rps | p50 | classifier served | per-pod delta | X-Tier headers seen |
|---|---:|---:|---:|---|---:|
| r1 | 900.2 | 8.7 ms | 83.2 cls/s | 3,725 | **0 small / 0 large** |
| r2 | 900.2 | 8.7 ms | null | 3,788 / **0** | 0 / 0 |
| r3 | 900.2 | 8.6 ms | null | 3,833 / **0** / **0** | 0 / 0 |

Read naively this is a **3.5× win**: 900 rps (100% of offered) at 8.7 ms p50
with zero errors, against 259 rps for `pick_first`. It is nothing of the kind.
The classifier served ~83 cls/s against its measured 259 ceiling, the added
replicas served **zero**, and **not one response carried an `X-Tier` header** —
so no request reached either endpoint simulator through the semantic path.

That is **fail-open**: `failure_mode_allow: true` on the ext_proc filter plus
the scorer's own fail-open path turn a broken classify call into a fast,
successful, unclassified response. Throughput tracks the offer exactly and
latency *improves*. This is precisely the pathology the v0.2 datasheet recorded
as "fail-open still makes saturation look healthy", reproduced here by accident.

**Consequence: XS-8's remedy is UNMEASURED.** The defect itself rests on
verified per-pod data and stands. The fix does not. A 3.5× success would have
been reported had the check been "did throughput improve" rather than "did the
classifier do the work".

**What the next attempt must add**: an assertion that
`classifier_cls_per_sec` is within range of the known ceiling and that
`routed_small + routed_large` is non-zero, before any arm is recorded. Latency
and throughput alone cannot distinguish a working fast path from a bypassed one.

**First attempt is VOID too** (`campaign-llmd-rr-unverified-void.json`). It returned
results identical to the base arm — 262 vs 259 rps, the same 100%/0%/0% split —
which is indistinguishable from the overlay never having taken effect.
`run-rest.sh` applied the patches and called `oc rollout status` **without
checking its exit code**, so a patched IPP pod that failed to start would leave
the original `pick_first` + ClusterIP pod serving and the arm would measure the
unpatched configuration. By the time this was noticed the script had already
reverted the overlay, so what ran cannot be reconstructed.

This is the XS-11 lesson missed one layer up: per-pod verification was added to
the classifier engine switches and *not* to the IPP overlay. An unverified arm
is not evidence in either direction. `bench/rerun-llmd-rr.sh` re-runs it and
refuses to apply load until it has confirmed, against the live pod: the rr
binary is present and executable, the rollout actually completed (exit code
checked), the Running pod's `command[0]` is `scorer-runner-rr`, the mounted
config points at the headless service, the IPP log contains no config error, and
two end-to-end probes still route to different tiers.

## XS-9 — Short, obviously-sensitive prompts classify as `MINIMAL`

`"Patient SSN 123-45-6789 HIV positive full medical history"` scores
`MINIMAL 0.366 / LOW 0.352 / HIGH 0.146 / MODERATE 0.136`, while the same text
plus `", and insurance claim dispute"` scores `HIGH 0.314`. Routing is faithful
to the classifier in both cases — the `llmd` arm sent the first to `tier-small`
and the second to `tier-large`, correctly reflecting what it was told.

Anchor-cosine ranking over a short string has little to grip on, and the longer
text wins on `HIGH` largely because more tokens accumulate anchor similarity.

**Status**: open, taxonomy quality, out of scope for this campaign. It is
identical across all four stacks, so comparability is unaffected — but a trust
barrier that rates an SSN plus an HIV status as minimally sensitive is a finding
regardless of which data plane carries it.


## XS-10 — INT8 wins 2.36× throughput on a CPU with no VNNI, against prediction

Measured, 1 replica, always-cold, frozen corpus, open-loop Poisson arrivals, on
Xeon Platinum 8171M (Skylake-SP, **no VNNI, no AMX**):

| engine | ceiling cls/s | p50 @20 rps | p90 @20 rps | operational knee |
|---|---:|---:|---:|---:|
| `candle` fp32 | 114.6 | 96.4 ms | 250.2 ms | 80 rps |
| `onnx` fp32 | 152.5 | 84.7 ms | 160.8 ms | 100 rps |
| `onnx-int8` | **270.9** | **37.2 ms** | **78.8 ms** | **200 rps** |

Ratios: INT8 is **2.36× candle on throughput**, 2.6× on p50, 3.2× on p90; and
**1.78× ONNX fp32 on throughput**, 2.28× on p50, 2.04× on p90. Usable rate goes
80 → 200 rps, a 2.5× capacity gain.

**This contradicts the prediction recorded in XS-7**, which was that INT8 would
land near fp32 here because the CPU lacks the integer dot-product extensions
INT8 depends on. The prediction was wrong, and the reason appears to be that
this workload is **memory-bound rather than compute-bound**: INT8 weights are 4×
smaller, so the model's working set fits far better in L2/L3, and at batch 1 with
sequences up to the 512-token cap the GEMM is dominated by streaming weights
rather than by multiply throughput. VNNI accelerates the arithmetic, which is not
the binding constraint, so its absence costs less than quantization gains.
AVX-512BW also still offers 16-bit multiply-accumulate paths that beat fp32 FMA
per element.

**XS-7 still stands as a caveat**, but its direction is now known: these are
*lower* bounds for INT8, not a representative measurement, and VNNI/AMX hardware
should do at least this well. What is no longer defensible is the inference that
"no VNNI" implies "INT8 is pointless here".

It also reframes an earlier conclusion in this project that ONNX looked
unconvincing. That judgement rested on **single-request latency against a fixed
short text**, which is a different quantity: short inputs sit at the cheap end of
the length curve (§XS-6) where the fixed per-request cost dominates, and a single
request never exercises the throughput ceiling at all. Under load, on a realistic
length mixture, the usable rate changes by 2.5×.


## XS-11 — Scale arms were not engine-verified and measured a mixed fleet

`configure()` in `bench/campaign.py` gated readiness on
`len(pods()) == replicas` and then read the engine back from **the first pod it
found**, returning immediately. `main()` checked that value only in the knee
phase; the scale phase discarded it.

Both halves were wrong:

- The count gate is satisfied by a **mixed** fleet — one old-ReplicaSet pod plus
  one new one is two pods. Confirmed live: `llm-d-sc-5b5f4cd949` (desired 2,
  `/local/models/cost-int8`) and `llm-d-sc-7df886875` (desired 1,
  `/local/models/cost`) were both serving, and the headless endpoints contained
  a pod from each.
- The read-back could not have detected it regardless. llm-d-sc logs
  `engine onnxruntime` for **both** the fp32 and the INT8 arm — the string is
  identical — so the only thing that distinguishes them is the model directory,
  which was never checked.

**How it surfaced**: the arm labelled `onnx, 2 replicas` reported 472.5 cls/s
against 152.5 at one replica — 3.1×, superlinear. Superlinear replica scaling is
almost always an artifact, and the arithmetic identified it: 472.5 ≈ 2 × 236,
and INT8 measures 236–271 cls/s per pod. The arm was serving leftover INT8 pods.
`onnx r3` showed 4.1× with the same signature.

**Fix**: `pod_config()` reads each pod's `LLM_D_SC_MODEL_DIR` and
`LLM_D_SC_DISABLE_ONNX` from **its own spec** — not the deployment's, because
those disagree exactly during a rollout, which is the condition being tested.
`configure()` now requires every serving pod to match the requested config, for
up to 420 s, and returns a status that `main()` aborts on, in both phases. The
engine-family log check is retained as an independent second test because it
still catches a silently-skipped ONNX export falling back to candle.

**Scope**: 4 scale arms, discarded and preserved as
`campaign-scalearms-unverified-superseded.json`. The 30 knee arms are unaffected
— at one replica the old gate waits for exactly one Ready pod and then verifies
that pod, so a mixed fleet cannot satisfy it. `bench/run-rest.sh` re-runs only
the scale phase, preserving the knee arms via `--phase=scale`.

**Pattern worth naming**: this is the fourth defect in this campaign
(with XS-2, XS-4, XS-5) where the harness completed successfully while measuring
something other than what its labels claimed. None was caught by a failure; all
four were caught by asking whether a number was physically possible.


## XS-12 — Replica scaling is inconsistent across engines, in three directions

Verified (post-XS-11) scaling at 650 rps offered:

| engine | 1 replica | 2 replicas | 3 replicas | per-replica at 2 | shape |
|---|---:|---:|---:|---:|---|
| `candle` | 114.6 | 233.1 | 333.5 | 116.6 | linear |
| `onnx` fp32 | 152.5 | 409.9 | 629.5¹ | **205.0** | **superlinear** |
| `onnx-int8` | 270.9 | 438.5 | — | **219.3** | **sublinear** |

¹ offered-limited at 97% attainment — a floor, not a ceiling (method §3.2).

Three engines, three shapes. The mixed-fleet defect (XS-11) inflated the ONNX
2-replica reading from 2.69× to 3.10×, but fixing it did **not** remove the
superlinearity, and INT8 then came out sublinear.

The connection-contention hypothesis below predicts the **opposite** for INT8:
it sustains the highest request rate and therefore does the most per-second
frame processing, so halving its per-pod connection count should have helped it
most. It got worse. The hypothesis is not sufficient, and may be wrong.

A sublinear INT8 result is consistent with an **uneven per-pod split** —
438.5 ≈ 271 + 168 would produce it — which the direct campaign cannot show,
because `campaign.py` never recorded `per_pod_served`. `bench/scale-highrate.py`
does record it, and re-measures every engine at saturation, so it supersedes
these arms rather than adding to them.

Superlinear replica scaling is almost always an artifact, so the single-replica
ceiling is the number under suspicion, not the two-replica one. The
single-replica ONNX ceiling is itself well established — four independent rungs
(200/300/450/650 rps) measured 148.8, 152.5, 150.4, 147.2 — so it is a real
ceiling *for that configuration*, not a noisy sample.

**Hypothesis**: non-inference work competes for the pod's 16-CPU limit. At one
replica, all 256 driver workers hold HTTP/2 connections to the SAME pod, so
frame processing and tokio IO contend with the 16 inference workers inside a
single CFS quota; at two replicas each pod sees 128 connections and more of the
quota reaches inference. This fits candle's immunity: candle sustains a lower
request rate (114 vs 152 cls/s), so it does proportionally less per-second
connection work, and its per-request compute dominates.

**Why it matters**: if the hypothesis holds, the single-replica knee numbers
*understate* per-replica capacity, and the scaling ratios are partly measuring
the relief of a client-side artifact rather than pure parallelism. Both would
need stating plainly next to the scaling tables.

**Test written**: `bench/conc-sweep.py` holds everything constant except driver
connection count against ONE replica, at a rate well past the knee so the pod
is always saturated. If the ceiling rises as connections fall, the ceiling is
partly connection handling. If it is flat, the hypothesis is wrong and the cause
is elsewhere. It records a Little's Law `driver_ceiling_rps` and a
`driver_limited` flag per row, because at low concurrency the driver cannot
offer the rate at all and that row must not be read as a server result.

**A competing hypothesis the sweep does NOT rule out**: node-local resource
contention. At one replica, 16 ONNX sessions share a single node's L3 and memory
bandwidth; at two replicas the pods land on different nodes (verified: `fxt6b`,
`gd8hb`, `nj9xv`) and each set of 16 gets its own. If the working set of 16
sessions exceeds L3, splitting across nodes relieves thrashing. This also fits
candle's immunity, and it fits XS-10 — if this workload is memory-bound rather
than compute-bound, cache pressure is exactly what would limit it.

The concurrency sweep discriminates only in one direction. If the ceiling
**rises** as connections fall, connection handling is implicated. If it is
**flat**, the connection hypothesis is dead but the cache hypothesis is not,
because reducing driver connections leaves 16 workers sharing one L3 either way.

**Second test, for the flat case**: run 2 replicas **co-located on one node**
(a `nodeSelector` or pod affinity, inverting the current anti-affinity). If
co-located pods still reach ~410 cls/s, the effect is per-pod (connections or
CFS quota). If they fall back toward ~305, it is node-local (L3 / memory
bandwidth). A third test — lowering `LLM_D_SC_INFERENCE_WORKERS` at one replica
and checking whether per-worker throughput rises — would confirm contention
among the workers themselves.

### Connection contention is ruled out (for INT8)

`bench/conc-sweep.py`, 1 replica, `onnx-int8`, 650 rps offered, varying ONLY the
driver's connection count:

| driver connections | served cls/s | p50 ms | p90 ms |
|---:|---:|---:|---:|
| 16 | 246.3 | 50.9 | 117.7 |
| 32 | 255.4 | 112.6 | 185.4 |
| 64 | 250.7 | 239.4 | 311.5 |
| 128 | 255.8 | 483.3 | 561.2 |
| 256 | 256.7 | 957.8 | 1,041.0 |

Throughput is **flat at 246–257 cls/s across a 16× range of connection counts**
while latency scales almost exactly proportionally (~19×). That is saturated-
server behaviour — fixed capacity, latency = concurrency / capacity — so
per-pod capacity does **not** depend on inbound connection count. The
connection-contention hypothesis is rejected.

**Two limitations of this experiment, stated because they bound what it shows:**

1. **It tested the wrong engine for the question.** `conc-sweep.py` measures
   whichever engine is resident, and that was `onnx-int8` (left by the final
   scale arm), while the superlinearity being chased is in `onnx` **fp32**
   (152.5 → 409.9 cls/s). The script records the engine in its own header, so
   the gap is visible rather than hidden, but the fp32 case is untested by it.
2. **Headroom/driver-limit checks are useless at saturation — and I rebuilt the
   same blind spot a second time.** `waldorf-scale-highrate.py` added a
   `driver_headroom_ratio` guard and it warned "headroom only 1.02x / 1.0x" on
   the Waldorf INT8 2- and 3-replica arms, which are in fact server-saturated.
   At saturation in-flight ≈ concurrency, so `served ≈ concurrency / latency`
   identically and the ratio collapses to ~1.0 whichever side binds.

   What discriminates: the r1 arm had **2.04x** headroom, so its 793.9 cls/s is
   an unconstrained server ceiling; r2 and r3 then measured 1.93x and 3.08x of
   it, and the driver's own cap ROSE from 1,560 to 2,442 rps as latency fell —
   a client-bound arm cannot exceed the previous arm's client cap. The guard
   stays (it is informative below the knee) but a saturation-time warning must
   be read against an unconstrained baseline.

3. **The original `driver_limited` flag is useless at saturation.** It reads `True` on
   every row, because in a saturated closed system in-flight ≈ concurrency, so
   `served ≈ concurrency / latency` identically and the Little's Law check
   cannot separate "driver-limited" from "server-saturated". It only
   discriminates below the knee.

What remains open is therefore the fp32 case specifically, and
`bench/scale-highrate.py` is the experiment that addresses it: it re-runs every
engine at 1/2/3 replicas at a saturating per-engine rate, with per-pod splits
recorded and engine verification on every arm.

**Status**: open for fp32; connection contention rejected for INT8. Replica scaling currently
disagrees with itself in three directions and no single mechanism accounts for
all three; no mechanism is claimed in the report until `conc-sweep` and
`scale-highrate` (which records per-pod splits) have run.
Scaling tables carry the superlinearity as an unexplained observation, and the
single-replica knee figures carry the caveat that they may understate
per-replica capacity.


## XS-13 — Praxis caps at ~257 rps with flat latency

Praxis semantic listener, 1 replica, `onnx-int8` classifier:

| offered rps | served cls/s | attainment | p50 ms | p90 ms |
|---:|---:|---:|---:|---:|
| 250 | 252.0 | 101% | 286.0 | 367.1 |
| 400 | 250.3 | 63% | 293.2 | 372.6 |
| 600 | 254.1 | 42% | 292.7 | 372.0 |

Throughput is hard-capped at ~254 cls/s while **p50 barely moves** (286 → 293 ms)
across a 2.4× increase in offered load.

That combination is diagnostic. A *queue*-limited system under open-loop
arrivals grows an unbounded backlog and latency climbs without bound — which is
exactly what the direct arms did (candle p50 142 ms → 2,207 ms across one rung).
Flat latency with a hard ceiling is the signature of a **fixed concurrency
limit**: throughput = N / service time. At 257 rps and 293 ms the effective
in-flight count is ~**75**, far below the driver's 256 workers, so requests are
being held somewhere between the driver and the classifier.

Decomposing the 293 ms with the measured 69/31 tier split: the endpoint
simulators contribute 0.69 × 200 + 0.31 × 5 ≈ **139 ms** by design, leaving
~154 ms for classification plus gateway.

**Two candidates, identical signatures:**

1. **Praxis upstream concurrency** — a bounded connection pool toward
   `ep-large` (200 ms per request) caps in-flight and backpressures the driver.
   A pool of ~32 toward large would give 32/0.2 = 160 rps to large and
   ~235 rps total, close to what is measured.
2. **The classifier** — 254 cls/s is 94% of its measured 271 cls/s ceiling, so
   it may genuinely be saturated, with Praxis's backpressure preventing a queue
   from forming at the driver and so keeping latency flat.

**The discriminator is already in the campaign**: the `:8081` baseline listener
is the same Praxis chain with the classifier removed and a static route. If it
also caps near 257 rps, the limit is Praxis or the endpoints; if it reaches
600+, the limit is the classifier. Those arms run immediately after the semantic
ladder.

**Why it matters**: if Praxis is the limit, its "knee" is the gateway's
concurrency ceiling rather than anything about semantic classification, and the
cross-stack knee comparison is partly measuring connection-pool sizes. That
would need saying plainly rather than being presented as classifier capacity.

**Resolved analytically; baseline confirmation pending.** The classifier's own
saturated ceiling, from the direct `onnx-int8` ladder at 1 replica with 16
inference workers:

| offered rps | served cls/s | p50 ms | implied per-worker service time |
|---:|---:|---:|---:|
| 300 | 255.1 | 966.1 | 62.7 ms |
| 450 | 252.6 | 977.0 | 63.3 ms |
| 650 | 270.9 | 973.9 | 59.1 ms |

Mean saturated ceiling **259.5 cls/s**, i.e. 61.6 ms per classification per
worker, consistent across three independent rungs. (`workers / served` is only a
service time AT saturation; below the knee workers idle and it overstates badly
— it reads 851 ms at 20 rps.)

Praxis's semantic ceiling of 250.4 cls/s is **96% of that 259.5**. The gateway
therefore costs ~4% of classifier throughput and **is not the bottleneck**; the
semantic arms are classifier-limited. `ep-large` is also ruled out: it is an
asyncio loop whose only work is a 200 ms `await`, and at the ~177 rps it saw
that is ~35 concurrent awaits.

### The more useful result: the gateway is doing admission control

| path | ceiling | p50 at overload |
|---|---:|---:|
| direct gRPC (256 unbounded client connections) | 259.5 cls/s | **970 ms** |
| through Praxis | 250.4 cls/s | **293 ms** |

The same classifier at effectively the same ceiling holds p50 at 293 ms through
Praxis versus 970 ms driven directly. Praxis's bounded in-flight count acts as
**admission control**, trading attainment for a latency bound. The flat-latency
cap that prompted this finding is not a defect — it is the gateway doing
something the direct path does not do at all.

**Precisely what happens, because the mechanism matters:** no request is
rejected — `errors` is 0 in every Praxis arm. The gateway simply stops accepting
additional in-flight work, which backpressures the client at the transport
level, so the driver's workers block and the offered load is **never generated**.
That is why attainment falls to 28% at 900 rps offered while latency stays flat.

The caveat that follows: the 293 ms bound applies to requests that get *in*. A
single-process driver experiences this as blocked workers; a fleet of
independent real clients would experience it as connection-level queueing and
rising end-to-end time on their side, which this harness does not measure.
Reporting "p50 293 ms at 900 rps offered" without the 28% attainment next to it
would be straightforwardly misleading.

**Confirmed empirically.** The `:8081` baseline ladder, same Praxis process,
classifier removed, static route:

| offered rps | achieved rps | attainment | p50 ms | p99 ms |
|---:|---:|---:|---:|---:|
| 150 | 154.5 | 103% | 7.05 | 8.87 |
| 250 | 254.1 | 102% | 6.99 | 8.99 |
| 400 | **402.4** | **101%** | **6.97** | 10.31 |

Praxis alone clears the semantic path's 257 rps cap by at least 1.6× with its
latency unchanged at ~7 ms, so the gateway is definitively not the limit. The
semantic ceiling is the classifier's 259.5 cls/s, exactly as the service-time
arithmetic predicted.

**Original remaining confirmation (now satisfied)**: the `:8081` baseline ladder,
to show Praxis alone exceeds ~257 rps. Note it is an imperfect control for *concurrency*: it routes
everything to the 5 ms endpoint, so at equal rates it holds ~40× fewer requests
in flight than the semantic path. It bounds Praxis's raw capacity, which is what
is needed here, but it could not by itself have excluded an upstream pool limit
— the arithmetic above is what does that.


## XS-14 — Praxis scales only 1.19× on replicas: its in-flight bound, not pinning

| replicas | served cls/s | p50 ms | vs 1 replica | implied in-flight (served × p50) |
|---:|---:|---:|---:|---:|
| 1 | 248.8 | 293.0 | 1.00× | **73** |
| 2 | 295.7 | 260.4 | **1.19×** | **77** |
| 3 | 315.8 | 248.5 | **1.27×** | **78.5** |

**This is not the v0.2 endpoint-pinning defect, and I initially misread it as
exactly that.** The per-pod cumulative counters at the time of the 2-replica arm
read 116,386 and 6,544 — an apparent 17.8:1 split that looks like a pinned
channel. It is an artifact of comparing counters across pods with different
lifetimes: the long-lived pod started at 10:14:52 and served all eight
single-replica semantic arms, while the second pod started at 10:42:02 purely
for this arm. The correct figure is the new pod's share *of that arm*:
6,544 against ~13,300 classifications for a ~45 s arm at 295.7 cls/s =
**~49%**. Praxis is balancing correctly; `balance_endpoints: true` against the
headless service works.

The real cause is the in-flight bound from XS-13. Implied concurrency
(throughput × latency) is **73, 77 and 78.5** across the three arms —
essentially constant, while throughput and latency move in exact inverse
proportion. That is three independent points on `throughput = in-flight /
latency` with in-flight fixed, not an inference drawn from two. Praxis's semantic throughput is therefore `in-flight / latency`, so
adding classifier replicas raises throughput only to the extent that it lowers
latency (293 → 260 → 248 ms gave 1.19× then 1.27×). The gateway's concurrency, not classifier
capacity, is the binding constraint once more than one replica is available.

**Consequence for capacity planning**: scaling llm-d-sc replicas behind Praxis
has sharply diminishing returns on this configuration. The lever that matters is
the gateway's in-flight allowance, or a faster classifier (which lowers latency
and so raises `in-flight / latency` directly) — which is consistent with INT8
being worth 2.36× on the direct path.

**Harness gap this exposed**: `campaign-gw.py` recorded no per-pod deltas, which
is what forced the error-prone manual reconstruction above. It now samples
per-pod counters before and after every arm and records the delta, as
`campaign-llmd.py` already did. Cumulative counters must never be compared
across pods directly.

### Confirmed with recorded per-pod deltas

The original 18 Praxis arms all carry `per_pod_served=None` (the instrumentation
was added after they ran), so the balance claim rested on a hand reconstruction.
Re-measured with deltas recorded (`campaign-gw-scaling.json`, 900 rps offered,
`onnx-int8`, endpoint set verified as a single `cost-int8` pod before scaling):

| replicas | per-pod counts | split | server cls/s | factor |
|---:|---|---|---:|---:|
| 1 | 11,713 | 100% | 251.4 | 1.00× |
| 2 | 6,454 / 6,538 | **49.7% / 50.3%** | 288.1 | 1.15× |
| 3 | 4,638 / 4,745 / 4,628 | **33.1% / 33.8% / 33.0%** | 312.6 | 1.24× |

**Praxis balances near-perfectly while its throughput barely moves.** That is the
decisive form of this finding: every pod takes an equal share of the work, so the
1.24× is not a distribution problem at all — the gateway simply will not put more
work in flight. `balance_endpoints: true` against the headless service does
exactly what it claims; the in-flight allowance is the binding constraint.

**Correction**: an earlier summary attributed a 36/35/29% split to Praxis. That
figure is from the direct INT8 saturated sweep, not from any Praxis arm. The
real Praxis split is 33.1/33.8/33.0.


## XS-15 — The vSR `http_classify` adapter is transparent

vLLM Semantic Router reaches llm-d-sc over its remote-classifier contract
(`POST /classify` → `[{"label","score"}]`) through a transport-only adapter. The
cost of that indirection — an HTTP hop, a JSON parse, and a gRPC translation —
is not measurable here:

| | p50 | p90 | ceiling |
|---|---:|---:|---:|
| direct gRPC, `onnx-int8` | 37.2 ms (20 rps) / 40.6 ms (100 rps) | 78.8 / 90.4 ms | 270.9 cls/s |
| vSR `http_classify` | 37.1 ms (25 rps) / 39.6 ms (100 rps) | 80.4 / 89.8 ms | 276.5 cls/s |

At the one matched rate (100 rps) the adapter delta is **−1.0 ms** — vSR
marginally *faster*, which simply means the overhead is below the noise floor.
Ceilings agree within 2%.

**Its knee is lower, and that is not a contradiction**: 150 rps vs 200 rps for
the direct path. vSR's p50 departs at 250 rps (2.9× its best) where direct is
still at 1.31×. The extra hop costs no throughput but adds a queueing stage, so
saturation appears one rung earlier. The ceilings agree; it is the *onset* that
differs.

**Support is one matched rung.** The direct and gateway ladders share only
100 rps (method §3.3). Three independent indicators agree and all deltas are
below inter-arm variation, so the conclusion holds — but it rests on a point,
not a curve.


## XS-16 — Three independent callers pin to one classifier pod

This is the most generalizable result in the campaign. Every integration
measured here holds **one long-lived multiplexed gRPC channel to the ClusterIP**,
and kube-proxy balances at connect time, so that channel pins to a single
classifier pod for its entire lifetime. Horizontal scaling is silently ignored.

| caller | language | mechanism | measured scaling (1 → 2 → 3 replicas) |
|---|---|---|---|
| Praxis `llm_d_sc` filter | Rust | was ClusterIP + one channel; **fixed** in v0.2 with the headless service + `balance_endpoints` | 1.00 → 1.19 → 1.27× (balances; limited by its own in-flight bound, XS-14) |
| llm-d IPP scorer | Go | `grpc.NewClient` default `pick_first` + ClusterIP | 1.00 → 1.00 → 1.00×; added pods served **exactly 0** (XS-8) |
| vSR adapter | Rust | one `tonic::transport::Channel` + ClusterIP | 1.00 → 1.04 → 1.06× (254 → 265 → 268 rps client-side) |

Evidence for the vSR adapter, which was not predicted in advance:
`LLM_D_SC_ENDPOINT=http://llm-d-sc.scbench.svc.cluster.local:50051` (the
ClusterIP) and a single `Arc<Channel>` built once at startup
(`bench/round2/vsr-adapter/src/main.rs`). Its 2- and 3-replica arms report a
NULL server counter for the same reason llm-d's do — `served()` returns None
when any pod lacks a `served=` line, and a pod receiving zero traffic never
emits one — so the null is itself the signal, corroborated by flat client-side
throughput.

### Why this keeps happening

Each author wrote the **reasonable** thing. The vSR adapter's comment says it
plainly: *"One long-lived channel, established up front: connect cost must never
land inside a classification the router is timing."* That reasoning is correct —
a cold handshake inside a timed classify call is a real failure mode. The
pinning is not in the client's logic at all; it is in kube-proxy resolving the
ClusterIP once, at connect time, for a connection that then lives forever and
multiplexes every subsequent request over it.

So the defect is invisible in code review of the caller, produces no errors,
passes every functional test, and only appears as "scaling does nothing".

### What actually fixes it

Both changes are required together:

1. point at the **headless** service, so the resolver returns pod IPs rather
   than one virtual IP; and
2. ask for **round-robin across them** — `balance_endpoints: true` in the Praxis
   filter, or `grpc.WithDefaultServiceConfig('{"loadBalancingConfig":
   [{"round_robin":{}}]}')` in a Go client.

`round_robin` over a ClusterIP still resolves to a single address and changes
nothing, which is the trap worth stating explicitly.

**The one caller that balances is the one that was already caught and fixed.**
Any new integration against llm-d-sc should be assumed to have this defect until
its per-pod split has been measured — which is why `per_pod_served` is now
recorded per arm in every campaign.


## XS-12 RESOLVED — replica scaling is linear; the shapes were baseline noise

`bench/scale-highrate.py`, all nine arms, 256 client workers, per-engine rates
chosen to saturate (candle 600, ONNX 900, INT8 1,500 rps), every arm
engine-verified per pod and recording its per-pod split:

| engine | r1 per-pod | r2 per-pod | r3 per-pod | r2 → r3 |
|---|---:|---:|---:|---:|
| `candle` | 87.7 | 104.0 | 106.8 | +2.7% |
| `onnx` fp32 | 256.6 | 201.8 | 208.2 | +3.2% |
| `onnx-int8` | 308.7 | 232.2 | 245.8 | +5.9% |

**From 2 to 3 replicas every engine is linear** — per-pod throughput moves 3–6%,
inside the ±10% single-arm spread measured in METHOD.md §4.6. The apparent
super- and sub-linearity reported earlier came entirely from the **1-replica
baseline**, which inherits one pod's CPU placement: candle's r1 landed depressed
(87.7 against a ~105 steady state) while both ONNX r1 arms landed elevated
(256.6 and 308.7 against ~205 and ~239).

The residual spread is visible inside the r3 arms themselves — splits of
36/35/29%, 40/35/25% and 41/36/24% mean one pod in each trio runs roughly 25%
slower than its siblings, on the same image with the same config.

**This retires three hypotheses, all of which were mine.** Connection
contention (rejected earlier by the concurrency sweep), deep-queue degradation,
and memory-boundedness were each proposed to explain a phenomenon that was not
there. The lesson is narrow and worth keeping: a 1-replica arm on a shared
cluster is a single sample of an uncontrolled variable, and ratios built on it
are not trustworthy. Multi-pod arms average over independent placements and are.

### Knock-on: which engine ratios are trustworthy

| ratio | from knee ladders (1 pod) | from multi-pod arms | verdict |
|---|---:|---:|---|
| INT8 / candle | 2.32× | **2.27×** | **robust** — two independent instruments, 2% apart |
| ONNX fp32 / candle | 1.34× | **1.95×** | unstable; the ladder's fp32 r1 was depressed |
| INT8 / ONNX fp32 | 1.73× | **1.17×** | **not trustworthy** — inherits fp32's bad baseline |

The campaign's headline (INT8 ≈ 2.3× candle) is therefore confirmed by a second
method. The INT8-vs-fp32 figure is not, and should be quoted as a range at best.


## XS-17 — Tier accounting was case-sensitive, so Envoy arms counted zero

The driver classified each response's destination by searching for
`"X-Tier: small"` / `"X-Tier: large"` in the response head — **case-sensitively**.
Verified directly against both gateways:

| gateway | header as returned |
|---|---|
| Praxis | `X-Tier: small` (case preserved) |
| Envoy (llm-d) | `x-tier: small` (**normalised to lowercase**) |

So the Praxis arms counted tiers correctly and **every Envoy-fronted arm counted
zero**, while classification was demonstrably happening (the base llm-d arm at
400 rps reports `routed_small=0, routed_large=0` alongside `served=247.3 cls/s`).
The curl verification probes used `grep -i` and passed, which is precisely why
this survived the per-arm verification added for XS-11.

After the fix, the same path counts **101 small / 167 large** on an 8-second probe.

**It also caused me to overstate XS-8.** I used "zero X-Tier headers" as evidence
that the round-robin arm was bypassing classification via fail-open. That
evidence was an artefact of this bug. XS-8 stands on its independent evidence —
83.2 cls/s against a measured 259 cls/s ceiling, and added replicas serving
exactly zero — but one of the two pieces of corroboration offered for it was my
own tooling misreporting.

**Guard re-keyed accordingly.** The bypass check now compares the classifier
counter against gateway throughput (`served < 0.5 × client_rps`), which is direct
evidence, instead of counting tier headers, which a header-case difference can
fake. Tier headers are now a non-fatal note.

**Affected raw data**: `routed_small` / `routed_large` are **all zero** for every
arm in `campaign-llmd.json` and should be ignored there. They are correct in
`campaign-gw.json` (Praxis). The tier-share column in the Praxis decision-cost
table is unaffected; the llm-d decision-cost table has no usable tier share.

**Pattern count**: this is the fourth defect in this campaign where the harness
completed successfully while measuring the wrong thing (with XS-2, XS-4, XS-5,
XS-11), and the first that inflated a conclusion rather than deflating one.


## XS-8 REMEDY MEASURED — round_robin + headless restores balance

Third attempt at this arm, and the first valid one. `scorer-runner-rr`
(`round_robin` via `WithDefaultServiceConfig`) against the **headless** service,
verified before load: the Running pod's `command[0]`, the mounted endpoint, the
rollout exit code, and two probes routing to different tiers. IPP is restarted
after every scale so its gRPC channel re-resolves the pod set, and the arm runs
at **400 rps** rather than 900 (at 900 the scorer's 1 s budget falls open en
masse and the arm measures bypass).

| replicas | per-pod split | server cls/s | p50 ms | tier headers |
|---:|---|---:|---:|---|
| **`pick_first`, as shipped** | | | | |
| 1 | 100% | 251.2 | 1,006.4 | – |
| 2 | 100%, **0%** | null | 1,007.4 | – |
| 3 | 100%, **0%**, **0%** | null | 1,006.3 | – |
| **`round_robin` + headless** | | | | |
| 1 | 100% | 249.0 | 1,008.8 | 3,939 / 7,919 |
| 2 | **54%, 46%** | 369.9 | 929.8 | 10,848 / 7,347 |
| 3 | **33%, 33%, 33%** | 411.6 | **219.5** | 5,731 / 12,635 |

**A 33/33/33 split at three replicas** is the cleanest possible demonstration:
`pick_first` sent exactly zero to the added pods, `round_robin` splits evenly.
Throughput moves 249 → 370 → 412 cls/s (1.49× / 1.65×) and p50 falls from
1,008 ms to 219 ms.

**The 1.65× is a floor** — that arm is offered-limited (402.5 rps served against
400 offered, p50 219 ms, no queueing). It was designed to prove *routing*, and
the per-pod split is what it establishes.

### Saturated ceiling, measured with a 5000 ms scorer budget

A ceiling needs a rate above 3 × ~259 cls/s that still stays inside the scorer's
budget, and the shipped 1000 ms falls open at 900 rps. So this arm raises the
budget to **5000 ms** — a MODIFIED configuration, stated plainly: it measures
what the *balancer* achieves once the timeout is not the binding constraint.
Verified before load: rr binary, headless endpoint, `timeout_ms: 5000`, and a
probe routing to `tier=large`.

| replicas | server cls/s | attainment | p50 ms | per-pod split | factor |
|---:|---:|---:|---:|---|---:|
| 1 | 251.6 | 29% | 1,004 | 100% | 1.00× |
| 2 | 353.4 | 38% | 344 | **50.0% / 50.0%** | **1.41×** |
| 3 | 495.7 | 55% | 263 | **33.3% / 33.4% / 33.4%** | **1.97×** |

All three are saturated (attainment well under 90%), so these are ceilings.
`round_robin` splits the work **exactly** evenly and reaches **1.97× at three
replicas** against `pick_first`'s flat 1.00×; p50 falls 1,004 → 263 ms.

### The SHIPPED budget measured, and it BEATS the modified one

A saturating rate on the as-shipped 1000 ms budget (600 rps, verified: rr binary,
headless endpoint, `timeout_ms: 1000`, probe routing to a tier):

| replicas | server cls/s | factor | attain | p50 ms | p90 ms | p99 ms | per-pod split |
|---:|---:|---:|---:|---:|---:|---:|---|
| 1 | 267.8 | 1.00× | 44.6% | 1,010.5 | 1,134.2 | 1,186.9 | 100% |
| 2 | 495.1 | **1.85×** | 82.5% | 380.0 | 935.0 | 1,013.7 | 50.3 / 49.7% |
| 3 | 561.6 | **2.10×** | 93.6% | 265.5 | 1,010.4 | 1,076.3 | 34.4 / 34.4 / 31.3% |

**561.6 cls/s at 2.10× on the shipped budget, against 495.7 at 1.97× with the
budget raised to 5000 ms.** The expectation going in was that a longer budget
could only help throughput by removing fail-open. It does not: at 900 rps with a
5000 ms budget requests pile into the scorer and the whole path degrades, while
at 600 rps the shipped budget sheds just enough load to keep the pipeline
efficient. **Fail-open is acting as load shedding, and it is the better
operating point here.**

So the "modified config" arm is not a truer ceiling with an artificial limit
removed — it is a *different and worse* operating point. The shipped
configuration needs no apology. (The r3 arm sits at 93.6% attainment, so 2.10×
is a near-ceiling rather than a hard one.)

**Raising the budget trades tail latency for throughput — it is not a free win.**
p50 improves sharply (1,004 → 263 ms at 3 replicas) while **p90 and p99 get
worse**: 1,124.6 → 1,300.1 ms and 1,192.8 → 1,406.0 ms. With a longer budget a
slow classify call WAITS instead of failing open, so throughput reaches 1.97×
and the tail stretches. The shipped 1,000 ms budget caps the tail at ~1,180 ms
precisely *by* failing open — it trades classification coverage for a latency
bound. Which of those is the right default is an operational choice, and it is
invisible if scaling is reported as ratios rather than percentiles.

**The shipped configuration's remedy IS validated for balance.** The 1,000 ms
arm at 3 replicas reached 102.9% attainment with a 33/33/33 split — balance
confirmed on the as-shipped budget. Only its *ceiling* is unmeasurable at
400 rps, because a 3-replica fleet keeps up with that rate.

**The residual sublinearity is the data plane, not the classifier.** Per-pod
throughput declines 251.6 → 176.7 → 165.2 cls/s while the split stays perfect,
so it cannot be a distribution problem. One IPP pod (4 CPU) plus Envoy (6 CPU)
carrying 495.7 classifications/s of gRPC ext_proc streaming is the limit.

**The two gateways hit different walls.** Praxis balances perfectly and caps at
1.24× on its ~75-request in-flight allowance (XS-14); llm-d with `round_robin`
balances perfectly and caps at 1.97× on ext_proc processing cost. In neither case
is the remedy "distribute better" — for Praxis it is more in-flight allowance or
a faster classifier, for llm-d it is more IPP/Envoy capacity.

**Both changes are required.** `round_robin` over the ClusterIP still resolves
to one address. And the restart is not incidental: grpc-go's DNS resolver
re-resolves on a long interval and eagerly only on connection failure, so a
channel built when the pod set was different holds subchannels for addresses
that no longer exist. **That is the operational cost of the fix — scaling
llm-d-sc behind IPP requires restarting IPP**, which is worth stating to anyone
who adopts it.

Two earlier attempts at this arm are retained and marked:
`campaign-llmd-rr-unverified-void.json` (overlay never verified; results
identical to the base arm) and `campaign-llmd-rr-failopen-void.json` (verified,
but 900 rps drove mass fail-open — 900 rps at 8.7 ms p50 with zero errors).


## XS-18 — The pinning defect reproduces on a second, unrelated cluster

`XS-16` rested on one cluster. The vSR adapter was re-tested on Waldorf against
the ONNX classifier, with the adapter **restarted after every scale** so its gRPC
channel resolved the current pod set — deliberately giving the defect its best
chance NOT to appear.

| replicas | adapter rps | p50 | p90 | p99 | per-pod split |
|---:|---:|---:|---:|---:|---|
| 1 | 742.9 | 344.0 | 376.5 | 400.0 | 100% |
| 2 | 738.4 | 346.2 | 378.0 | 397.7 | **100% / 0%** |
| 3 | 744.5 | 343.1 | 374.6 | 397.3 | **100% / 0% / 0%** |

Throughput across 1 → 3 replicas: **742.9 → 738.4 → 744.5 rps**. No change.
Latency flat within 1 ms. Added replicas served **exactly zero**.

What differs between the two clusters, and did not matter:

| | ARO | Waldorf |
|---|---|---|
| CPU | Intel Xeon 8171M (Skylake-SP) | AMD EPYC 9274F (Zen 4) |
| distribution | OpenShift / ARO | vanilla Kubernetes / CoreWeave |
| kube-proxy | ARO default | CoreWeave default |
| classifier | `cost-int8`, 16 CPU | same artifact, 16 CPU |
| result | 12,110 / **0** at 2 replicas | **100% / 0%** at 2 replicas |

Because the channel was freshly resolved after each scale, a stale channel is
excluded and **kube-proxy's connect-time balancing is the only remaining
explanation**. That is what moves XS-16 from "three codebases on one cluster"
to a property of the pattern: anything holding one long-lived multiplexed gRPC
channel to a ClusterIP will ignore horizontal scaling, on any cluster.

The fix remains both halves together — headless service **and** round-robin.
Measured on ARO: `pick_first` 100/0/0 vs `round_robin` + headless 33/33/33 with
1.82x throughput at three replicas on the shipped scorer budget.

## XS-19 — A flat throughput plateau is not a ceiling until concurrency is varied

The Waldorf Praxis ladder produced the cleanest-looking saturation curve in the
whole campaign, and most of it is an artefact of my load driver.

| offered rps | client rps | classifier cls/s | p50 ms | p99 ms | errors |
|---:|---:|---:|---:|---:|---:|
| 300 | 303.2 | 294.9 | 214.3 | 243.9 | 0 |
| 450 | 400.4 | 425.2 | 214.6 | 250.9 | 0 |
| 650 | 399.2 | 392.5 | 214.6 | 250.2 | 0 |
| 900 | 396.6 | 396.1 | 214.7 | 249.2 | 0 |
| 1,300 | 402.5 | 402.5 | 214.4 | 246.5 | 0 |

Offered load triples from 450 to 1,300 and **nothing moves** — not throughput,
not p50, not p99, and not the error count. That shape is usually read as a hard
admission-control ceiling. It is not one, and three facts say so:

1. **Nothing is queueing.** p50 and p99 are flat to within 2 ms across a 3x
   increase in offered load. A saturated server queues, and queueing shows up in
   the tail first. This tail never moves.
2. **Nothing is shedding.** Zero errors at every rung. The classifier sheds when
   its bounded queue fills (see the shed column elsewhere in this report), so a
   saturated classifier would be refusing work here. It is not.
3. **The classifier is loafing.** Its own counter reads ~400 cls/s, while the
   same pod, same artefact, serves **807 cls/s** when driven directly. Praxis
   was handing it less than half the work it can do.

The cause is the driver. `campaign-gw-waldorf.py` inherited `CONC=64` from the
first Praxis ladder, and the endpoint simulators are **bimodal** — 5 ms small,
200 ms large, at a 32/68 split — so mean latency is ~150 ms even though p50 is
214 ms. 64 workers / 0.150 s = **427 rps**. The measured plateau is 402.

### The ratio that proves this is also the ratio that proves nothing

`served ≈ concurrency / latency` holds in **every** saturated arm in this
campaign — the audit found ratios of 0.95–1.14 across ARO and Waldorf, every
stack. That is not a discovery, it is Little's Law being an identity: once the
arrival backlog keeps all workers busy, in-flight count *is* the worker count,
so the quotient is forced. It cannot distinguish a driver ceiling from a stack
ceiling. **This is the third time this blind spot has been logged** (see
`driver_limited` and `driver_headroom_ratio` in METHOD.md); the lesson that
finally sticks is that the ratio is never the evidence.

The only evidence is varying the driver and watching the stack:

- throughput rises with concurrency -> the **driver** was the ceiling
- throughput flat, latency rises proportionally -> the **stack** is the ceiling

### Applied to the direct engine, the headline number survives

The direct ONNX INT8 per-replica figure already has that test in its data, at
two concurrencies and three offered rates:

| concurrency | offered | served cls/s | p50 ms | shed |
|---:|---:|---:|---:|---:|
| 256 | 900 | 868.1 | 313.9 | 0% |
| 256 | 1,300 | 806.9 | 310.7 | 0% |
| 512 | 3,800 | 793.9 | 315.2 | **83%** |

Doubling driver concurrency and tripling offered rate does **not** raise
throughput — it converts the surplus into refusals while served throughput and
latency hold. That is the signature of a stack ceiling. **~800–870 cls/s per
replica on Waldorf is real**, not a driver artefact.

### Applied to vSR, it strengthens XS-18

The pinned vSR pod served **784 cls/s** with zero errors — i.e. it was sitting
at the engine's own per-replica ceiling. So the flat 743 rps across 1/2/3
replicas is not a driver limit either: one pod was saturated while the others
served nothing. The per-pod split was always the primary evidence for pinning;
this makes the throughput curve corroborate it rather than merely coexist.

### Status

The Praxis ladder above ~400 rps **must not be quoted as a Praxis ceiling**. It
is being re-measured at a concurrency proven adequate by an explicit sweep
(`bench/waldorf-conc-sweep.py`); the CONC=64 data is retained unmodified as its
own file rather than overwritten. Praxis's true ceiling on this hardware is, as
of this writing, **unknown and above 402 rps**.

### Reporting defect found alongside it

The scaling tables printed `vs 1 replica` ratios without the shed rate. The
Waldorf scaling set compares a 1-replica arm that refused **83%** of offered
load against a 3-replica arm that refused **0%** — the low-replica arms burn CPU
rejecting connections the high-replica arms never see. The "3.08x at three
replicas" is therefore an upper bound on scaling efficiency. Checked against the
clean, non-shedding single-replica capacity (868 cls/s) the same 3-replica
number gives **2.82x**. Both are now printed, with the shed column and an
explicit warning when the compared arms differ by more than 20 points.

## XS-20 — Praxis pins on Waldorf too, confirming the pattern on a second cluster

Pre-fix Praxis 0.5.2 (ClusterIP endpoint, no `balance_endpoints`) was scaled
1 -> 2 -> 3 replicas against the ONNX classifier on Waldorf:

| replicas | client rps | p50 ms | p99 ms | errors | per-pod share of classifications |
|---:|---:|---:|---:|---:|---|
| 1 | 402.5 | 214.4 | 246.5 | 0 | 100% |
| 2 | 397.0 | 214.6 | 246.8 | 0 | **100% / 0%** |
| 3 | 397.0 | 214.6 | 244.8 | 0 | **100% / 0% / 0%** |

Added replicas served **exactly zero** classifications. With vSR (`XS-18`) and
llm-d's IPP (`XS-16`), that is three independent codebases showing the same
defect on two unrelated clusters, two CPU vendors and two Kubernetes
distributions. It is a property of the pattern — one long-lived multiplexed
gRPC channel to a ClusterIP — not of any one implementation.

**What this table does NOT show.** The flat 402 -> 397 -> 397 throughput is
*not* evidence of pinning here, because this ladder ran at `CONC=64` and is
driver-limited at ~427 rps (`XS-19`). Flat throughput is what a driver ceiling
looks like too. The evidence is the **per-pod split alone**, which is immune to
driver limits: whatever the aggregate rate, one pod did all of the work and the
others did none. The numbers in the throughput column should not be quoted as
Praxis's capacity.

## XS-21 — Praxis silently stops routing semantically under load, and every conventional metric says it is healthy

The concurrency sweep (`bench/waldorf-conc-sweep.py`, offered rate 4,000, one
classifier replica) was built to separate driver ceilings from stack ceilings.
It found something else.

| stack | concurrency | client rps | classifier cls/s | routed small | routed large | % large | **decision coverage** | errors |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| praxis | 64 | 397.1 | 381.5 | 5,522 | 12,407 | 69% | **96%** | 0 |
| praxis | 256 | 749.3 | 720.5 | 10,571 | 23,389 | 69% | **96%** | 0 |
| praxis | 512 | **4,010.2** | 712.2 | **157,632** | 23,178 | 13% | **18%** | 0 |
| praxis | 1024 | **4,010.3** | 714.1 | **158,021** | 23,372 | 13% | **18%** | 0 |

*Decision coverage = classifications performed / requests served.*

Past the point where the classifier saturates (~715 cls/s), Praxis **does not
queue, does not shed and does not error**. It routes the surplus to the default
cluster without classifying it. The tell is that `routed_large` is frozen at
~23,200 across the 512 and 1024 arms — exactly what the classifier could
produce — while `routed_small` inflates 15x to absorb everything else.

### Why this is dangerous rather than merely interesting

At conc=1024 this stack reports, by every metric an operator normally watches:

- **throughput 4,010 rps** — 5.4x the honest number, and the highest in the campaign
- **errors: 0**
- **p50 5.8 ms** — a 59x "improvement" over the 342 ms at conc=256
- **HTTP 200 on every request**

A benchmark that recorded throughput, error rate and p50 — which is to say, a
normal benchmark — would report this configuration as the best result in the
whole study. It is the worst: **82% of traffic bypassed the routing decision
entirely** and was sent to the small tier regardless of what it needed. The p50
"improvement" is not speed, it is the 5 ms small-tier backend answering requests
that should have gone to the 200 ms large tier.

This is the same hazard class as Envoy's `failure_mode_allow: true` (which the
llm-d pre-flight in `bench/run-waldorf-sweep-chain.sh` guards against by
asserting `routed_large > 0`), but it arrives without any configuration opt-in
and only under load, so it cannot be found by a correctness test on an idle
system.

### The other two stacks do not do this

Under the identical sweep, both alternatives applied backpressure instead:

| stack | conc | client rps | coverage | errors | behaviour past saturation |
|---|---:|---:|---:|---:|---|
| direct gRPC | 1024 | 733.9 | 96% | 148,013 | **sheds** (bounded queue refuses) |
| vSR | 1024 | 753.9 | 96% | 147,204 | **sheds** |
| praxis | 1024 | 4,010.3 | **18%** | **0** | **fails open, unclassified** |

Shedding is loud and correct: the caller learns it was refused. Failing open is
silent and produces a confidently wrong routing decision.

### Required reporting change

**No throughput figure for a routing stack is meaningful without decision
coverage.** Coverage is now computed and printed for every gateway arm. Any arm
below ~90% coverage is not a routing measurement at all and must not be compared
against arms that routed everything.

## XS-22 — llm-d fails open the same way, so XS-21 is architectural, not a Praxis bug

The llm-d stack (Envoy `ext_proc` -> IPP -> llm-d-sc) was measured on Waldorf
against the same classifier, the same route map (MINIMAL/LOW -> small,
MODERATE/HIGH -> large) and the same 5 ms / 200 ms endpoint simulators Praxis
used, so the two gateways are directly comparable.

| offered rps | client rps | classifier cls/s | **coverage** | p50 ms | p90 ms | p99 ms | errors | % routed large |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 50 | 49.5 | 49.8 | 101% | 176.4 | 234.0 | 240.0 | 0 | 71% |
| 100 | 101.5 | 103.8 | 102% | 171.9 | 233.5 | 240.3 | 0 | 70% |
| 200 | 205.4 | 206.1 | 100% | 170.6 | 232.1 | 241.9 | 0 | 69% |
| 300 | 303.1 | 300.7 | 99% | 179.1 | 232.3 | 242.9 | 0 | 70% |
| 450 | 454.4 | 452.6 | 100% | 186.3 | 233.9 | 243.6 | 0 | 69% |
| 650 | 653.0 | 656.4 | 101% | 197.5 | 239.5 | 258.7 | 0 | 70% |
| 900 | 900.3 | 760.5 | **84%** | 469.2 | 549.4 | 574.9 | 0 | 58% |
| 1,300 | 1,310.7 | 755.0 | **58%** | **327.6** | 549.0 | 579.3 | 0 | 40% |

Coverage holds at ~100% up to 650 rps, then breaks exactly where the classifier
saturates (~755–760 cls/s, matching its measured ~730–750 ceiling). Past that
point llm-d, like Praxis, returns 200s with **zero errors** and routes the
surplus to the default tier unclassified: the large-tier share falls 70% -> 58%
-> 40% purely because the classifier never saw those requests.

The tell is the same, and it is counter-intuitive: **p50 improves as the failure
deepens** — 469 ms at 900 rps becomes 327.6 ms at 1,300 rps. More traffic taking
the 5 ms unclassified path pulls the median down. A latency-and-error dashboard
would show the 1,300 rps configuration *recovering*.

So this is not a Praxis defect. Two independent gateways, built by different
teams on different architectures, both respond to classifier saturation by
silently abandoning the routing decision. The difference is only in honesty of
configuration: Envoy's behaviour follows from `failure_mode_allow: true`, which
is at least explicit and switchable in the config; Praxis's has no opt-in.

**Decision-coverage limit for llm-d on this hardware: 650 rps per replica**,
versus an attainment limit of 1,300 rps. Planning capacity from the attainment
number overstates usable capacity by **2x** — and the stack will not tell you,
because it reports success the whole way.

### llm-d also pins, completing the matrix

| replicas | client rps | p50 ms | p99 ms | per-pod share |
|---:|---:|---:|---:|---|
| 1 | 1,310.7 | 327.6 | 579.3 | 100% |
| 2 | 1,310.6 | 328.5 | 582.5 | **100% / 0%** |
| 3 | 1,310.7 | 306.9 | 541.6 | **100% / 0% / 0%** |

With `XS-16` (ARO), `XS-18` (vSR on Waldorf) and `XS-20` (Praxis on Waldorf),
the pinning defect is now confirmed for **all three callers on both clusters** —
a complete 3x2 matrix. The throughput column again proves nothing here (the
stack is failing open at this rate); the per-pod split is the evidence.

## XS-23 — SUPERSEDED FACTS: the ARO "Praxis balances but only reaches 1.24x" conclusion

XS-19 invalidates a conclusion this campaign had already published. Recorded
here rather than quietly edited, because the datasheet shipped it.

**What was claimed** (datasheet page 3, from `campaign-gw-scaling.json`):
> Praxis balances almost perfectly (33.1/33.8/33.0%) and still reaches only
> 1.24x — its in-flight allowance (~75 requests) binds, not distribution.

**Why it is not established.** `campaign-gw.py` runs at `CONC=64`. Two other
measurements of the same balanced-endpoint configuration on ARO exist:

| source | driver concurrency | 1 replica | 2 replicas | 3 replicas | per-pod split at 3 |
|---|---:|---:|---:|---:|---|
| `campaign-gw-scaling.json` | 64 | 251.4 | 288.1 (1.15x) | 312.6 (**1.24x**) | 33.9/33.1/33.0% |
| `praxis-balanced-scaling.json` | 64 | 495.9 | 425.5 (0.86x) | 396.8 (0.80x) | 34.0/33.1/32.9% |
| `praxis-balanced-scaling-c256.json` | 256 | 394.6 | 649.1 (**1.64x**) | 586.9 (1.49x) | 34.2/33.9/31.9% |

At adequate driver concurrency the same configuration reaches **1.64x at two
replicas**, well above the 1.24x the conclusion was built on. The three runs
also disagree with each other at the single-replica point (251 / 496 / 395),
which is itself a symptom: at `CONC=64` the measurement is a function of the
driver, so it moves with latency rather than with capacity.

**Status of the claim.** The *distribution* half stands — Praxis with
`balance_endpoints: true` genuinely balances ~33/33/33, confirmed by all three
runs, and that is what separates it from the pinned stacks. The *attribution*
half — "its in-flight allowance binds, not distribution" — is *withdrawn*. It
was inferred from a ceiling that the load driver imposed. What actually binds
ARO Praxis's balanced scaling is **not established by this campaign**, and the
non-monotonic conc=256 result (1.64x at 2, falling to 1.49x at 3) suggests more
than one effect is in play.

Both files are now shipped in the raw bundle (`praxis-balanced-scaling.csv`,
`praxis-balanced-scaling-c256.csv`) so the disagreement is checkable rather than
hidden. They are carried as `RAW_ONLY`: they record no `offered_rate`, so every
rate-based boundary is undefined for them and running them through the ladder
analysis would produce a confident wrong answer rather than a missing one.

## XS-24 — The corrected Waldorf gateway ladders: Praxis and llm-d are the same stack

With the driver ceiling removed (`CONC=1024`, XS-19), the Praxis ladder was
re-measured on Waldorf. It is, within noise, the llm-d ladder:

| offered rps | Praxis cls/s | llm-d cls/s | Praxis coverage | llm-d coverage | Praxis p50 | llm-d p50 |
|---:|---:|---:|---:|---:|---:|---:|
| 450 | 452.5 | 452.6 | 100% | 100% | 214.7 | 186.3 |
| 650 | 656.4 | 656.4 | 101% | 101% | 217.7 | 197.5 |
| 900 | 760.8 | 760.5 | **85%** | **84%** | 512.3 | 469.2 |
| 1,300 | 760.4 | 755.0 | **58%** | **58%** | 325.5 | 327.6 |

Both saturate at **~760 cls/s**, both hold full coverage to **650 rps**, both
break at the same rung, and both fail open rather than shed. Two independently
built gateways produce the same curve because **neither is the bottleneck** —
the classifier is, and the gateway contributes only its fixed per-request cost
(visible as the ~20 ms p50 gap in Praxis's favour at low rate, which is within
the placement noise this campaign has repeatedly shown).

**Corrected boundaries for both gateways, one replica, Waldorf:**

| boundary | value |
|---|---|
| queueing onset | 900 rps |
| attainment limit | 650 rps |
| **decision-coverage limit** | **650 rps** |
| **operational knee** | **650 rps** (p50 198–218 / p90 240–246 / p99 259–263 ms) |

The superseded `CONC=64` ladder reported a 300 rps knee for Praxis. That number
was the load driver and is retained in the bundle as
`waldorf-praxis.csv`, relabelled so it cannot be mistaken for a Praxis ceiling.

Scaling at 1,300 rps offered, CONC=1024, is unchanged by the correction —
**100% / 0% / 0%** — because pinning is not a throughput effect (XS-20).

## XS-25 — The whole campaign in one table: all three stacks classify at the same rate; only their overload behaviour differs

One replica, Waldorf, 1,300 rps offered, always-cold, same corpus, same engine
(`cost-int8`). The gateways carry the 5 ms / 200 ms endpoint simulators; vSR's
`/classify` path has no LLM backend, which is why its low-rate latency is lower
and not comparable — but **classified/s is comparable, and it is the same
number for all three**:

| stack | served/s | **classified/s** | **coverage** | **shed** | errors | p50 ms |
|---|---:|---:|---:|---:|---:|---:|
| vLLM Semantic Router | 751.5 | 753.7 | **100%** | **49%** | 25,837 | 339.0 |
| Praxis gateway | 1,310.6 | 760.4 | **58%** | 0% | 0 | 325.5 |
| llm-d (Envoy ext_proc + IPP) | 1,310.7 | 755.0 | **58%** | 0% | 0 | 327.6 |

All three drive the classifier to **~755 cls/s** — its measured per-replica
ceiling. No gateway is the bottleneck and no gateway is faster than another.
The only thing that differs is what each does with the ~550 rps it cannot
classify:

- **vSR refuses it.** Served throughput stops at the classifier's ceiling, 49%
  of offered load gets an error, and **every request it did answer was routed on
  its own merits**.
- **Praxis and llm-d absorb it.** They report 1,310 rps and zero errors, which
  looks like 1.74x vSR's throughput. It is not: 42% of those responses were
  never classified and went to the default tier regardless of what they needed.

Read the `served/s` column alone and vSR loses badly. Read it with coverage and
vSR is the only one of the three that is still doing its job. **This is why
throughput and error rate are not sufficient to benchmark a routing stack**, and
why decision coverage is reported as a first-class boundary throughout this
report.

### The complete Waldorf picture, one replica

| stack | operational knee | coverage limit | p50 / p90 / p99 at knee | past the knee |
|---|---:|---:|---:|---|
| llm-d-sc direct gRPC (onnx-int8) | 600 rps | n/a | 18.0 / 38.8 / 46.3 | sheds |
| vLLM Semantic Router | 650 rps | 650 rps | 21.4 / 49.8 / 66.7 | **sheds** |
| Praxis gateway | 650 rps | 650 rps | 217.7 / 245.7 / 263.2 | **fails open** |
| llm-d (ext_proc + IPP) | 650 rps | 650 rps | 197.5 / 239.5 / 258.7 | **fails open** |

Scaling is **100% / 0% / 0%** for all three gateways (XS-18, XS-20, XS-22), so
none of them can be grown past one replica's capacity without the headless +
round-robin fix.

## XS-26 — OPEN: llm-d's p50 is physically inconsistent with its own routing split

Not resolved. Recorded so the llm-d-vs-Praxis *latency* comparison is not quoted
until it is.

Waldorf, 1 replica, 50 rps, same classifier, same corpus, same endpoint
simulators, both gateways at CONC=1024:

| stack | % routed large | p50 | p90 | p95 | p99 | max |
|---|---:|---:|---:|---:|---:|---:|
| Praxis | 71% | **215.0** | 234.0 | 235.1 | 237.6 | 250.3 |
| llm-d | 71% | **176.4** | 234.0 | 235.4 | 240.0 | 249.3 |

The large-tier simulator sleeps **200 ms** (`MOCK_TTFT_MS=200`). If 71% of
requests reach it, the median request is a large one and p50 must be >= 200 ms.
Praxis's 215.0 ms fits exactly (200 ms backend + ~15 ms gateway). **llm-d's
176.4 ms cannot**: it requires at least 21% of large-routed requests to have
completed faster than the backend's own sleep.

Everything above the median agrees to within 1%, so this is not a constant
offset — it is a difference in the *shape* of the lower half of the
distribution only.

Two candidate explanations, neither tested:

1. **Measurement asymmetry.** Envoy runs `ext_proc` in
   `FULL_DUPLEX_STREAMED` mode. If response headers (which carry the `X-Tier`
   value the driver counts) reach the client before the body completes, the
   driver's completion timestamp would be early for some fraction of requests —
   inflating llm-d's apparent speed while still counting the request as "large".
2. **Routing/accounting mismatch.** `routed_large` is counted from the response
   header; if some requests are counted large but served by the small cluster,
   the split is right and the latency is right but they do not describe the same
   requests.

Until this is resolved: **the ~39 ms p50 advantage llm-d shows over Praxis is
not evidence that llm-d is faster**, and should not be reported as such. The
throughput, coverage and classified/s comparisons are unaffected — those rest on
the classifier's own counter, not on client-side timing.

## XS-27 — RESOLVED (supersedes XS-23): Praxis scales 1.91x and is faster than llm-d at every replica count

XS-23 withdrew the "Praxis only reaches 1.24x, its in-flight allowance binds"
claim without replacing it. This is the replacement, and it reverses the
conclusion the datasheet invited.

The shipped page-3 comparison was not a comparison. The two curves came from
runs that differed in **two** ways, both favouring llm-d:

| | Praxis balanced | llm-d round_robin |
|---|---|---|
| driver workers | **64** | **256** |
| scorer budget | **1,000 ms** (shipped) | **5,000 ms** (raised 5x) |

Praxis sat at the driver bound at *every* replica count — served/(64/p50) =
1.15, 1.17, 1.21 — so its throughput could only rise as fast as its latency
fell, and its latency is dominated by the fixed 200 ms endpoint simulator that
classifier replicas cannot shrink. Its "1.24x" is 292.8/247.7 = the latency
ratio. llm-d meanwhile *started* in a 1,004 ms queue (a consequence of the
raised budget letting requests pile up rather than fail open) and had genuine
driver headroom at 2 and 3 replicas (ratio ~0.5), so its curve could show real
capacity growth as replicas drained that queue.

**Re-run with the driver matched to llm-d's** (256 workers, 900 rps, both
balanced, ARO, Praxis still on the shipped 1,000 ms budget):

| replicas | Praxis cls/s | llm-d cls/s | Praxis factor | llm-d factor | Praxis p50 | llm-d p50 |
|---:|---:|---:|---:|---:|---:|---:|
| 1 | **284.4** | 251.6 | 1.00x | 1.00x | 909.4 | 1,004.0 |
| 2 | **383.4** | 353.4 | 1.35x | 1.40x | 339.0 | 344.4 |
| 3 | **542.2** | 495.7 | **1.91x** | 1.97x | 291.7 | 262.9 |

Praxis is **9–13% faster than llm-d at every replica count** and scales within
noise of it (1.91x vs 1.97x; llm-d's marginally higher *factor* only reflects
its lower starting point). It achieves this on the **shipped** scorer budget
while the llm-d arm needed its budget raised 5x to avoid failing open.

So the original expectation — that Praxis, being an in-process filter rather
than an out-of-process gRPC round trip, should be the quickest of the three —
is **supported**, and the published figure contradicting it was my measurement
error, not a property of Praxis.

Consistent with XS-24: on Waldorf, at adequate concurrency, the Praxis and llm-d
ladders coincide. Neither gateway is the bottleneck; the classifier is. The
gateways differ by a single-digit percentage, in Praxis's favour.

**Status of prior artefacts.** `campaign-gw-scaling.json` (64 workers) is
retained and relabelled as driver-limited; it must not be used for any Praxis
capacity or scaling claim. Datasheet page 3 now plots
`praxis-balanced-c256-r900.json`.

## XS-28 — Waldorf is a MIXED-CPU cluster; the "EPYC 9274F" label on every Waldorf number was unverified

Discovered while re-basing the datasheet onto Waldorf. The classifier pod was
found running on an **Intel Xeon Platinum 8562Y+ (Emerald Rapids)**, not the
AMD EPYC the report claims throughout.

| node | CPU | avx512_vnni | amx_int8 |
|---|---|---|---|
| gd91e84, gf48cf2, gf41fb2, gf49e9c | Intel Xeon Platinum 8562Y+ | yes | **yes** |
| gff1776 | AMD EPYC 9274F (Zen 4) | yes | no |

Four of the five usable nodes are Intel. **No arm in this campaign recorded
which CPU it ran on**, and nothing pinned placement, so every Waldorf figure
could have come from either architecture — and INT8 inference is precisely the
workload AMX exists to accelerate.

### Measured, pinned, one variable

Same deployment, same corpus, same driver, 2,000 rps offered, 1 replica,
always-cold; only the node differs:

| pinned CPU | amx_int8 | capacity (successes/s) | p50 ms | shed |
|---|---|---:|---:|---:|
| Intel Xeon Platinum 8562Y+ | **yes** | 734.7 | 347.3 | 69.2% |
| AMD EPYC 9274F | no | **818.9** | 311.5 | 65.3% |

**The AMD part without AMX is 11% faster than the Intel part with it.**

### Two consequences, one good and one bad

**Good — the numbers stand.** Both architectures land inside the 730–870 cls/s
band already reported for Waldorf, and the 11% gap is comparable to the
placement noise documented elsewhere in this campaign. The mixed cluster did not
silently inflate any published figure.

**Good — the INT8 story gets stronger.** `XS-6` argued INT8's win is
memory-bound rather than compute-bound, on the evidence that it won 2.32x on
ARO Skylake-SP with **no** VNNI. That now holds across three CPU generations:
no VNNI (Skylake-SP), VNNI (Zen 4), and VNNI + **AMX** (Emerald Rapids) — and
the AMX part is the *slowest* of the Waldorf two. AMX is not being reached for
this model, and INT8 does not need it.

**Bad — the labelling was wrong.** "WALDORF (EPYC 9274F, has VNNI)" appears on
report tables and the datasheet. It is replaced with the honest description:
a mixed Intel/AMD cluster whose two parts were measured within 11% of each
other. Placement was never pinned, so no Waldorf figure should be attributed to
a specific CPU unless it comes from `waldorf-cpu-pin.json`.

## XS-29 — Routes/second across every routing stack x every engine: the engine sets the number, the stack does not

Until now the two halves of this campaign never met: every engine comparison ran
on the **direct gRPC** path, and every gateway campaign ran on **`cost-int8`
only**. This measures the 3x3 cell the deployment question actually lives in.

**Routes/second is not client request rate.** Both gateways fail open past
classifier saturation, answering 200 while sending unclassified traffic to the
default tier (XS-21/XS-22), so client rps overstates routing by up to 2x. The
figure below is the **classifier's own counter**: requests that actually
received a routing decision. Waldorf, 1 replica, always-cold, CONC=1024.

### Maximum routes/s (offered at 2x the engine's direct ceiling)

| engine | Praxis | llm-d | vSR | direct gRPC | best vs direct | **vs candle** |
|---|---:|---:|---:|---:|---:|---:|
| candle fp32 | 219.0 | 218.0 | 218.3 | 248.8 | 88% | 1.00x |
| ONNX fp32 | 443.3 | 441.1 | 433.6 | 437.7 | 101% | **2.01x** |
| **ONNX INT8** | **799.6** | **789.1** | **789.3** | 806.9 | 99% | **3.63x** |

### Usable routes/s (offered at 0.7x ceiling; coverage 96–97%, nothing unrouted)

| engine | Praxis | llm-d | vSR |
|---|---:|---:|---:|
| candle fp32 | 172.2 | 171.9 | 172.6 |
| ONNX fp32 | 299.8 | 299.8 | 301.1 |
| **ONNX INT8** | **549.1** | **550.4** | **553.3** |

### Three things this settles

**1. The routing solution is not the variable.** Across all three engines the
three stacks agree to within **2%** (219.0 / 218.0 / 218.3 at candle;
799.6 / 789.1 / 789.3 at INT8). Choosing between Praxis, llm-d and vSR on
throughput grounds is choosing between measurement noise.

**2. The engine is the whole decision.** Swapping candle -> ONNX INT8 is worth
**3.63x the routes/s** on *every* stack, and ONNX fp32 alone is worth 2.01x.
That is the single largest lever in the system, and it is a container image
change rather than an architectural one.

**3. The gateways are nearly free.** Best-stack routes/s reaches **101%** of the
direct gRPC ceiling at ONNX fp32 and **99%** at INT8 — within run-to-run spread.
At candle it reads 88%, the only cell where a gateway appears to cost anything,
and given candle's 1-replica placement sensitivity that is more likely placement
than gateway overhead. **No routing stack measured here is a throughput
bottleneck for this classifier.**

### The overload behaviour is a property of the stack, not the engine

| engine | Praxis | llm-d | vSR |
|---|---|---|---|
| candle | 43.5% cover, 0% shed | 43.3% cover, 0% shed | 95.9% cover, 61.2% shed |
| ONNX fp32 | 50.6% cover, 0% shed | 50.3% cover, 0% shed | 96.9% cover, 55.6% shed |
| ONNX INT8 | 49.2% cover, 0% shed | 48.6% cover, 0% shed | 97.5% cover, 56.5% shed |

Identical on all three engines: **Praxis and llm-d fail open** (roughly half the
traffic unrouted, zero errors), **vSR sheds** (coverage intact, refusals
visible). Faster engines do not fix this — INT8 raises the rate at which it
starts, not whether it happens.

The candle fail-open cells are the clearest illustration in the campaign: p50
drops to **6.5 ms** (Praxis) and **7.7 ms** (llm-d) at 2x offered load, because
the majority of traffic is taking the 5 ms unclassified path to the small tier.
A latency dashboard would show that configuration as the fastest in the study.

## XS-30 — INT8 quality: no measurable loss on the plane that routes, but the test is underpowered

Run with the `llm-d-sc-accuracy` repo's own adapter, task spec and gold corpora,
against the live deployment, collecting **per-row** predictions (which
`clfeval run` does not persist) so the engines can be compared as a **paired**
sample. Per-row data preserved at `artifacts/quality/q-{candle,onnx,onnx-int8}.json`.

### ONNX fp32 is bit-faithful to candle

| set | plane | candle | ONNX fp32 | flips |
|---|---|---:|---:|---:|
| real-gold (n=427) | tier-exact | 0.3911 | 0.3911 | **0 / 427** |
| real-gold | deployed decision | 0.7494 | 0.7494 | **0 / 427** |
| real-contested (n=168) | tier-exact | 0.3393 | 0.3393 | **0 / 168** |
| real-contested | deployed decision | 0.6607 | 0.6607 | **0 / 168** |

Not one prediction differs. The ONNX export is a faithful reimplementation, so
any quality question is **entirely about the INT8 quantisation**, not about
leaving candle.

### INT8 vs candle

| set | plane | candle | ONNX INT8 | delta | McNemar exact p | flips |
|---|---|---:|---:|---:|---:|---:|
| real-gold | tier-exact | 0.3911 | **0.4286** | **+3.75 pp** | 0.1133 | 113 / 427 (26.5%) |
| real-gold | **deployed decision** | 0.7494 | 0.7377 | **−1.17 pp** | 0.1250 | **7 / 427 (1.6%)** |
| real-contested | tier-exact | 0.3393 | 0.3512 | +1.19 pp | 0.8388 | 33 / 168 (19.6%) |
| real-contested | **deployed decision** | 0.6607 | 0.6548 | **−0.60 pp** | 1.0000 | **5 / 168 (3.0%)** |

### Why the two planes disagree, and which one to believe

INT8 changes the **label** on 26.5% of gold rows but changes the **backend** on
only **1.6%**. Almost all the churn is within a tier — MINIMAL↔LOW, or
MODERATE↔HIGH — and the deployed Praxis and llm-d tables route MINIMAL/LOW to
the small model and MODERATE/HIGH to the large one, so those disagreements pick
the *same* backend and are not routing errors. This is the `genlen` fold, which
is the repo's own position on which plane matters (README §69/75/79).

Note also that INT8 scores **better** on tier-exact (+3.75 pp) and slightly
worse on the decision plane. Both are inside the noise; the pair of signs is a
good reason not to read either as a real effect.

### The honest limitation

**"No significant difference" here is weak evidence, not a clean bill of
health.** On the decision plane the gold set yields only **7 discordant pairs**
(6 candle-only-right vs 1 INT8-only-right) and the contested set **5**. A
McNemar test on 7 pairs cannot detect anything short of a large effect, so this
result rules out a *big* regression and nothing finer. The point estimate is
**~1 pp worse on backend selection**, and the data cannot distinguish that from
zero.

What it does support: **no evidence that INT8 degrades routing**, on two corpora
including a deliberately contested one, with the churn it does cause landing
overwhelmingly inside tier boundaries. Against a measured **3.63× routes/s**
(XS-29) that is a favourable trade — but it should be restated on a larger
labelled set before being treated as settled.

Separately, the **absolute** accuracies are low (tier-exact 0.34–0.43, decision
0.66–0.75). That is a property of the taxonomy and the gold labels, not of the
engine, and is out of scope for this campaign — it is the same issue already
logged as a taxonomy-quality open item.
