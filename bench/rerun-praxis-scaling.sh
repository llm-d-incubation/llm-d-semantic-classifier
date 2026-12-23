#!/usr/bin/env bash
# Praxis scaling arms only, recording per-pod deltas.
#
# campaign-gw.py gained per-pod recording AFTER the Praxis arms had run, so all
# 18 of them carry per_pod_served=None. Praxis's balancing was therefore only
# ever checked by hand, from cumulative counters -- which is exactly the
# comparison that produced a wrong "17.8:1 pinning" read before being corrected
# to ~49/51 (XS-14). vSR and llm-d both have per-pod deltas; this gives Praxis
# the same grade of evidence.
set -uo pipefail
cd "$(dirname "$0")/.."
export KUBECONFIG=${KUBECONFIG:-/tmp/aro2.kubeconfig}
R=bench/results; NS=scbench
die() { echo "ABORT: $*"; exit 1; }

oc -n $NS patch deployment llm-d-sc --type strategic -p \
  '{"spec":{"template":{"spec":{"containers":[{"name":"llm-d-sc","env":[{"name":"LLM_D_SC_MODEL_DIR","value":"/local/models/cost-int8"},{"name":"LLM_D_SC_DISABLE_ONNX","value":"0"}]}]}}}}' >/dev/null
oc -n $NS scale deployment llm-d-sc --replicas=1 >/dev/null
oc -n $NS rollout status deploy/llm-d-sc --timeout=600s || die "rollout failed"
for _ in $(seq 1 60); do
  N=0; BAD=0
  for p in $(oc -n $NS get endpoints llm-d-sc-headless -o jsonpath='{range .subsets[*].addresses[*]}{.targetRef.name} {end}'); do
    N=$((N+1))
    [ "$(oc -n $NS get pod "$p" -o jsonpath='{.spec.containers[0].env[?(@.name=="LLM_D_SC_MODEL_DIR")].value}')" = "/local/models/cost-int8" ] || BAD=1
  done
  [ "$N" = "1" ] && [ "$BAD" = "0" ] && break; sleep 5
done
[ "$N" = "1" ] && [ "$BAD" = "0" ] || die "endpoint set not a single cost-int8 pod (n=$N bad=$BAD)"
echo "=== verified: 1 ready endpoint on cost-int8"

echo "=== $(date -u +%H:%M:%S) START praxis scaling (per-pod recorded)"
if GW_OUT=bench/results/campaign-gw-scaling.json BENCH_RATES=900 \
   python3 -u bench/campaign-gw.py > "$R/praxis-scaling.log" 2>&1; then
  echo "=== $(date -u +%H:%M:%S) DONE  praxis scaling"
  python3 -I - <<'PY'
import json
rows=[json.loads(l) for l in open("bench/results/praxis-scaling.log") if l.startswith("{")]
seen,keep=set(),[]
for r in reversed(rows):
    k=(r.get("replicas"), r.get("offered_rate"), r.get("listener"))
    if k in seen: continue
    seen.add(k); keep.append(r)
keep.reverse()
json.dump(keep, open("bench/results/campaign-gw-scaling.json","w"), indent=2)
print(f"wrote campaign-gw-scaling.json ({len(keep)} arms)")
for r in keep:
    if r.get("listener")!="ai": continue
    pp={k[-6:]:v for k,v in (r.get("per_pod_served") or {}).items()}
    print(f"  r={r['replicas']}: server={r.get('classifier_cls_per_sec')} client={r.get('gateway_rps'):.1f} per-pod={pp}")
PY
else
  echo "=== FAIL praxis scaling"; tail -8 "$R/praxis-scaling.log"
fi
echo "PRAXIS-SCALING COMPLETE"
