# Spec — opportunistic inference batching (#16)

| Field | Answer |
|---|---|
| Problem | Concurrent misses run independent encoder forwards and repeatedly stream the same weights. |
| Upstream context | Issue #16; bounded inference on dedicated workers (ADR-0002). |
| Existing behavior | Each worker dequeues and classifies exactly one request. |
| Desired behavior | A worker takes one request, then drains only already-queued requests up to a fixed bound. The core removes cache hits, abstentions and duplicate misses before one masked Candle forward. |
| Non-goals | Timers to fill batches, routing changes, length sorting, cross-instance batching, GPU scheduling. |
| Compatibility | No wire changes. Runtime batch methods default to serial execution. Cache identity, per-request status, admission bound and cancellation/deadline checks remain. |
| Security impact | No new input or network surface; batch size bounds padded tensor allocation. No prompt logging. |
| Rollback | Set LLM_D_SC_INFERENCE_BATCH_SIZE=1; explicit executor constructor supports the same control. Default stays 1 until representative performance evidence supports promotion. |

## Acceptance criteria

- [x] AC-1 (I-090/I-091, U-030/U-031): only queued work is drained, at most the configured batch size; permits cover every queued and executing request. A lone request never waits for a companion.
- [x] AC-2 (U-032/U-033): closed receivers and expired queued requests never enter classification; results return to their own receivers in input order.
- [x] AC-3 (U-040/U-041/U-048): cache hits and DELTA abstentions bypass embedding; identical concurrent misses coalesce, including duplicates in one batch. Cache failures propagate to followers and are not cached. Complete own forwards before waiting on other workers to avoid cyclic waits.
- [x] AC-4 (U-061/U-063/U-064/I-025): padded batch embeddings, head logits and rankings agree with individual forwards within existing parity tolerances (cosine >=0.9999, component error <=0.002). Padding is masked in attention and pooling. Empty batches and singleton batches work.
- [x] AC-5 (P-020/P-021/P-022/P-023): reproducible comparison records throughput and request p50/p95/p99 for batch size 1 and enabled batching, single and mixed lengths, at low load and saturation. Record hardware, model digest, samples, workers and cache mode; publish regressions too.

## Failure contract

Tokenizer failures affect only their own inputs. A failed shared encoder forward returns an explicit error for every member of that forward; unrelated cached/abstaining requests still succeed. Cardinality mismatches from a runtime are explicit errors, never reassigned results. Failed results are not cached. Ordinary errors and saturation do not change readiness.

## Negative cases

- No extra forward for cache hits, duplicates or DELTA input.
- No sleeps, batching timer, unbounded handoff, or changes to existing parity tolerances.
- No performance claim without measured tails; batching remains opt-in pending evidence.
