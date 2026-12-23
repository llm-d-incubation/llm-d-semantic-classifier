# Test plan — 0.24-runtime-pluggability

## Strategy (unit / integration / e2e / regression per criterion)
| Criterion | Test | Kind | Fails-for-the-right-reason proof |
|---|---|---|---|
| AC-1 | I-103..I-105 `tests/embedded_build.sh` (dependency graph; embedder import set via `examples/embedded.rs`; default binaries) | build contract | Before: `cargo tree --no-default-features` listed tonic/prost/prost-build/axum/tokio (evidence/AC-1/RED.md) |

## Impact analysis
Cargo.toml, build.rs, src/lib.rs, `#![cfg(feature = "server")]` on server-only
integration tests and examples. Required: `make verify`, `tests/embedded_build.sh`.

## Evidence ledger gap
`hack/test-report` records only `cargo test` result lines, so these shell-run
IDs (like `tests/fetch_model.sh`) show as pending in spec-check. Execution
evidence is in `evidence/AC-1/GREEN.md`; wiring script IDs into the ledger is a
separate maintainer decision about the evidence machinery.

## Mocks
None.
