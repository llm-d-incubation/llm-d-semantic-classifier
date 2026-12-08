#!/usr/bin/env bash
# vSR scaling arms only, with per-pod deltas, to give its pinning claim the same
# grade of evidence llm-d's has.
#
# vSR's 2- and 3-replica arms reported a NULL server counter -- `served()`
# returns None when any pod lacks a `served=` line, and a pod receiving zero
# traffic never emits one. Combined with flat client throughput
# (262.6 -> 265.4 -> 268.3 rps) that is suggestive of pinning but indirect.
# Per-pod deltas make it direct.
set -uo pipefail
cd "$(dirname "$0")/.."
export KUBECONFIG=${KUBECONFIG:-/tmp/aro2.kubeconfig}
R=bench/results
NS=scbench
die() { echo "ABORT: $*"; exit 1; }

# Measure against the SAME classifier the original vSR ladder used.
oc -n $NS patch deployment llm-d-sc --type strategic -p \
  '{"spec":{"template":{"spec":{"containers":[{"name":"llm-d-sc","env":[{"name":"LLM_D_SC_MODEL_DIR","value":"/local/models/cost-int8"},{"name":"LLM_D_SC_DISABLE_ONNX","value":"0"}]}]}}}}' \
  >/dev/null || die "engine patch failed"
oc -n $NS scale deployment llm-d-sc --replicas=1 >/dev/null
oc -n $NS rollout status deploy/llm-d-sc --timeout=600s || die "rollout failed"

# Verify every READY endpoint is the engine asked for (XS-11): a Terminating pod
# is already out of the endpoint set and harmless, two Ready engines are not.
for _ in $(seq 1 60); do
  BAD=0; N=0
  for p in $(oc -n $NS get endpoints llm-d-sc-headless -o jsonpath='{range .subsets[*].addresses[*]}{.targetRef.name} {end}'); do
    N=$((N+1))
    D=$(oc -n $NS get pod "$p" -o jsonpath='{.spec.containers[0].env[?(@.name=="LLM_D_SC_MODEL_DIR")].value}')
    [ "$D" = "/local/models/cost-int8" ] || BAD=1
  done
  [ "$N" = "1" ] && [ "$BAD" = "0" ] && break
  sleep 5
done
[ "$N" = "1" ] && [ "$BAD" = "0" ] || die "endpoint set not a single cost-int8 pod (n=$N bad=$BAD)"
echo "=== verified: 1 ready endpoint on cost-int8"

echo "=== $(date -u +%H:%M:%S) START vsr scaling (per-pod recorded)"
if VSR_OUT=bench/results/campaign-vsr-scaling.json BENCH_RATES=900 python3 -u bench/campaign-vsr.py > "$R/vsr-scaling.log" 2>&1; then
  echo "=== $(date -u +%H:%M:%S) DONE  vsr scaling"
  python3 -I - <<'PY'
import json
rows=[json.loads(l) for l in open("bench/results/vsr-scaling.log") if l.startswith("{")]
seen,keep=set(),[]
for r in reversed(rows):
    k=(r.get("replicas"), r.get("offered_rate"))
    if k in seen: continue
    seen.add(k); keep.append(r)
keep.reverse()
json.dump(keep, open("bench/results/campaign-vsr-scaling.json","w"), indent=2)
print(f"wrote campaign-vsr-scaling.json ({len(keep)} arms)")
for r in keep:
    pp={k:v for k,v in (r.get("per_pod_served") or {}).items()}
    print(f"  r={r['replicas']}: client={r.get('adapter_rps'):.1f} rps per-pod={pp}")
PY
else
  echo "=== $(date -u +%H:%M:%S) FAIL  vsr scaling"; tail -8 "$R/vsr-scaling.log"
fi
echo "VSR-SCALING COMPLETE"
