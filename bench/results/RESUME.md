# Resume here — what is done, what is open

Parked 2026-10-13 ~19:20 UTC because the laptop was closing. All drivers ran as
LOCAL processes, so nothing is mid-flight; both clusters are at 1 replica and the
standing Waldorf v0.2 environment is 4/4 and untouched.

## Deliverables, current as of parking

| artifact | state |
|---|---|
| `REPORT-v02.md` | 2,302 lines |
| `raw/all-arms.csv` | **163 arms × 39 cols** + 16 per-stack CSVs + README |
| `~/Downloads/llm-d-sc-onnx-vs-candle-datasheet.pdf` | 3 pages |
| `METHOD.md` / `FINDINGS-v02.md` | 17 findings, `XS-n` IDs |

## Complete

- **ARO**, all four stacks: knees (onset / attainment limit / operational knee),
  p50/p90/p99 at 1 replica, and **saturated** 1/2/3-replica scaling with
  per-pod splits. Includes Praxis + llm-d baseline controls, the vSR cache-warm
  control, and the llm-d `round_robin` remedy fully saturated at 700 rps
  (300.6 → 392.4 → 546.4 cls/s, 1.82x, 35/35/30% split).
- **Waldorf**: all three engine knee ladders (30 arms) and 7 of 9 saturating
  scaling arms, every one genuinely saturated (19-64% attainment).
- **Quality**: ONNX fp32 bit-identical to candle (0/427 flips); INT8 changes the
  routing decision on only 1.6% of rows; McNemar p>=0.11 on every plane. Uses
  `llm-d-sc-accuracy`'s own adapter, `cost` task and `genlen` deployment fold.

## Open, in priority order

1. **Waldorf INT8 r2/r3** (~15 min) — the only hole in the saturating sweep.
   `python3 -u bench/waldorf-scale-highrate.py onnx-int8` (it skips completed
   (engine, replicas) pairs, so it will only run the two missing arms).
2. **Waldorf vSR pinning test** (~15 min) — written and deployed, never run:
   `python3 -u bench/waldorf-vsr-scaling.py`. Tests whether XS-16 reproduces on
   different hardware/kube-proxy. It restarts the adapter after each scale so a
   stale channel cannot be mistaken for a pinned one.
3. **Waldorf Praxis** — stack deployed (`bench/deploy/waldorf-praxis-stack.yaml`)
   but the end-to-end probe has NOT passed. Three of my own bugs were fixed
   getting this far: the configmap name took the `-onnx` suffix twice, the
   node-exclusion insert skipped Praxis (it already had an `affinity:` block, so
   it scheduled onto the broken node), and Praxis refuses to run as root on
   vanilla Kubernetes (`insecure_options.allow_root: true` added — OpenShift's
   arbitrary UID meant this never arose on ARO). Next step is to re-probe
   `praxis-onnx:8080` / `:8081` for an `x-tier` header and then run
   `campaign-gw.py` with `GW_OUT`/`BENCH_*` pointed at the `-onnx` objects.
4. **Waldorf llm-d (Envoy + IPP)** — not started. Lowest value: the gateway
   findings are architectural, not hardware-dependent.

## Environment notes

- **Node `gd91fda` on Waldorf is out of disk** (`no space left on device`
  writing `/var/lib/cni/results`), so no pod can create a sandbox there, and the
  scheduler keeps selecting it because the condition is not surfaced as a taint.
  Every bench manifest excludes it by hostname. Worth reporting to whoever runs
  the cluster — it will keep swallowing other people's workloads.
- Waldorf CPU is **AMD EPYC 9274F (Zen 4, 24c/48t) WITH `avx512_vnni`**; ARO is
  **Intel Xeon 8171M (Skylake-SP, 16c/32t) WITHOUT it**. That is the only
  intended difference between the two engine campaigns — model weights, corpus
  bytes (sha256 `5e3d3437...`), binary and CPU limit are identical.
- `campaign-waldorf.py` refuses to run unless its target carries
  `component=classifier-onnx`, after an earlier regex-derived copy pointed at the
  standing v0.2 deployment and patched it. Do not remove that guard.
