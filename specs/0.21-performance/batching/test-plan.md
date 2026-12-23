# Batching test plan

| Criterion | Evidence |
|---|---|
| AC-1 / AC-2 | I-091 (`tests/batching.rs`), existing I-090/I-091 worker-pool and U-030/U-031 admission tests, existing queued-expiry/cancellation integration tests |
| AC-3 | U-040/U-041 (`tests/batching.rs`), existing U-048 and cache revision/isolation tests |
| AC-4 | U-061 (`tests/batch_model.rs`), I-025 production comparison with pinned Python fixture |
| AC-5 | P-020..P-023 (`examples/batch_bench.rs`), raw local JSON and generated summary |

The initial focused test command failed because the runtime/executor had no
batch interface. The queue regression also requires at least one actual
multi-request batch, so serial dispatch cannot satisfy it. The core regression
panics if it calls the single-input embedder and asserts exactly which distinct
misses reach the batched embedder. Its duplicate failures must receive the same
error and retry on the next request.

Recording runtimes are used only for deterministic scheduling, failure injection
and forward-count assertions. The parity suite builds real small Candle
checkpoints for BERT and ModernBERT (embedding-only and trained-head variants),
so neither attention nor pooling is mocked. Randomly initialized checkpoints
exercise the same input individually and in padded batches; these are numerical
parity checks, not claims about classification accuracy. Production complexity
is additionally checked against the committed Python reference. No assertion
or parity tolerance from an existing test is weakened.

`make verify` is the final local gate. The production test is run explicitly;
other model/Redis/cluster-dependent ignored tests are not implicitly claimed.
