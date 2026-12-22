# Opportunistic batching comparison

Batching is opt-in: `LLM_D_SC_INFERENCE_BATCH_SIZE=8` (default 1, maximum 32).
The bounded admission count and worker count remain independent of batch size.
A worker blocks for one request, then drains already-waiting requests with
`try_recv`; it never sleeps to fill a batch. Cache hits, DELTA abstentions and
single-flight followers are removed before embedding. A lone request follows
the existing single-request path. Responses in a selected batch are released
after that batch finishes, so a cached request selected alongside misses can
wait for those misses. Moving cache lookup before admission remains issue #2.

The core reserves all cache keys without waiting, computes its own distinct
misses, publishes them, and only then waits for another worker's in-flight
results. This avoids a cycle between overlapping batches. Errors are shared
with followers but not cached. L0 and L2 retain the single-request semantics.

Candle right-pads the selected token sequences to the longest input. Padding is
masked in attention and pooling. The same pooling/head routines as individual
forwards split encoder rows back into independent embeddings and logits.
Mixed lengths can increase work significantly; there is no length sorting.

## Reproduce the local comparison

Fetch the pinned complexity artifact, then run:

```sh
./hack/fetch-model --classifier complexity
cargo test --locked --test batch_model production_complexity_batch_matches_python_reference -- --ignored
cargo build --release --locked --example batch_bench
BATCH_BENCH_CPU='your CPU model' BATCH_BENCH_SAMPLES=256 BATCH_BENCH_REPEATS=3 \
  target/release/examples/batch_bench > /tmp/batch-benchmark.json
```

`BATCH_BENCH_MODEL` overrides the model directory. The benchmark records the
artifact digest, revisions, base commit, CPU name, logical CPU count, sample
count, all request latencies, nearest-rank p50/p95/p99, throughput and the number
of encoder forwards. Retain the implementation patch alongside an uncommitted
benchmark run. The local result is a CPU experiment, not Kubernetes or a
production gateway measurement.

The paired arms use maximum batch sizes 1 and 8, workers 1 and 4, concurrency
1/4/16/32, and short versus mixed short/long inputs. The same unique input texts
are used in each arm, with a fresh exact cache for each scenario. The first 32
requests warm the encoder under disjoint keys. Every measured request must be
an exact miss, with zero coalesced requests; the runner asserts this. L0 and L2
are disabled. Arms reverse order on alternating repeats. Queue wait is included
in each latency; model load, anchor load and warmup are excluded. Samples must
be a positive multiple of 32. Defaults are 256 samples per arm and 3 repeats.
No environment override changes the worker or batch settings in this example.

Compare throughput at similar tail latency, not just peak requests/second.
At concurrency 1 there is no batch to form, so differences measure noise and
the shared-cache bookkeeping. A representative deployment comparison should
also include network transport, open-loop arrival rates, multiple replicas,
and CPU limits. A new default requires that evidence; default 1 is the rollback.

## Automated checks

- `tests/batching.rs`: bounded draining, immediate singleton dispatch, per-input
  responses, queued expiry/cancellation, exact hits, duplicate misses,
  abstention, retryable failures, malformed backend output, and overlapping
  cache batches completing without deadlock.
- `tests/batch_model.rs`: real tiny BERT and ModernBERT checkpoints, embedding
  and head parity for padded batches, local attention, CLS/mean head pooling,
  empty and singleton batches. Uses existing I-025 tolerances, without
  downloading models. The ignored production test also compares with the
  committed Python complexity reference.

Generate the comparison table from retained samples:

```sh
python3 specs/0.21-performance/batching/report.py /tmp/batch-benchmark.json
```

## Local result (2026-12-14)

[Raw samples](local-m5-pro.json) and [full table](LOCAL-RESULTS.md) retain two
repeats of 128 requests per arm (8,192 measured requests total), 32 warmup
requests per arm, release build on an Apple M5 Pro / 18 logical CPUs / macOS
arm64. Inputs are approximately 68 tokens, or a 50/50 mix of 68 and 256 tokens
(after truncation). The pinned artifact digest and all revisions are in the
JSON. These are local, closed-loop results without network transport or CPU
limits. With only 128 samples per repeat, p99 is exploratory, not an SLO claim.

Medians of the per-repeat metrics show:

- One worker, short inputs, concurrency 32: batch 8 raises throughput from
  50.7 to 109.3 requests/s; p50/p95/p99 move from 625/642/643 ms to
  291/300/300 ms.
- Four workers, short inputs, concurrency 32: 222.7 to 331.0 requests/s;
  p50/p95/p99 move from 142/147/148 ms to 87/128/128 ms.
- Four workers, short inputs, concurrency 4: throughput falls from 216.8 to
  149.7 requests/s and p99 rises from 20 to 42 ms. Draining companions can
  leave other workers idle when concurrency is low.
- Four workers, mixed lengths, concurrency 32: throughput falls from 85.1 to
  65.7 requests/s; p50/p95/p99 rise from 351/397/410 ms to 466/558/686 ms.
  Padding wastes work on the short rows.
- At concurrency 1, every measured request still uses a singleton forward,
  regardless of batch setting. Short-input p50 stays around 19 ms; small tail
  differences across arms are not evidence of a batching delay.

This supports an opt-in feature for sufficiently queued, similarly sized
inputs. It does **not** support enabling batching by default or claiming that
it meets a production latency budget. Length-aware grouping and sharing queued
work more fairly among workers are follow-up measurements, not hidden tuning
in this patch.
