#!/usr/bin/env bash
# Wait for the follow-up chain, then re-run the verified llm-d round_robin arm
# and regenerate the report. Separate script, not an edit to a running one.
set -uo pipefail
cd "$(dirname "$0")/.."
R=bench/results
echo "=== $(date -u +%H:%M:%S) waiting for FOLLOWUPS COMPLETE"
for _ in $(seq 1 480); do
  grep -q "FOLLOWUPS COMPLETE" "$R/run-followups.log" 2>/dev/null && break
  if ! pgrep -f "bash bench/run-followups.sh" >/dev/null; then
    echo "=== follow-up runner gone without completing; last lines:"
    tail -6 "$R/run-followups.log" 2>/dev/null
    break
  fi
  sleep 30
done
bash bench/rerun-llmd-rr.sh
echo "=== $(date -u +%H:%M:%S) regenerating report"
bash bench/make-report.sh
echo "RR-AFTER COMPLETE"
