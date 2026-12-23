#!/usr/bin/env bash
# Run all four stack campaigns in sequence against the frozen benchmark corpus.
#
# Sequential, not parallel, and this is not a performance oversight: every arm
# drives the SAME llm-d-sc deployment, and the scaling arms rescale it. Two
# campaigns at once would each measure the other's load.
#
# Each campaign aborts on its first bad arm rather than recording it, so a
# failure here stops the chain instead of producing a file of nulls.
set -uo pipefail
cd "$(dirname "$0")/.."

export KUBECONFIG=${KUBECONFIG:-/tmp/aro2.kubeconfig}
R=bench/results
mkdir -p "$R"

run() {
  local name=$1 script=$2
  echo "=== $(date -u +%H:%M:%S) START $name"
  if python3 -u "$script" > "$R/$name.log" 2>&1; then
    echo "=== $(date -u +%H:%M:%S) DONE  $name ($(grep -c '^{' "$R/$name.log") arms)"
  else
    echo "=== $(date -u +%H:%M:%S) FAIL  $name (exit $?) -- last lines:"
    tail -5 "$R/$name.log"
    return 1
  fi
  # Leave the classifier at 1 replica so the next campaign's single-replica
  # ladder is not silently measured against whatever the last scaling arm left.
  oc -n scbench scale deployment llm-d-sc --replicas=1 >/dev/null 2>&1
  oc -n scbench rollout status deploy/llm-d-sc --timeout=600s >/dev/null 2>&1
}

run direct   bench/campaign.py      || exit 1
run praxis   bench/campaign-gw.py   || exit 1
run vsr      bench/campaign-vsr.py  || exit 1
run llmd     bench/campaign-llmd.py || exit 1

# llm-d round_robin counterpart: scaling arms only. The IPP scorer ships with
# grpc's default pick_first balancer against a ClusterIP, which pins the whole
# fleet to one pod; this arm measures what that costs. Requires the go builder
# and the rr binary, so it is guarded rather than assumed.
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
    echo "=== $(date -u +%H:%M:%S) FAIL  llmd-rr"; tail -5 "$R/llmd-rr.log"
  fi
  # Put the base arm's configuration back so the namespace is left describing
  # the as-shipped POC rather than the bench variant.
  oc -n scbench apply -f bench/deploy/llmd-stack.yaml >/dev/null
  oc -n scbench rollout restart deploy/ipp >/dev/null
else
  echo "=== SKIP llmd-rr: /work/bin/scorer-runner-rr not built "\
       "(run bench/patches/apply-rr.sh in the go builder)"
fi

# Cache-warm control: the same vSR ladder with the exact-result cache allowed to
# serve measured requests. Reported alongside the always-cold numbers so the
# cache's contribution is a measured quantity rather than a confound.
echo "=== $(date -u +%H:%M:%S) START vsr-cachewarm"
# campaign-vsr.py always writes campaign-vsr.json, so the always-cold result is
# moved out of the way FIRST. Doing the rename afterwards would have the warm
# run overwrite the cold file and then rename the warm data over its own name,
# losing the cold ladder entirely.
mv "$R/campaign-vsr.json" "$R/campaign-vsr-cold.json"
if BENCH_UNIQUE=0 python3 -u bench/campaign-vsr.py > "$R/vsr-cachewarm.log" 2>&1; then
  mv "$R/campaign-vsr.json" "$R/campaign-vsr-cachewarm.json"
  echo "=== $(date -u +%H:%M:%S) DONE  vsr-cachewarm"
else
  echo "=== $(date -u +%H:%M:%S) FAIL  vsr-cachewarm"
  tail -5 "$R/vsr-cachewarm.log"
fi
mv "$R/campaign-vsr-cold.json" "$R/campaign-vsr.json"

echo "ALL CAMPAIGNS COMPLETE"
