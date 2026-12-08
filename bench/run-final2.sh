#!/usr/bin/env bash
# Last stage: re-run scale-highrate at 256 workers, then regenerate everything.
#
# The 512-worker attempt was voided for overload collapse (candle r=1 served
# 81.7 cls/s against 112-115 in the 256-worker ladder -- 27% WORSE with double
# the client concurrency, mean latency 3.0 s). 512 connections on a 16-CPU pod
# spend the inference budget on context switches and cache pressure. Arms kept
# as scale-highrate-conc512-void.*.
set -uo pipefail
cd "$(dirname "$0")/.."
export KUBECONFIG=${KUBECONFIG:-/tmp/aro2.kubeconfig}
R=bench/results
echo "=== $(date -u +%H:%M:%S) waiting for FINAL COMPLETE"
for _ in $(seq 1 480); do
  grep -q "FINAL COMPLETE" "$R/run-final.log" 2>/dev/null && break
  if ! pgrep -f "bash bench/run-final.sh" >/dev/null; then
    echo "=== run-final gone without completing; last lines:"; tail -5 "$R/run-final.log" 2>/dev/null; break
  fi
  sleep 30
done
echo "=== $(date -u +%H:%M:%S) START scale-highrate (256 workers)"
if python3 -u bench/scale-highrate.py > "$R/scale-highrate.log" 2>&1; then
  echo "=== $(date -u +%H:%M:%S) DONE  scale-highrate"
else
  echo "=== $(date -u +%H:%M:%S) FAIL  scale-highrate"; tail -8 "$R/scale-highrate.log"
fi
oc -n scbench scale deployment llm-d-sc --replicas=1 >/dev/null 2>&1
echo "=== $(date -u +%H:%M:%S) regenerating report"
bash bench/make-report.sh
python3 bench/make_engine_datasheet.py >/dev/null 2>&1 && echo "regenerated engine datasheet HTML"
echo "ALL STAGES COMPLETE"
