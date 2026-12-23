#!/usr/bin/env bash
# Wait for the Waldorf scaling arms, then regenerate EVERY deliverable:
# report, raw bundle and the PDF datasheet. Chained rather than promised,
# because "will be regenerated once X lands" has been the recurring gap.
set -uo pipefail
cd "$(dirname "$0")/.."
R=bench/results
echo "=== $(date -u +%H:%M:%S) waiting for waldorf scaling"
for _ in $(seq 1 240); do
  grep -qE "wrote bench/results/waldorf-campaign.json" "$R/waldorf-scale.log" 2>/dev/null && break
  grep -q "ABORT" "$R/waldorf-scale.log" 2>/dev/null && { echo "=== waldorf scaling ABORTED:"; grep ABORT "$R/waldorf-scale.log" | tail -2; break; }
  pgrep -f "campaign-waldorf.py" >/dev/null || { echo "=== runner gone"; break; }
  sleep 30
done

echo "=== $(date -u +%H:%M:%S) waldorf arms now recorded:"
python3 -I -c "
import json,os
p='bench/results/waldorf-campaign.json'
if os.path.exists(p):
    from collections import Counter
    r=json.load(open(p))
    print('   ',len(r),'arms:',dict(Counter((x['phase'],x['engine_arm']) for x in r)))
"

echo "=== $(date -u +%H:%M:%S) regenerating report + raw bundle"
bash bench/make-report.sh

echo "=== $(date -u +%H:%M:%S) regenerating the PDF datasheet"
python3 bench/make_engine_datasheet.py >/dev/null 2>&1
"/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" --headless --disable-gpu \
  --no-pdf-header-footer \
  --print-to-pdf="$HOME/Downloads/llm-d-sc-onnx-vs-candle-datasheet.pdf" \
  "file://$PWD/llm-d-sc-onnx-vs-candle-datasheet.html" 2>&1 | grep -o "bytes written.*"
pdfinfo "$HOME/Downloads/llm-d-sc-onnx-vs-candle-datasheet.pdf" 2>/dev/null | grep ^Pages
echo "WALDORF-CLOSE COMPLETE"
