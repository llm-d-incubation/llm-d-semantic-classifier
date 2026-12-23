#!/usr/bin/env bash
# Close out the two arms that were voided, now that both have corrected designs:
#   cache-warm  -- guard fixed (it required EVERY row to be 1-replica, but the
#                  cold ladder legitimately contains its scaling arms too)
#   llmd-rr     -- rate 900 -> 400 (900 fails the scorer's 1 s budget open), IPP
#                  restarted after each scale so the gRPC channel re-resolves the
#                  headless pod set, plus a probe and a zero-tier-header abort
set -uo pipefail
cd "$(dirname "$0")/.."
export KUBECONFIG=${KUBECONFIG:-/tmp/aro2.kubeconfig}
R=bench/results
echo "=== $(date -u +%H:%M:%S) waiting for ALL STAGES COMPLETE (scale-highrate)"
for _ in $(seq 1 480); do
  grep -q "ALL STAGES COMPLETE" "$R/run-final2.log" 2>/dev/null && break
  if ! pgrep -f "bash bench/run-final2.sh" >/dev/null; then
    echo "=== run-final2 gone; last lines:"; tail -5 "$R/run-final2.log" 2>/dev/null; break
  fi
  sleep 30
done

bash bench/rerun-cachewarm.sh

echo "=== $(date -u +%H:%M:%S) llmd-rr, corrected design"
bash bench/rerun-llmd-rr.sh

echo "=== $(date -u +%H:%M:%S) regenerating report and datasheet"
bash bench/make-report.sh
python3 bench/make_engine_datasheet.py >/dev/null 2>&1 && echo "engine datasheet HTML regenerated"
echo "CAMPAIGN COMPLETE"
