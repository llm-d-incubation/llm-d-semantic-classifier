# 0.24 Phase Specification

Backend conformance, server-independent runtime-core, candidate load/warm/atomic swap/drain/unload and alternative backend seam.

This file is expanded ONE criterion at a time. Only AC-1 (server-independent
runtime-core) is specified below. Backend conformance, candidate load/warm,
atomic active-handle switch, drain and unload are NOT yet specified and must be
expanded here, with `tests/TEST_MATRIX.md` IDs, before any of them is built.

## AC-1: an embeddable runtime core

| Field | Answer |
|---|---|
| Problem | An embedding consumer (the Praxis `semantic_classifier` filter, praxis-proxy/ai#2583) imports only the classifier runtime -- `classify::{CandleClassifier, ServiceCore, ClassifierRuntime, ...}`, `metrics`, `taxonomy`, `runtime::modelcar_digest` -- yet depending on this crate compiles tonic, prost, axum and a multi-thread Tokio, and `build.rs` runs protobuf code generation (requiring `protoc`). It cannot opt out. |
| Upstream context | `docs/VERSIONS.md` 0.24: "`runtime-core` does not depend on network server so future library embedding is possible." |
| Existing behavior | Every build, including `--no-default-features`, compiles the gRPC/HTTP server stack and generates protobuf code. |
| Desired behavior | A `server` Cargo feature owns the network stack: tonic, prost, tonic-prost, tokio, tokio-stream, axum, the protobuf build step, and the `grpc`, `http`, `handoff`, `dummy_gateway` and `bench` modules plus the binaries that use them. `default = ["server", "onnx"]`, so existing builds are unchanged. `default-features = false` yields the runtime core alone. |
| Non-goals | Splitting into a workspace of crates; changing any public runtime API; moving Praxis's executor into this crate; ONNX on the embedded path (it remains the separate `onnx` feature, opt-in for embedders); fixing transitive `paste` (via candle's gemm). |
| Compatibility | Default build, binaries, Containerfile and `make verify` unchanged. Embedders currently pinning with default features keep working; they opt out with `default-features = false`. |
| Security impact | Reduces attack surface for embedders: no network listener code is compiled in. No new trust boundary. |
| Rollback | Revert the commit; `server` disappears and everything is unconditional again. |

### Acceptance criteria
- [ ] AC-1 (I-103..I-105), all of:
  - a) with `--no-default-features`, the library's normal AND build dependency graph contains none of tonic, prost, tonic-prost, tonic-prost-build, axum, tokio, tokio-stream (I-103).
  - b) the import set the Praxis filter uses compiles warning-free (`-D warnings`) against `--no-default-features` (I-104).
  - c) the default build still produces every server binary (I-105).

### Negative cases
- N-1: `make verify` (all features) is unchanged and green.
- N-2: no public item of the runtime core changes signature.

### Open questions
- Whether embedders should get a `metrics`-free core (Praxis uses `Metrics`; kept in core).
