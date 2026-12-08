#!/usr/bin/env bash
# llm-d round_robin at a saturating rate on the SHIPPED 1000 ms scorer budget.
#
# The 400 rps arm proved balance on the shipped config but was offered-limited
# (r3 attained 102.9%). The 900 rps arm needed the budget raised to 5000 ms,
# because at 900 the shipped budget falls open en masse. 700 rps is the gap:
# capacity at 3 replicas is ~450-495 cls/s, so 600 offered should saturate
# (~75-82% attainment) while staying far enough under the fail-open cliff.
#
# If it still falls open, the bypass guard aborts rather than recording it, and
# the honest conclusion is that this configuration has no measurable saturated
# ceiling -- the scorer's budget and the classifier's capacity are too close.
set -uo pipefail
cd "$(dirname "$0")/.."
export KUBECONFIG=${KUBECONFIG:-/tmp/aro2.kubeconfig}
R=bench/results; NS=scbench
die() { echo "ABORT: $*"; exit 1; }

oc -n $NS exec sc-driver -- test -x /work/bin/scorer-runner-rr || die "rr binary missing"
# SHIPPED budget: the original overlay, timeout_ms 1000.
oc -n $NS patch cm ipp-config --type merge \
  -p "$(cat bench/deploy/llmd-rr-ipp-config.json)" >/dev/null || die "cm patch failed"
oc -n $NS patch deploy ipp --type json \
  -p '[{"op":"replace","path":"/spec/template/spec/containers/0/command","value":["/work/bin/scorer-runner-rr"]}]' >/dev/null
oc -n $NS rollout status deploy/ipp --timeout=300s || die "ipp rollout failed"
# Wait until EVERY Running ipp pod is the rr binary. Taking .items[0] races a
# terminating pod, which still reports status.phase=Running until it is gone --
# that is what aborted the two previous attempts at this arm.
POD=""
for _ in $(seq 1 60); do
  NAMES=$(oc -n $NS get pods -l app=ipp --field-selector=status.phase=Running \
            -o jsonpath='{range .items[*]}{.metadata.name}{"\n"}{end}')
  [ -n "$NAMES" ] || { sleep 5; continue; }
  OK=1
  for n in $NAMES; do
    C=$(oc -n $NS get pod "$n" -o jsonpath='{.spec.containers[0].command[0]}')
    [ "$C" = "/work/bin/scorer-runner-rr" ] || OK=0
    # A pod with a deletionTimestamp is on its way out; do not measure against it.
    D=$(oc -n $NS get pod "$n" -o jsonpath='{.metadata.deletionTimestamp}')
    [ -z "$D" ] || OK=0
  done
  if [ "$OK" = "1" ]; then POD=$(echo "$NAMES" | head -1); break; fi
  sleep 5
done
[ -n "$POD" ] || die "ipp pods never all settled on scorer-runner-rr: $(oc -n $NS get pods -l app=ipp -o wide 2>&1 | tail -3)"
CM=$(oc -n $NS get cm ipp-config -o jsonpath='{.data.ipp-config\.yaml}')
echo "$CM" | grep -q 'llm-d-sc-headless' || die "endpoint is not headless"
echo "$CM" | grep -q 'timeout_ms: 1000' || die "budget is not the shipped 1000ms"
TIER=$(oc -n $NS exec sc-driver -- curl -sS -m 20 -D - -o /dev/null -X POST \
  http://llmd-envoy.$NS.svc.cluster.local:8080/v1/chat/completions \
  -H 'content-type: application/json' \
  -d '{"model":"tier-small","messages":[{"role":"user","content":"Patient SSN 123-45-6789 HIV positive, full medical history and insurance claim dispute"}]}' \
  2>/dev/null | grep -i '^x-tier:' | tr -d '\r' | awk '{print $2}')
[ -n "$TIER" ] || die "no X-Tier header"
echo "=== verified: $POD, scorer-runner-rr, headless, SHIPPED 1000ms budget, probe tier=$TIER"

echo "=== $(date -u +%H:%M:%S) START llmd-rr shipped-budget ceiling (700 rps)"
if RR_OUT=bench/results/campaign-llmd-rr-shipped700.json BENCH_RATES=700 \
   python3 -u bench/campaign-llmd-rr.py > "$R/llmd-rr-shipped700.log" 2>&1; then
  echo "=== $(date -u +%H:%M:%S) DONE"
  grep '^{' "$R/llmd-rr-shipped700.log" | python3 -I -c "
import sys,json
for l in sys.stdin:
    d=json.loads(l)
    pp={k[-6:]:v for k,v in (d.get('per_pod_served') or {}).items()}
    sv=d.get('classifier_cls_per_sec')
    print(f\"  r={d['replicas']}: server={sv} client={d.get('gateway_rps'):.1f} \"
          f\"attain={(sv or 0)/600*100:.0f}% p50={d['p50_ms']:.0f} p90={d['p90_ms']:.0f} \"
          f\"p99={d['p99_ms']:.0f} per-pod={pp}\")
"
else
  echo "=== FAIL / ABORT"; tail -8 "$R/llmd-rr-shipped700.log"
fi
oc -n $NS apply -f bench/deploy/llmd-stack.yaml >/dev/null
oc -n $NS rollout restart deploy/ipp >/dev/null
echo "RR-SHIPPED600 COMPLETE"
