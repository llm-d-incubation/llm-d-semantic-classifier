#!/usr/bin/env bash
# Chained regeneration for the Waldorf scaling re-run.
set -uo pipefail
cd "$(dirname "$0")/.."
R=bench/results
for _ in $(seq 1 240); do
  grep -qE "wrote bench/results/waldorf-campaign.json" "$R/waldorf-scale.log" 2>/dev/null && break
  grep -q "ABORT" "$R/waldorf-scale.log" 2>/dev/null && { echo "ABORTED:"; grep ABORT "$R/waldorf-scale.log" | tail -1; break; }
  pgrep -f "campaign-waldorf.py" >/dev/null || break
  sleep 30
done
python3 -I -c "
import json,os
from collections import Counter
p='bench/results/waldorf-campaign.json'
r=json.load(open(p)) if os.path.exists(p) else []
print(f'waldorf arms: {len(r)}', dict(Counter((x[\"phase\"],x[\"engine_arm\"]) for x in r)))
"
bash bench/make-report.sh
python3 bench/make_engine_datasheet.py >/dev/null 2>&1
"/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" --headless --disable-gpu \
  --no-pdf-header-footer --print-to-pdf="$HOME/Downloads/llm-d-sc-onnx-vs-candle-datasheet.pdf" \
  "file://$PWD/llm-d-sc-onnx-vs-candle-datasheet.html" 2>&1 | grep -o "bytes written.*"
echo "WALDORF-CLOSE2 COMPLETE"
