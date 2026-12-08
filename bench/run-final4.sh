#!/usr/bin/env bash
# XS-12, final experiment: is the "superlinear" replica scaling actually deep-queue
# degradation at the single-replica arm?
#
# Evidence pointing that way: per-pod throughput rises as in-flight work PER POD
# falls, and adding replicas is just a way of reducing in-flight per pod --
#   candle     r1 (256 in-flight/pod)  87.7   r2 (128/pod) 104.1 per pod
#   onnx fp32  r1 (256/pod)           152.5   r2 (128/pod) 205.0   r3 (85/pod) 209.8
#   onnx-int8  r1, 16 -> 256 conns:   FLAT 246-257  <-- and INT8 scaling is SUBlinear
# The effect tracks service time (candle 90ms, onnx 80ms suffer; int8 37ms does
# not), consistent with in-flight request state costing memory and cache that
# come out of the inference budget.
#
# The test: run the connection sweep on CANDLE at one replica. If throughput
# climbs as connections fall, the single-replica arm was degraded and the
# superlinearity is explained. If it is flat like INT8, the hypothesis is wrong.
set -uo pipefail
cd "$(dirname "$0")/.."
export KUBECONFIG=${KUBECONFIG:-/tmp/aro2.kubeconfig}
R=bench/results
echo "=== $(date -u +%H:%M:%S) waiting for CAMPAIGN COMPLETE"
for _ in $(seq 1 480); do
  grep -q "CAMPAIGN COMPLETE" "$R/run-final3.log" 2>/dev/null && break
  if ! pgrep -f "bash bench/run-final3.sh" >/dev/null; then
    echo "=== run-final3 gone; last lines:"; tail -5 "$R/run-final3.log" 2>/dev/null; break
  fi
  sleep 30
done

echo "=== $(date -u +%H:%M:%S) START conc-sweep on candle (XS-12)"
if SWEEP_OUT=bench/results/conc-sweep-candle.json \
   python3 -u bench/conc-sweep.py candle > "$R/conc-sweep-candle.log" 2>&1; then
  echo "=== $(date -u +%H:%M:%S) DONE  conc-sweep-candle"
  grep -E '^\{|^#' "$R/conc-sweep-candle.log" | tail -6
else
  echo "=== $(date -u +%H:%M:%S) FAIL  conc-sweep-candle"; tail -8 "$R/conc-sweep-candle.log"
fi

echo "=== $(date -u +%H:%M:%S) regenerating report and datasheet"
bash bench/make-report.sh
python3 bench/make_engine_datasheet.py >/dev/null 2>&1 && echo "engine datasheet regenerated"
echo "XS12 COMPLETE"
