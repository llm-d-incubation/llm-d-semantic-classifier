#!/usr/bin/env bash
# Final stage: wait for the rr rerun, then redo the cache-warm control at one
# replica and regenerate the report. Separate script rather than an edit to a
# running one (that mistake was made twice already this session).
set -uo pipefail
cd "$(dirname "$0")/.."
R=bench/results
echo "=== $(date -u +%H:%M:%S) waiting for RR-AFTER COMPLETE"
for _ in $(seq 1 480); do
  grep -q "RR-AFTER COMPLETE" "$R/run-rr-after.log" 2>/dev/null && break
  if ! pgrep -f "bash bench/run-rr-after.sh" >/dev/null; then
    echo "=== rr runner gone without completing; last lines:"
    tail -6 "$R/run-rr-after.log" 2>/dev/null
    break
  fi
  sleep 30
done
bash bench/rerun-cachewarm.sh
echo "=== $(date -u +%H:%M:%S) regenerating final report"
bash bench/make-report.sh
echo "FINAL COMPLETE"
