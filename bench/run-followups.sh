#!/usr/bin/env bash
# Wait for run-rest.sh to finish, then run the three experiments it cannot.
#
# This exists as a SEPARATE script on purpose. run-rest.sh was already executing
# when these were written, and bash reads a script incrementally by file offset,
# so editing a running one risks it executing a partial line. (That mistake was
# made twice in this session; the conc-sweep block appended to run-rest.sh will
# not be reached, because bash had already buffered the smaller pre-edit file.)
#
# Three follow-ups:
#   conc-sweep      XS-12: is the 1-replica ceiling inference or connection work?
#   scale-highrate  method §3.2: replica scaling at a rate past the MULTI-replica knee
#   make-report     regenerate the shareable deliverable from everything on disk
set -uo pipefail
cd "$(dirname "$0")/.."
export KUBECONFIG=${KUBECONFIG:-/tmp/aro2.kubeconfig}
R=bench/results

# Wait for the chain, but not forever: if run-rest.sh has died without printing
# its completion line, waiting silently is worse than saying so.
echo "=== $(date -u +%H:%M:%S) waiting for run-rest.sh"
for _ in $(seq 1 720); do          # up to 6h at 30s
  grep -q "ALL CAMPAIGNS COMPLETE" "$R/run-rest.log" 2>/dev/null && break
  if ! pgrep -f "bash bench/run-rest.sh" >/dev/null; then
    echo "=== run-rest.sh is gone and never printed completion; last lines:"
    tail -8 "$R/run-rest.log" 2>/dev/null
    echo "=== proceeding with follow-ups anyway (they do not depend on it)"
    break
  fi
  sleep 30
done

reset_one() {
  oc -n scbench scale deployment llm-d-sc --replicas=1 >/dev/null 2>&1
  oc -n scbench rollout status deploy/llm-d-sc --timeout=600s >/dev/null 2>&1
}

echo "=== $(date -u +%H:%M:%S) START conc-sweep"
reset_one
if python3 -u bench/conc-sweep.py > "$R/conc-sweep.log" 2>&1; then
  echo "=== $(date -u +%H:%M:%S) DONE  conc-sweep"
else
  echo "=== $(date -u +%H:%M:%S) FAIL  conc-sweep"; tail -6 "$R/conc-sweep.log"
fi

echo "=== $(date -u +%H:%M:%S) START scale-highrate"
if python3 -u bench/scale-highrate.py > "$R/scale-highrate.log" 2>&1; then
  echo "=== $(date -u +%H:%M:%S) DONE  scale-highrate"
else
  echo "=== $(date -u +%H:%M:%S) FAIL  scale-highrate"; tail -6 "$R/scale-highrate.log"
fi

echo "=== $(date -u +%H:%M:%S) regenerating report"
bash bench/make-report.sh
echo "FOLLOWUPS COMPLETE"
