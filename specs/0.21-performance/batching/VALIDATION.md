# Local validation — 2026-12-14

Implementation based on `e660fff96a5c4a4f1c98e02e2220c4f29689fe25`, on
`feat/16-inference-batching`. These results describe the local uncommitted
implementation, not a release or cluster qualification.

- `make verify`: passed (format check, Clippy with warnings denied, workspace
  build, and workspace tests with all features).
- `cargo test --locked --test batch_model i025_production_complexity_batch_matches_python_reference -- --ignored --nocapture`:
  passed, comparing the production complexity artifact's padded batch with
  both single-input forwards and the committed Python reference. Existing
  cosine/component tolerances were retained. Sensitivity and cluster/Redis
  tests that are ignored by default are not claimed here.
- Regression sensitivity checks: [RED.md](RED.md). Serial dispatch and unmasked
  padding each triggered a failing assertion; both mutations were restored
  before the successful final gate.
- Performance: [local-m5-pro.json](local-m5-pro.json),
  [table](LOCAL-RESULTS.md), and [conditions/interpretation](README.md).
  Short queued inputs benefit, while mixed lengths and low concurrency can
  regress. Batching remains opt-in with default size 1.

The public wire contract and protobuf files are unchanged. No existing test
assertion or parity threshold was removed or weakened.
