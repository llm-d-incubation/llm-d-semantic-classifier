#!/usr/bin/env bash
# llm-d round_robin at a rate that SATURATES 3 replicas, so the remedy gets a
# ceiling and not just a balance proof.
#
# The 400 rps arm proved balance (33/33/33) but was offered-limited: 3 replicas
# keep up with 400, so its 1.65x is a floor. 900 rps would saturate (3 x ~259 =
# ~780 cls/s capacity) but the scorer's shipped 1000 ms budget falls open en
# masse there -- the first attempt measured 900 rps at 8.7 ms p50 with zero
# classification.
#
# So this arm raises the scorer budget to 5000 ms. That is a MODIFIED
# configuration, not the shipped one, and the report must say so: it measures
# what the BALANCER can do once the timeout is not the binding constraint.
set -uo pipefail
cd "$(dirname "$0")/.."
export KUBECONFIG=${KUBECONFIG:-/tmp/aro2.kubeconfig}
R=bench/results; NS=scbench
die() { echo "ABORT: $*"; exit 1; }

oc -n $NS exec sc-driver -- test -x /work/bin/scorer-runner-rr || die "rr binary missing"
oc -n $NS patch cm ipp-config --type merge \
  -p "$(cat bench/deploy/llmd-rr-t5000-ipp-config.json)" >/dev/null || die "cm patch failed"
oc -n $NS patch deploy ipp --type json \
  -p '[{"op":"replace","path":"/spec/template/spec/containers/0/command","value":["/work/bin/scorer-runner-rr"]}]' \
  >/dev/null || die "deploy patch failed"
oc -n $NS rollout status deploy/ipp --timeout=300s || die "ipp rollout failed"

POD=$(oc -n $NS get pods -l app=ipp --field-selector=status.phase=Running -o jsonpath='{.items[0].metadata.name}')
[ -n "$POD" ] || die "no Running ipp pod"
[ "$(oc -n $NS get pod "$POD" -o jsonpath='{.spec.containers[0].command[0]}')" = "/work/bin/scorer-runner-rr" ] \
  || die "pod $POD is not running scorer-runner-rr"
oc -n $NS get cm ipp-config -o jsonpath='{.data.ipp-config\.yaml}' | grep -q 'llm-d-sc-headless' \
  || die "endpoint is not the headless service"
oc -n $NS get cm ipp-config -o jsonpath='{.data.ipp-config\.yaml}' | grep -q 'timeout_ms: 5000' \
  || die "scorer budget is not 5000ms"
TIER=$(oc -n $NS exec sc-driver -- curl -sS -m 20 -D - -o /dev/null -X POST \
  http://llmd-envoy.$NS.svc.cluster.local:8080/v1/chat/completions \
  -H 'content-type: application/json' \
  -d '{"model":"tier-small","messages":[{"role":"user","content":"Patient SSN 123-45-6789 HIV positive, full medical history and insurance claim dispute"}]}' \
  2>/dev/null | grep -i '^x-tier:' | tr -d '\r' | awk '{print $2}')
[ -n "$TIER" ] || die "no X-Tier header -- semantic path broken"
echo "=== verified: $POD runs scorer-runner-rr, headless endpoint, timeout 5000ms, probe tier=$TIER"

echo "=== $(date -u +%H:%M:%S) START llmd-rr saturated (900 rps, 5000ms budget)"
if RR_OUT=bench/results/campaign-llmd-rr-saturated.json BENCH_RATES=900 \
   python3 -u bench/campaign-llmd-rr.py > "$R/llmd-rr-saturated.log" 2>&1; then
  echo "=== $(date -u +%H:%M:%S) DONE  llmd-rr saturated"
  grep '^{' "$R/llmd-rr-saturated.log" | python3 -I -c "
import sys,json
for l in sys.stdin:
    d=json.loads(l)
    pp={k[-6:]:v for k,v in (d.get('per_pod_served') or {}).items()}
    print(f\"  r={d['replicas']}: server={d.get('classifier_cls_per_sec')} client={d.get('gateway_rps'):.1f} \"
          f\"attain={(d.get('gateway_rps') or 0)/900*100:.0f}% p50={d['p50_ms']:.0f}ms per-pod={pp}\")
"
else
  echo "=== FAIL llmd-rr saturated"; tail -10 "$R/llmd-rr-saturated.log"
fi
# Restore the as-shipped configuration.
oc -n $NS apply -f bench/deploy/llmd-stack.yaml >/dev/null
oc -n $NS rollout restart deploy/ipp >/dev/null
echo "RR-SATURATED COMPLETE"
