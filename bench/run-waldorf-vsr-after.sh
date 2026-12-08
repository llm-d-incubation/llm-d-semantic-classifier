#!/usr/bin/env bash
# Chain after the saturating engine sweep: both drive the same classifier.
set -uo pipefail
cd "$(dirname "$0")/.."
R=bench/results
for _ in $(seq 1 300); do
  grep -q "wrote bench/results/waldorf-scale-highrate.json" "$R/waldorf-hr.log" 2>/dev/null && break
  pgrep -f "waldorf-scale-highrate.py" >/dev/null || break
  sleep 30
done
echo "=== $(date -u +%H:%M:%S) START waldorf vsr pinning test"
python3 -u bench/waldorf-vsr-scaling.py > "$R/waldorf-vsr.log" 2>&1 || { echo FAIL; tail -5 "$R/waldorf-vsr.log"; }
kubectl -n cnuland-dev scale deployment llm-d-sc-onnx --replicas=1 >/dev/null 2>&1
bash bench/make-report.sh
python3 bench/make_engine_datasheet.py >/dev/null 2>&1
"/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" --headless --disable-gpu \
  --no-pdf-header-footer --print-to-pdf="$HOME/Downloads/llm-d-sc-onnx-vs-candle-datasheet.pdf" \
  "file://$PWD/llm-d-sc-onnx-vs-candle-datasheet.html" 2>&1 | grep -o "bytes written.*"
echo "WALDORF-VSR-CLOSE COMPLETE"
