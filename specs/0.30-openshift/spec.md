# 0.30 Phase Specification

Private registry/digest pinning, disconnected start, random UID, NetworkPolicy, scaling, rolling revisions, disruption, resource pressure and observability.

This file is expanded one criterion at a time. Only AC-1 (Prometheus output on
`/metrics`) is specified below. The rest must be expanded here, with
`tests/TEST_MATRIX.md` IDs, before it is built.

## AC-1: Prometheus output on `/metrics`

| Field | Answer |
|---|---|
| Problem | Operators cannot scrape or alert on the latency histograms and cache counters the service already records. |
| Upstream context | Issue #11; `docs/known-gaps.md`, "No metrics export". |
| Existing behavior | `/metrics` returns a placeholder text with p50 and p99 per stage. It takes the metrics lock five times, so one page can mix moments. |
| Desired behavior | `/metrics` returns the metrics below in the Prometheus text format 0.0.4, all read under one lock. |
| Non-goals | New instrumentation: queue depth, rejected requests, error counts, model and classifier revision labels, `llm_d_sc_classify_total`. Also OpenTelemetry, manifests, dashboards and alert rules. |
| Compatibility | The placeholder body is replaced. The stderr `llm-d-sc metrics:` line and every existing public type stay as they are. No new dependency. |
| Security impact | Label values are fixed in the code, so no prompt, session or request ID can reach the page. |
| Rollback | Revert the commit. |

### Metrics

| Name | Type | Labels |
|---|---|---|
| `llm_d_sc_request_duration_seconds` | histogram | none |
| `llm_d_sc_stage_duration_seconds` | histogram | `stage`: `queue`, `tokenize`, `forward` |
| `llm_d_sc_cache_lookups_total` | counter | `result`: `hit`, `miss`, `coalesced` |
| `llm_d_sc_l2_cache_lookups_total` | counter | `result`: `hit`, `miss` |
| `llm_d_sc_l2_cache_degraded_operations_total` | counter | none |
| `llm_d_sc_queue_discarded_total` | counter | `reason`: `expired`, `cancelled` |

- Total latency has its own name. As a `stage` value it would be added to its own parts in a sum.
- `llm_d_sc_request_duration_seconds_count` counts successful requests, not traffic. Rejected and failed requests are not in it.
- Loading a model records one warm-up sample for `tokenize` and one for `forward`.

### Bucket bounds

Powers of two from 8 us to 16.8 s, plus quarter steps between 4 and 262 ms, where
model forwards run. All 40 are exact edges of the existing histogram, so no count
is estimated. Round bounds such as 1 ms are not edges.

Prometheus bounds include their own value and the histogram's do not. A sample of
exactly one bound, to the nanosecond, therefore counts in the next bucket.

### Acceptance criteria
- [ ] AC-1 (U-140..U-142, I-106), all of:
  - a) the page matches the contract above, with the right value in every series (U-140).
  - b) counts are exact around every bound, and a sample above the last bound is only in `+Inf` and `_count` (U-141).
  - c) every series exists at zero before the first request (U-142).
  - d) a request served over gRPC shows up in an HTTP scrape with content type `text/plain; version=0.0.4` (I-106).

### Negative cases
- N-1: the stderr `llm-d-sc metrics:` line does not change; `hack/cluster-evidence` and the benchmark scripts parse it.
- N-2: `--no-default-features` builds without the server stack (I-103, I-104).

### Open questions
- Are these bucket bounds acceptable? Changing them later breaks alerts that name a bound.
- S-060 (a real Prometheus scrape in a cluster) is not covered: the manifests do not expose the HTTP port yet.
