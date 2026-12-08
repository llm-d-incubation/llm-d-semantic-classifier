#!/usr/bin/env bash
# Waldorf llm-d arm: deploy the Envoy ext_proc + IPP stack against the ONNX
# classifier, prove the semantic path is actually live, run the campaign,
# then regenerate the bundle.
#
# Chains behind the Praxis campaign on purpose. ipp-onnx and llmd-envoy-onnx
# request 8 CPU each; scheduling them mid-ladder could land them on the
# classifier's node and quietly change what the Praxis arms were measuring.
set -uo pipefail
cd "$(dirname "$0")/.."
export KUBECONFIG=${KUBECONFIG:-$HOME/.kube/coreweave-waldorf.yaml}
R=bench/results
K="kubectl -n cnuland-dev"

echo "=== $(date +%H:%M:%S) waiting for the praxis chain to finish"
for _ in $(seq 1 240); do
  pgrep -f "run-waldorf-praxis-after.sh" >/dev/null || break
  sleep 30
done
pgrep -f "campaign-gw-waldorf.py" >/dev/null && { echo "ABORT: praxis campaign still running"; exit 1; }

echo "=== $(date +%H:%M:%S) deploying llm-d stack"
$K apply -f bench/deploy/waldorf-llmd.yaml || exit 1
$K rollout status deployment/ipp-onnx --timeout=300s || exit 1
$K rollout status deployment/llmd-envoy-onnx --timeout=300s || exit 1
sleep 10

# Pre-flight. failure_mode_allow:true means a dead or misconfigured IPP does not
# produce errors -- Envoy drops the ext_proc filter and every request takes the
# default route. The stack then looks perfectly healthy while measuring nothing
# but a static proxy. The only honest check is that traffic actually reached the
# large tier, which can only happen if the classifier scored it.
echo "=== $(date +%H:%M:%S) pre-flight: is the semantic path live?"
PRE=$($K exec onnx-driver -- /work/onnx-bin/llm-d-sc-load --mode http \
  --target llmd-envoy-onnx.cnuland-dev.svc.cluster.local:8080 \
  --path /v1/chat/completions --concurrency 8 --duration-secs 8 --warmup-secs 2 \
  --rate 20 --unique --corpus /work/corpus-bench.jsonl --label preflight \
  2>/dev/null | tail -1)
echo "$PRE"
python3 - "$PRE" <<'PY' || { echo "ABORT: pre-flight failed"; $K logs deploy/ipp-onnx --tail=30; $K logs deploy/llmd-envoy-onnx --tail=20; exit 1; }
import json, sys
try:
    d = json.loads(sys.argv[1])
except Exception:
    sys.exit("pre-flight produced no JSON")
c, e = d.get("completed") or 0, d.get("errors") or 0
sm, lg = d.get("routed_small") or 0, d.get("routed_large") or 0
print(f"  completed={c} errors={e} small={sm} large={lg}")
if c == 0:               sys.exit("no completions")
if e > 0.01 * c:         sys.exit(f"{e} errors")
if lg == 0:              sys.exit("routed_large==0: ext_proc is failing open, the classifier is NOT in the path")
print("  pre-flight OK: semantic path is live")
PY

echo "=== $(date +%H:%M:%S) START waldorf llmd campaign"
python3 -u bench/campaign-llmd-waldorf.py > "$R/waldorf-llmd.log" 2>&1 \
  && echo "=== $(date +%H:%M:%S) DONE waldorf llmd" \
  || { echo "=== incomplete"; tail -5 "$R/waldorf-llmd.log"; }
$K scale deployment llm-d-sc-onnx --replicas=1 >/dev/null 2>&1

echo "=== $(date +%H:%M:%S) regenerating report, raw bundle and PDF"
bash bench/make-report.sh
python3 bench/make_engine_datasheet.py >/dev/null 2>&1
"/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" --headless --disable-gpu \
  --no-pdf-header-footer --print-to-pdf="$HOME/Downloads/llm-d-sc-onnx-vs-candle-datasheet.pdf" \
  "file://$PWD/llm-d-sc-onnx-vs-candle-datasheet.html" 2>&1 | grep -o "bytes written.*"
echo "WALDORF-LLMD COMPLETE"
