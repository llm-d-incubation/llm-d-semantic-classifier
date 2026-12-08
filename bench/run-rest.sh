#!/usr/bin/env bash
# Recovery runner: redo the direct campaign's SCALE phase with per-pod engine
# verification, then run the four gateway stacks and the cache-warm control.
#
# Why only the scale phase is redone: the 30 knee arms are sound. At one replica
# the old readiness gate (`len(pods()) == replicas`) waits for exactly one Ready
# pod and the engine read-back then verifies that pod, so no mixing is possible.
# The scale arms had no such protection -- the gate is satisfied by one old-RS
# pod plus one new one, and the scale phase discarded configure()'s result
# entirely. An arm labelled `onnx, 2 replicas` measured 472.5 cls/s against
# 152.5 at one replica; it was really two onnx-INT8 pods left over from the
# previous ladder. The unverified arms are kept as
# campaign-scalearms-unverified-superseded.json.
set -uo pipefail
cd "$(dirname "$0")/.."
export KUBECONFIG=${KUBECONFIG:-/tmp/aro2.kubeconfig}
R=bench/results

run() {
  local name=$1; shift
  echo "=== $(date -u +%H:%M:%S) START $name"
  if python3 -u "$@" > "$R/$name.log" 2>&1; then
    echo "=== $(date -u +%H:%M:%S) DONE  $name ($(grep -c '^{' "$R/$name.log") rows)"
  else
    echo "=== $(date -u +%H:%M:%S) FAIL  $name -- last lines:"; tail -6 "$R/$name.log"
    return 1
  fi
  oc -n scbench scale deployment llm-d-sc --replicas=1 >/dev/null 2>&1
  oc -n scbench rollout status deploy/llm-d-sc --timeout=600s >/dev/null 2>&1
}

run direct-scale bench/campaign.py --phase=scale || exit 1
run praxis       bench/campaign-gw.py   || exit 1
run vsr          bench/campaign-vsr.py  || exit 1
run llmd         bench/campaign-llmd.py || exit 1

# llm-d round_robin counterpart: scaling arms only, to quantify what the
# scorer's default pick_first balancer costs at >1 replica (finding XS-8).
if oc -n scbench exec sc-driver -- test -x /work/bin/scorer-runner-rr 2>/dev/null; then
  echo "=== $(date -u +%H:%M:%S) START llmd-rr"
  oc -n scbench patch cm ipp-config --type merge \
    -p "$(cat bench/deploy/llmd-rr-ipp-config.json)" >/dev/null
  oc -n scbench patch deploy ipp --type json \
    -p '[{"op":"replace","path":"/spec/template/spec/containers/0/command","value":["/work/bin/scorer-runner-rr"]}]' >/dev/null
  oc -n scbench rollout status deploy/ipp --timeout=300s >/dev/null
  if python3 -u bench/campaign-llmd-rr.py > "$R/llmd-rr.log" 2>&1; then
    echo "=== $(date -u +%H:%M:%S) DONE  llmd-rr"
  else
    echo "=== $(date -u +%H:%M:%S) FAIL  llmd-rr"; tail -6 "$R/llmd-rr.log"
  fi
  # Leave the namespace describing the as-shipped POC, not the bench variant.
  oc -n scbench apply -f bench/deploy/llmd-stack.yaml >/dev/null
  oc -n scbench rollout restart deploy/ipp >/dev/null
else
  echo "=== SKIP llmd-rr: /work/bin/scorer-runner-rr not present"
fi

# Cache-warm control. The cold ladder is moved aside FIRST: campaign-vsr.py
# always writes campaign-vsr.json, so renaming afterwards would overwrite the
# cold data and then rename the warm data over its own name.
echo "=== $(date -u +%H:%M:%S) START vsr-cachewarm"
mv "$R/campaign-vsr.json" "$R/campaign-vsr-cold.json"
if BENCH_UNIQUE=0 python3 -u bench/campaign-vsr.py > "$R/vsr-cachewarm.log" 2>&1; then
  mv "$R/campaign-vsr.json" "$R/campaign-vsr-cachewarm.json"
  echo "=== $(date -u +%H:%M:%S) DONE  vsr-cachewarm"
else
  echo "=== $(date -u +%H:%M:%S) FAIL  vsr-cachewarm"; tail -6 "$R/vsr-cachewarm.log"
fi
mv "$R/campaign-vsr-cold.json" "$R/campaign-vsr.json"

# XS-12: is the single-replica ceiling set by inference or by connection
# handling? Runs last, at 1 replica, with nothing else driving the classifier.
oc -n scbench scale deployment llm-d-sc --replicas=1 >/dev/null 2>&1
oc -n scbench rollout status deploy/llm-d-sc --timeout=600s >/dev/null 2>&1
echo "=== $(date -u +%H:%M:%S) START conc-sweep"
if python3 -u bench/conc-sweep.py > "$R/conc-sweep.log" 2>&1; then
  echo "=== $(date -u +%H:%M:%S) DONE  conc-sweep"
else
  echo "=== $(date -u +%H:%M:%S) FAIL  conc-sweep"; tail -6 "$R/conc-sweep.log"
fi

echo "ALL CAMPAIGNS COMPLETE"
