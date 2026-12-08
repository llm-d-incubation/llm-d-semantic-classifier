#!/usr/bin/env bash
# Last gap in the matrix: vSR had a scaling probe on Waldorf but no knee ladder.
# CONC=1024 because 256 caps the driver at ~750 rps against a ~340 ms mean,
# which is below the top rung (XS-19).
set -uo pipefail
cd "$(dirname "$0")/.."
export KUBECONFIG=${KUBECONFIG:-$HOME/.kube/coreweave-waldorf.yaml}
R=bench/results
echo "=== $(date +%H:%M:%S) START waldorf vsr knee ladder"
python3 -u bench/campaign-vsr-waldorf.py > "$R/waldorf-vsr.log" 2>&1 \
  && echo "=== $(date +%H:%M:%S) DONE waldorf vsr" \
  || { echo "=== incomplete"; tail -5 "$R/waldorf-vsr.log"; }
kubectl -n cnuland-dev scale deployment llm-d-sc-onnx --replicas=1 >/dev/null 2>&1
echo "=== $(date +%H:%M:%S) regenerating"
bash bench/make-report.sh 2>&1 | tail -3
python3 bench/make_engine_datasheet.py
"/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" --headless --disable-gpu \
  --no-pdf-header-footer --print-to-pdf="$HOME/Downloads/llm-d-sc-onnx-vs-candle-datasheet.pdf" \
  "file://$PWD/llm-d-sc-onnx-vs-candle-datasheet.html" 2>&1 | grep -o "bytes written.*"
echo "WALDORF-VSR-KNEE COMPLETE"
