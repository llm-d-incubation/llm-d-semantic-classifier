# Test plan — 0.30-openshift

## Strategy (unit / integration / e2e / regression per criterion)
| Criterion | Test | Kind | Fails-for-the-right-reason proof |
|---|---|---|---|
| AC-1 | U-140..U-142 `src/metrics/prometheus.rs`; I-106 `tests/metrics.rs` | unit, integration | evidence/AC-1/RED.md |

## Impact analysis
`src/metrics.rs`, `src/metrics/prometheus.rs`, `src/http.rs`. Required: `make verify`.

`metrics_endpoint_includes_counters` in `src/http.rs` asserts the placeholder
format, which its own comment says will be replaced. U-140 (every counter) and
I-106 (the miss counter, over HTTP) take over its checks.

## Mocks
None.
