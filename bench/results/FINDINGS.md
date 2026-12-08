# llm-d-sc benchmark campaign — findings

ARO cluster, Xeon 8272CL (AVX-512, no VNNI/AMX), 16 vCPU/replica, cost taxonomy.
200k-text frozen corpus, open-loop Poisson, 0 errors across 60 arms.
Full method and caveats: CAMPAIGN-MANIFEST.md

## 1. Knees — llm-d-sc direct gRPC, 1 replica

| engine | knee (rps) | peak served | p50 @knee | p90 @knee | p95 @knee | p99 @knee |
|---|---:|---:|---:|---:|---:|---:|
| candle | **100** | 139.3 | 114.8 | 280.5 | 311.5 | 373.9 |
| onnx | **150** | 320.2 | 108.1 | 214.7 | 241.4 | 294.9 |
| onnx-int8 | **250** | 491.2 | 60.7 | 131.2 | 152.1 | 200.5 |

Engine comparison at peak: **candle 1.00×** · **onnx 2.30×** · **onnx-int8 3.53×**

Knee = last offered rate holding >=95% attainment with p99 within 3x of unloaded.
Past it, offered load buys queueing, not throughput: candle at 1,800 rps still
serves ~137/s at 7.6% attainment with p50 458 ms.

## 2. Scaling — direct gRPC, 1,800 rps offered

| engine | 1 replica | 2 replicas | 3 replicas |
|---|---:|---:|---:|
| candle | 139.3 | 223.1 (1.60×) | 358.6 (2.57×) |
| onnx | 320.2 | 516.9 (1.61×) | 667.1 (2.08×) |
| onnx-int8 | 491.2 | 507.8 (1.03×) | 828.2 (1.69×) |

## 3. Praxis gateway — knee, 1 replica (INT8 classifier)

| offered | semantic :8080 | classifier cls/s | %→large | p50 | p90 | p99 | static :8081 p50 |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 25 | 24.2 | 24.6 | 62% | 221.5 | 281.8 | 354.8 | 6.7 |
| 50 | 49.5 | 49.5 | 62% | 203.3 | 278.9 | 292.1 | 6.7 |
| 100 | 101.6 | 100.4 | 63% | 203.0 | 285.8 | 301.9 | 6.7 |
| 150 | 154.5 | 149.6 | 63% | 202.5 | 279.8 | 305.9 | 6.6 |
| 250 | 254.1 | 247.8 | 62% | 202.3 | 303.0 | 358.5 | 6.6 |
| 400 ⚠ | 361.9 | 393.6 | 62% | 202.1 | 321.4 | 376.0 | 6.5 |
| 600 ⚠ | 446.5 | 477.1 | 62% | 202.0 | 255.2 | 362.6 | 6.4 |
| 900 ⚠ | 487.1 | 485.3 | 62% | 201.9 | 202.9 | 328.9 | 6.3 |

**Gateway knee: ~250 rps.** The classifier tops out at ~485/s, matching its
standalone INT8 peak of 491/s — llm-d-sc is the constraint, not Praxis. The static
listener tracks offered load to 900 rps at p50 6.3-6.7 ms, dead flat.

**p50 is pinned at ~202 ms at every rate** because 62% of traffic routes to the
200 ms large tier: the median request IS a large request. Without the tier split
this reads as 241 ms of classifier overhead; it is mostly the classifier doing its
job. The decision cost shows at p90/p99, not p50.

## 4. Endpoint pinning — v0.2 finding reproduced, and fixed

| filter endpoint | per-pod classifications at 3 replicas |
|---|---|
| ClusterIP (v0.2 default) | **143,598 / 0 / 0** |
| headless + `balance_endpoints` | **8,990 / 8,926 / 8,387** |

The filter holds ONE lazily-connected HTTP/2 channel; kube-proxy balances at
CONNECT time, so a multiplexed channel pins to a single pod forever. Pointing at
the headless Service with `balance_endpoints: true` spreads it evenly.

| replicas | gateway rps | classified | factor | p50 | p99 |
|---:|---:|---:|---:|---:|---:|
| 1 | 394.6 | 17,898 | 1.00× | 681.3 | 862.0 |
| 2 | 649.1 | 29,637 | 1.66× | 346.8 | 823.3 |
| 3 | 586.9 | 26,303 | 1.47× | 204.4 | 1187.6 |

1→2 scales **1.66×** with balancing (against 1.03× without). The 3-replica
regression is cluster capacity, not llm-d-sc: at 3 replicas the worker nodes run
at 95-102% of CPU limits and throttle, which is why p90/p99 blow up while p50
improves.

