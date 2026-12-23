#!/usr/bin/env bash
set -uo pipefail
cd "$(dirname "$0")/.."
R=bench/results
for _ in $(seq 1 300); do
  grep -q "wrote bench/results/waldorf-scale-highrate.json" "$R/waldorf-hr.log" 2>/dev/null && break
  grep -q "ABORT" "$R/waldorf-hr.log" 2>/dev/null && { echo "ABORTED:"; grep ABORT "$R/waldorf-hr.log"|tail -1; break; }
  pgrep -f "waldorf-scale-highrate.py" >/dev/null || break
  sleep 30
done
bash bench/make-report.sh
python3 bench/make_engine_datasheet.py >/dev/null 2>&1
"/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" --headless --disable-gpu \
  --no-pdf-header-footer --print-to-pdf="$HOME/Downloads/llm-d-sc-onnx-vs-candle-datasheet.pdf" \
  "file://$PWD/llm-d-sc-onnx-vs-candle-datasheet.html" 2>&1 | grep -o "bytes written.*"
echo "WALDORF-HR-CLOSE COMPLETE"
