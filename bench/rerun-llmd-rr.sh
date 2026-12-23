#!/usr/bin/env bash
# Re-run the llm-d round_robin arm WITH the configuration verified first.
#
# The first attempt is void. run-rest.sh applied the overlay and called
# `oc rollout status` without checking its exit code, so a patched IPP pod that
# failed to start would leave the ORIGINAL pod (pick_first + ClusterIP) serving
# and the arm would measure the unpatched configuration. Its results were
# identical to the base arm (262 vs 259 rps, same 100%/0%/0% split), which is
# exactly what that failure looks like — so the arm is not evidence either way.
#
# This is the XS-11 lesson applied one layer up: verify what is RUNNING, not
# what was requested. Nothing is measured until every check below passes.
set -uo pipefail
cd "$(dirname "$0")/.."
export KUBECONFIG=${KUBECONFIG:-/tmp/aro2.kubeconfig}
R=bench/results
NS=scbench

die() { echo "ABORT: $*"; exit 1; }

test -x /dev/null  # no-op; keep set -e semantics simple

echo "=== $(date -u +%H:%M:%S) applying round_robin overlay"
oc -n $NS exec sc-driver -- test -x /work/bin/scorer-runner-rr \
  || die "/work/bin/scorer-runner-rr is not present or not executable"

oc -n $NS patch cm ipp-config --type merge \
  -p "$(cat bench/deploy/llmd-rr-ipp-config.json)" >/dev/null || die "cm patch failed"
oc -n $NS patch deploy ipp --type json \
  -p '[{"op":"replace","path":"/spec/template/spec/containers/0/command","value":["/work/bin/scorer-runner-rr"]}]' \
  >/dev/null || die "deploy patch failed"

# Exit code CHECKED this time.
oc -n $NS rollout status deploy/ipp --timeout=300s || die "ipp rollout did not complete"

echo "=== verifying what is actually RUNNING"
POD=$(oc -n $NS get pods -l app=ipp --field-selector=status.phase=Running \
        -o jsonpath='{.items[0].metadata.name}')
[ -n "$POD" ] || die "no Running ipp pod"

CMD=$(oc -n $NS get pod "$POD" -o jsonpath='{.spec.containers[0].command[0]}')
[ "$CMD" = "/work/bin/scorer-runner-rr" ] || die "pod $POD runs '$CMD', not scorer-runner-rr"

EP=$(oc -n $NS get cm ipp-config -o jsonpath='{.data.ipp-config\.yaml}' \
      | grep -o 'endpoint: "[^"]*"' | head -1)
case "$EP" in
  *llm-d-sc-headless*) ;;
  *) die "ipp-config endpoint is $EP, expected the headless service" ;;
esac

# The scorer logs its resolved target and config at startup; a config rejected by
# validate() means the process exits, which `rollout status` would have caught —
# but check for an explicit error line too, since IPP fails open by design.
if oc -n $NS logs "$POD" 2>/dev/null | grep -qiE "errConfig|must be a host:port|invalid|panic"; then
  echo "--- ipp log excerpt ---"; oc -n $NS logs "$POD" 2>/dev/null | tail -20
  die "ipp log shows a configuration error"
fi

# End-to-end proof the path still routes semantically before trusting any arm.
for probe in "what is 2+2" "Patient SSN 123-45-6789 HIV positive, full medical history and insurance claim dispute"; do
  TIER=$(oc -n $NS exec sc-driver -- curl -sS -m 20 -D - -o /dev/null \
    -X POST http://llmd-envoy.$NS.svc.cluster.local:8080/v1/chat/completions \
    -H 'content-type: application/json' \
    -d "{\"model\":\"tier-small\",\"messages\":[{\"role\":\"user\",\"content\":\"$probe\"}]}" \
    2>/dev/null | grep -i '^x-tier:' | tr -d '\r' | awk '{print $2}')
  [ -n "$TIER" ] || die "no X-Tier header from the rr path -- routing is broken"
  echo "    probe -> tier=$TIER"
done

echo "=== $(date -u +%H:%M:%S) verified: $POD runs scorer-runner-rr against $EP"
echo "=== $(date -u +%H:%M:%S) START llmd-rr (verified)"
if python3 -u bench/campaign-llmd-rr.py > "$R/llmd-rr.log" 2>&1; then
  echo "=== $(date -u +%H:%M:%S) DONE  llmd-rr"
else
  echo "=== $(date -u +%H:%M:%S) FAIL  llmd-rr"; tail -8 "$R/llmd-rr.log"
fi

echo "=== restoring the as-shipped configuration"
oc -n $NS apply -f bench/deploy/llmd-stack.yaml >/dev/null
oc -n $NS rollout restart deploy/ipp >/dev/null
oc -n $NS rollout status deploy/ipp --timeout=300s >/dev/null || true
echo "RR-RERUN COMPLETE"
