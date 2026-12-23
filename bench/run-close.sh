#!/usr/bin/env bash
# Final closeout: wait for the round_robin arm, then measure vSR scaling with
# per-pod deltas, then regenerate the report, raw bundle and the PDF datasheet.
set -uo pipefail
cd "$(dirname "$0")/.."
export KUBECONFIG=${KUBECONFIG:-/tmp/aro2.kubeconfig}
R=bench/results
echo "=== $(date -u +%H:%M:%S) waiting for the round_robin arm"
for _ in $(seq 1 240); do
  grep -qE "RR-RERUN COMPLETE" "$R/llmd-rr-rerun3.log" 2>/dev/null && break
  pgrep -f "rerun-llmd-rr.sh" >/dev/null || { echo "=== rr runner gone"; break; }
  sleep 30
done
echo "--- rr outcome ---"; tail -4 "$R/llmd-rr-rerun3.log" 2>/dev/null

bash bench/rerun-vsr-scaling.sh

echo "=== $(date -u +%H:%M:%S) regenerating report, raw bundle and PDF"
bash bench/make-report.sh
python3 bench/make_engine_datasheet.py >/dev/null 2>&1 \
  && "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" --headless --disable-gpu \
       --no-pdf-header-footer \
       --print-to-pdf="$HOME/Downloads/llm-d-sc-onnx-vs-candle-datasheet.pdf" \
       "file://$PWD/llm-d-sc-onnx-vs-candle-datasheet.html" 2>&1 | grep -o "bytes written.*"
oc -n scbench scale deployment llm-d-sc --replicas=1 >/dev/null 2>&1
echo "CLOSEOUT COMPLETE"
