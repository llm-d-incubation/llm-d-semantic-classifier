# Regression sensitivity checks

These temporary mutations were restored after each failed test.

## batching: i091_queued_batches

Mutation: `let batch_size = batch_size.clamp(1, 32);` → `let batch_size = batch_size.clamp(1, 1);`

```text
   Compiling llm-d-sc v0.1.0 (/Users/pazqo/projects/llm-d-semantic-classifier)
    Finished `test` profile [unoptimized + debuginfo] target(s) in 2.03s
     Running tests/batching.rs (target/debug/deps/batching-cf0da6d363468b12)

running 1 test

thread 'i091_queued_batches_are_bounded_and_skip_cancelled_or_expired_jobs' (29239995) panicked at tests/batching.rs:117:5:
queued live companions must actually batch
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace
test i091_queued_batches_are_bounded_and_skip_cancelled_or_expired_jobs ... FAILED

failures:

failures:
    i091_queued_batches_are_bounded_and_skip_cancelled_or_expired_jobs

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.27s

error: test failed, to rerun pass `--test batching`

```

## batch_model: u061_padded_batches

Mutation: `masks.extend(std::iter::repeat_n(0u32, width - row.len()));` → `masks.extend(std::iter::repeat_n(1u32, width - row.len()));`

```text
   Compiling llm-d-sc v0.1.0 (/Users/pazqo/projects/llm-d-semantic-classifier)
    Finished `test` profile [unoptimized + debuginfo] target(s) in 2.02s
     Running tests/batch_model.rs (target/debug/deps/batch_model-18f5ae5cce9df842)

running 1 test

thread 'u061_padded_batches_match_individual_forwards_for_both_backbones_and_heads' (29241494) panicked at tests/batch_model.rs:83:5:
max component error 0.13346905
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace
test u061_padded_batches_match_individual_forwards_for_both_backbones_and_heads ... FAILED

failures:

failures:
    u061_padded_batches_match_individual_forwards_for_both_backbones_and_heads

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.30s

error: test failed, to rerun pass `--test batch_model`

```
