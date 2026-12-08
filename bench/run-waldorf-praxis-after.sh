#!/usr/bin/env bash
# Chain the Waldorf Praxis campaign after the remainder run (shared classifier),
# then regenerate everything. Safe to interrupt: the campaign writes
# incrementally.
set -uo pipefail
cd "$(dirname "$0")/.."
export KUBECONFIG=${KUBECONFIG:-$HOME/.kube/coreweave-waldorf.yaml}
R=bench/results
for _ in $(seq 1 300); do
  grep -q "WALDORF-REMAINDER COMPLETE" "$R/run-waldorf-remainder.log" 2>/dev/null && break
  pgrep -f "run-waldorf-remainder.sh" >/dev/null || break
  sleep 30
done
echo "=== $(date -u +%H:%M:%S) START waldorf praxis campaign"
python3 -u bench/campaign-gw-waldorf.py > "$R/waldorf-praxis.log" 2>&1 \
  && echo "=== DONE waldorf praxis" || { echo "=== incomplete"; tail -5 "$R/waldorf-praxis.log"; }
kubectl -n cnuland-dev scale deployment llm-d-sc-onnx --replicas=1 >/dev/null 2>&1
bash bench/make-report.sh
python3 bench/make_engine_datasheet.py >/dev/null 2>&1
"/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" --headless --disable-gpu \
  --no-pdf-header-footer --print-to-pdf="$HOME/Downloads/llm-d-sc-onnx-vs-candle-datasheet.pdf" \
  "file://$PWD/llm-d-sc-onnx-vs-candle-datasheet.html" 2>&1 | grep -o "bytes written.*"
echo "WALDORF-PRAXIS-CLOSE COMPLETE"
