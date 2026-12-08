# Campaign manifest

Methodology rule: every result carries a manifest. This is it.

| Field | Value |
|---|---|
| date | 2026-10-13 |
| cluster | Azure Red Hat OpenShift `api.ubthquco.eastus.aroapp.io` |
| namespace | `scbench` |
| llm-d-sc branch | `onnx-experimentation` (off `main` @ `1ba8090`) |
| build | `cargo build --release --bins`, default features (onnx on) |
| model | `cnuland/llm-d-sc-cost` @ `685354650683112d7a13209a90ced7e5656d1245` |
| INT8 variant | `hack/export-onnx --int8`, dynamic per-channel QInt8, same revision |
| ONNX Runtime | 1.30.0 linux-x64, `ORT_DYLIB_PATH`, `load-dynamic` |
| taxonomy | cost (4 labels: MINIMAL/LOW/MODERATE/HIGH) |
| Praxis | 0.5.2 vendored, `llm-d-sc-praxis-filter` compiled in (verified in binary) |
| endpoints | asyncio simulators, small TTFT 5 ms / large TTFT 200 ms |
| corpus | `gen_corpus.py` seed 20260903 — 200,000 unique texts, 12 domains, 2-18,717 bytes, mean 65 tokens |
| target CPU | Intel Xeon Platinum 8272CL (Cascade Lake) — AVX-512, **no VNNI, no AMX** |
| target shape | 16 vCPU, `LLM_D_SC_INFERENCE_WORKERS=16`, `RAYON_NUM_THREADS=1` |
| storage | binaries/corpus on Azure Files RWX; **ModelCar staged to node-local emptyDir** |
| driver | `llm-d-sc-load` (this repo), open-loop Poisson, shared arrival schedule |
| driver node | always DIFFERENT from targets (pod anti-affinity) |
| percentiles | nearest-rank over requests that STARTED inside the measurement window |
| throughput | server-side `served=` counter sampled as a RATE (4 x 6s windows, extremes dropped) |
| arms | 36 direct-gRPC + 18 gateway + 3+3 balanced-scaling = 60 |
| errors | 0 across every arm |

## Raw data

    bench/results/campaign.json                      36 arms, direct gRPC
    bench/results/campaign-gw.json                   18 arms, through Praxis
    bench/results/praxis-balanced-scaling-c256.json   3 arms, headless + balance_endpoints
    bench/results/praxis-balanced-scaling.json        3 arms, SUPERSEDED (driver-limited, see below)
    bench/results/campaign-run1-clamped.json         36 arms, SUPERSEDED (pacing bug, see below)
    bench/results/REPORT.md                          generated tables

Every published figure is recomputable from these with `bench/report.py`.

## Known limits of this campaign

- **Absolutes are not comparable to the v0.2 datasheet.** This hardware is much
  slower: candle peaks at 139 cls/sec/replica here against ~463 there, with
  forward p50 106 ms against an implied ~33 ms. Same code, same model, same
  token distribution (verified: mean 65 vs 63 tokens). The ENGINE comparison
  within this cluster is what is sound.
- **Max 3 replicas.** At 16 vCPU each with the driver holding 24 on its own
  node, only three of four worker nodes have room. At 3 replicas the cluster
  runs at 95-102% of CPU limits, so the r=3 gateway regression is throttling,
  not a scaling property.
- **n=1 per arm.** No repetition, no confidence intervals. Deltas under ~10%
  should not be read as real.
- **Endpoints are simulators**, so gateway arms isolate routing overhead and
  say nothing about real token generation.
- **Not run: vLLM Semantic Router adapter, and llm-d (Istio + InferencePool +
  EPP).** Only llm-d-sc direct and Praxis were measured.

## Harness corrections made during the campaign

Five defects were found and fixed BEFORE the published numbers were taken. The
superseded runs are retained above so the corrections are auditable.

1. **Closed-loop pacing.** The driver slept the inter-arrival gap AFTER each
   response, making the interval gap + service time. Offered load collapsed as
   the server slowed -- 79/s achieved against 100/s offered. A closed-loop
   driver structurally cannot find a knee.
2. **Window-edge double counting.** Counting completions inside a window counts
   requests begun before it and finished inside, and vice versa. Now only
   requests that START inside the window are counted.
3. **Gap clamp.** The exponential gap was clamped at 2s, truncating the tail
   whenever the per-worker mean gap approached it and inflating offered rate.
4. **Per-worker pacing.** Dividing the rate across 64 workers left each drawing
   ~10 gaps, and the first 10 draws of the PRNG average 0.80 of the intended
   gap -- a systematic 1.25x inflation that COMPOUNDED because every worker used
   the same sequence. Measured 194% attainment at a requested 20 rps. Replaced
   with ONE shared arrival schedule, exact for any worker count.
5. **No drain between arms.** Each arm measured its predecessor's backlog:
   204% attainment and p50 bouncing 1.2 -> 443 -> 32 -> 631 ms across a
   monotonic ladder. Arms now wait for the served counter to go quiet.

Post-fix pacing accuracy: 93.5% / 98.9% / 103.0% / 103.4% / 100.3% across the
ladder.
