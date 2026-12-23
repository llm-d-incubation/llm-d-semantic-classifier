#!/usr/bin/env bash
# The two remaining Waldorf items, sequentially (they share the classifier),
# then regenerate everything.
#
# Both are SAFE TO INTERRUPT: each writes its JSON incrementally and
# waldorf-scale-highrate.py skips (engine, replicas) pairs that are already
# recorded. If the laptop sleeps mid-arm, re-running resumes from what landed.
set -uo pipefail
cd "$(dirname "$0")/.."
export KUBECONFIG=${KUBECONFIG:-$HOME/.kube/coreweave-waldorf.yaml}
R=bench/results

echo "=== $(date -u +%H:%M:%S) INT8 r2/r3 — the 2 missing saturating arms"
python3 -u bench/waldorf-scale-highrate.py onnx-int8 > "$R/waldorf-hr-int8.log" 2>&1 \
  && echo "=== DONE int8 arms" || { echo "=== int8 arms incomplete"; tail -4 "$R/waldorf-hr-int8.log"; }

echo "=== $(date -u +%H:%M:%S) vSR pinning test — does XS-16 reproduce on this hardware?"
python3 -u bench/waldorf-vsr-scaling.py > "$R/waldorf-vsr.log" 2>&1 \
  && echo "=== DONE vsr pinning" || { echo "=== vsr pinning incomplete"; tail -4 "$R/waldorf-vsr.log"; }

kubectl -n cnuland-dev scale deployment llm-d-sc-onnx --replicas=1 >/dev/null 2>&1
echo "=== $(date -u +%H:%M:%S) regenerating report, raw bundle and PDF"
bash bench/make-report.sh
python3 bench/make_engine_datasheet.py >/dev/null 2>&1
"/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" --headless --disable-gpu \
  --no-pdf-header-footer --print-to-pdf="$HOME/Downloads/llm-d-sc-onnx-vs-candle-datasheet.pdf" \
  "file://$PWD/llm-d-sc-onnx-vs-candle-datasheet.html" 2>&1 | grep -o "bytes written.*"
echo "WALDORF-REMAINDER COMPLETE"
