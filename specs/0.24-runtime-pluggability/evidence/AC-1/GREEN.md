# AC-1 GREEN

- Tests: I-103, I-104, I-105 (`tests/embedded_build.sh`, also run by `make test`
  via the new `test-embedded-build` target).
- Tree: `feat/embedded-runtime-core`, base 9c6db7f, with the AC-1 change.
- Focused: `./tests/embedded_build.sh` -> exit 0

```
[I-103] dependency graph with --no-default-features
[I-103] PASS
[I-104] embedder import set compiles warning-free with --no-default-features
[I-104] PASS
[I-105] default features build every server binary
[I-105] PASS
```

- Embedded graph: 159 crates (`cargo tree --no-default-features -e normal`) vs
  213 for the default build; none of tonic/prost/prost-build/tonic-prost(-build)/
  axum/tokio/tokio-stream.
- Core-only suite: `cargo test --locked --no-default-features` -> 116 passed,
  0 failed, 27 ignored.
- N-1: `make verify` (all features; ORT_DYLIB_PATH set,
  LLM_D_SC_ONNX_REQUIRE_TESTS=1) -> exit 0, 225 passed / 0 failed / 43 ignored,
  identical to the pre-change staging gate; I-103..I-105 PASS inside it.
- Containerfile dependency-cache stub layer reproduced in a scratch dir with
  the new manifest: builds (Cargo only resolves paths of requested targets).
- `hack/test-impact`: FULL SUITE (unmapped surface) -> satisfied by `make verify`.
- `hack/spec-check 0.24-runtime-pluggability`: OK, AC-1 shows 0/3 green because
  `hack/test-report` reads only `cargo test` lines (see test-plan "Evidence ledger gap").

## Implementation facts (current)
- Feature `server` (in `default`) owns tonic, prost, tonic-prost, tokio,
  tokio-stream, axum and the optional build-dep tonic-prost-build; `build.rs`
  generates protobuf code only under it.
- Gated modules: grpc, http, handoff, dummy_gateway, bench. Gated binaries:
  llm-d-sc-server, -gateway-probe, -load, bench-runner (now declared), playground
  (via `playground` -> `server`). Gated example: batch_bench.
- 15 server-only integration tests carry `#![cfg(feature = "server")]`.
- Hygiene in the same no-default build: `onnx_disabled` gated on `onnx`;
  examples onnx_batch / onnx_mem declare `required-features = ["onnx"]`
  (`cargo test --no-default-features` failed on staging before this).
- No public runtime API changed (N-2).
