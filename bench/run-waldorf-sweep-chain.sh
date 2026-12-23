#!/usr/bin/env bash
# 1. driver-headroom sweep  -- is the Waldorf plateau the stack or my driver?
# 2. llm-d campaign         -- at a concurrency the sweep proved is adequate
# 3. praxis ladder re-run   -- the shipped ladder used 64 workers; its top rungs
#                              sit on the driver bound and cannot be reported
# 4. regenerate the bundle
#
# Ordered by value, so an interruption still leaves the most important answer on
# disk. Nothing overwrites the CONC=64 praxis data; it is kept as its own file.
set -uo pipefail
cd "$(dirname "$0")/.."
export KUBECONFIG=${KUBECONFIG:-$HOME/.kube/coreweave-waldorf.yaml}
R=bench/results
K="kubectl -n cnuland-dev"

echo "=== $(date +%H:%M:%S) waiting for the praxis chain"
for _ in $(seq 1 240); do
  pgrep -f "run-waldorf-praxis-after.sh" >/dev/null || break
  sleep 30
done
pgrep -f "campaign-gw-waldorf.py" >/dev/null && { echo "ABORT: praxis still running"; exit 1; }

echo "=== $(date +%H:%M:%S) STEP 1 driver-headroom sweep"
python3 -u bench/waldorf-conc-sweep.py > "$R/waldorf-conc-sweep.log" 2>&1
tail -25 "$R/waldorf-conc-sweep.log"

# Pick the concurrency for everything downstream: the highest level any stack
# was still gaining at, floored at 256 (what the direct campaign already used).
CONC=$(python3 - <<'PY'
import json
try:
    d = json.load(open("bench/results/waldorf-conc-sweep.json"))
except Exception:
    print(256); raise SystemExit
best = 256
for v in d.get("verdict", []):
    best = max(best, v["best_conc"] if not v["plateaued"] else v["best_conc"])
print(best)
PY
)
echo "=== downstream concurrency: $CONC"

echo "=== $(date +%H:%M:%S) STEP 2 llm-d stack"
$K apply -f bench/deploy/waldorf-llmd.yaml && \
$K rollout status deployment/ipp-onnx --timeout=300s && \
$K rollout status deployment/llmd-envoy-onnx --timeout=300s && sleep 10 || exit 1

# failure_mode_allow:true means a dead IPP yields zero errors and a stack that
# looks healthy while measuring only a static proxy. routed_large>0 is the only
# proof the classifier is actually in the path.
PRE=$($K exec onnx-driver -- /work/onnx-bin/llm-d-sc-load --mode http \
  --target llmd-envoy-onnx.cnuland-dev.svc.cluster.local:8080 \
  --path /v1/chat/completions --concurrency 8 --duration-secs 8 --warmup-secs 2 \
  --rate 20 --unique --corpus /work/corpus-bench.jsonl --label preflight 2>/dev/null | tail -1)
echo "$PRE"
if python3 -c "
import json,sys
d=json.loads(sys.argv[1]); c=d.get('completed') or 0
assert c and (d.get('errors') or 0) <= 0.01*c, 'errors or no completions'
assert (d.get('routed_large') or 0) > 0, 'routed_large==0: ext_proc failing open'
" "$PRE"; then
  echo "  pre-flight OK"
  BENCH_CONC=$CONC python3 -u bench/campaign-llmd-waldorf.py > "$R/waldorf-llmd.log" 2>&1 \
    && echo "=== DONE llmd" || { echo "=== llmd incomplete"; tail -5 "$R/waldorf-llmd.log"; }
else
  echo "ABORT llm-d: pre-flight failed"; $K logs deploy/ipp-onnx --tail=30
fi
$K scale deployment llm-d-sc-onnx --replicas=1 >/dev/null 2>&1

echo "=== $(date +%H:%M:%S) STEP 3 praxis ladder re-run at conc=$CONC"
BENCH_CONC=$CONC GW_OUT="$R/waldorf-praxis-c$CONC.json" \
  python3 -u bench/campaign-gw-waldorf.py > "$R/waldorf-praxis-c$CONC.log" 2>&1 \
  && echo "=== DONE praxis re-run" || { echo "=== praxis re-run incomplete"; tail -5 "$R/waldorf-praxis-c$CONC.log"; }
$K scale deployment llm-d-sc-onnx --replicas=1 >/dev/null 2>&1

echo "=== $(date +%H:%M:%S) STEP 4 regenerating"
bash bench/make-report.sh
python3 bench/make_engine_datasheet.py >/dev/null 2>&1
"/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" --headless --disable-gpu \
  --no-pdf-header-footer --print-to-pdf="$HOME/Downloads/llm-d-sc-onnx-vs-candle-datasheet.pdf" \
  "file://$PWD/llm-d-sc-onnx-vs-candle-datasheet.html" 2>&1 | grep -o "bytes written.*"
echo "WALDORF-SWEEP-CHAIN COMPLETE"
