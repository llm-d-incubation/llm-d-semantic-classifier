#!/usr/bin/env bash
# Close the two remaining evidence gaps, sequentially (both drive the same
# classifier, so they cannot overlap), then regenerate everything.
#   1. Praxis scaling with per-pod deltas -- its 18 arms all have per_pod=None,
#      so its balancing was never recorded, only checked by hand.
#   2. llm-d round_robin at a SATURATING rate (900 rps, scorer budget raised to
#      5000ms) -- the 400 rps arm proved balance but was offered-limited.
set -uo pipefail
cd "$(dirname "$0")/.."
export KUBECONFIG=${KUBECONFIG:-/tmp/aro2.kubeconfig}
bash bench/rerun-praxis-scaling.sh
bash bench/rerun-llmd-rr-saturated.sh
echo "=== $(date -u +%H:%M:%S) regenerating report, raw bundle and PDF"
bash bench/make-report.sh
python3 bench/make_engine_datasheet.py >/dev/null 2>&1 \
  && "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" --headless --disable-gpu \
       --no-pdf-header-footer \
       --print-to-pdf="$HOME/Downloads/llm-d-sc-onnx-vs-candle-datasheet.pdf" \
       "file://$PWD/llm-d-sc-onnx-vs-candle-datasheet.html" 2>&1 | grep -o "bytes written.*"
oc -n scbench scale deployment llm-d-sc --replicas=1 >/dev/null 2>&1
echo "GAPS CLOSED"
