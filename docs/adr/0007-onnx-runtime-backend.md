# ADR-0007: ONNX Runtime as an optional encoder backend

Status: **EXPERIMENT** (branch `onnx-experimentation`, not for merge as-is)
Date: 2026-10-08

## Context

Two research reports proposed a custom inference engine. Most of what they
recommend does not apply: llm-d-sc runs ONE forward over <=256 tokens and returns
a 384-d vector. It never decodes, has no KV cache, and no autoregressive loop, so
PagedAttention, continuous batching, speculative decoding, FlexGen offload and
TensorRT-LLM are all solving a problem we do not have.

One recommendation survived: swap the executor. The model forward is **99.4% of
request latency (S-080)**, so it is the only stage where a speedup can matter, and
candle is built here with neither `mkl` nor `accelerate` -- its GEMM is the
portable fallback while ONNX Runtime ships hand-tuned MLAS kernels.

## Decision (for the experiment)

Add `ort` behind an **optional `onnx` feature**, as a third `Backbone` variant.
The default build is byte-identical to today: `make verify` passes with 172 tests
and the dependency is not compiled.

Three choices worth recording:

1. **The seam is `Backbone::forward`, not a new Embedder.** Everything after the
   forward -- masked mean pool, L2 normalise, head, anchor ranking -- is then
   literally the same code for both engines, so a parity failure can only mean the
   encoder diverged. A parallel pooling path would make divergence ambiguous.

2. **`load-dynamic`, not `download-binaries`.** The build script that fetches a
   prebuilt ONNX Runtime hung for 63 minutes on 1.6s of CPU. A build that can hang
   on a network fetch does not belong in CI. The library is resolved at runtime
   from `ORT_DYLIB_PATH`, which also lets a deployment pin the exact onnxruntime
   it was validated against.

3. **A pool of sessions, one per inference worker.** ORT's `Run` is **not thread
   safe** -- the `ort` crate takes `&mut self` for this reason and says so in its
   own source. A single shared session behind a Mutex would serialise every
   forward and cap throughput at 1/latency regardless of pool width. Sessions mmap
   the external weight file, so N sessions do not cost N copies of the weights.

## Consequences

- ONNX is a **build artifact** of the same pinned revision as the safetensors, not
  a second source of truth. `hack/export-onnx` produces it; the safetensors path
  stays loadable, which is what lets the two be compared at all.
- Serving must be gated on parity. `examples/onnx_ab` refuses to report timings
  unless the engines agree to < 1e-3, because a faster engine computing a
  different function is not a faster engine.
- `Embedder::engine()` reports which executor is resident. Without it an operator
  cannot tell from outside whether the export was picked up or silently skipped --
  the same class of silent fallback that once served a whole campaign on the wrong
  taxonomy.

## Status of the claim

The headline "~6x" is true only single-stream on ARM. Measured on x86 Sapphire
Rapids at production concurrency (16 workers / 16 vCPU) the gain is **1.8x**.
See `docs/benchmarks/onnx-ab.md`. This ADR does not recommend adopting the
backend; it records what was built and measured.
