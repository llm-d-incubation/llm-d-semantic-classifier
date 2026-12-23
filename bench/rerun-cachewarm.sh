#!/usr/bin/env bash
# Re-run the cache-warm control at ONE replica, verified.
#
# The first attempt ran at THREE replicas, so it was not comparable to the
# always-cold ladder it exists to contrast with. Cause: run-rest.sh resets the
# classifier to 1 replica in its run() helper, but the llmd-rr block does not
# use run() -- it calls campaign-llmd-rr.py directly, which scales 1->2->3 and
# leaves the deployment at 3, and the cache-warm block then ran as-is.
#
# Same lesson as XS-11 and the rr overlay: verify the state you are measuring in,
# do not assume the previous stage left it as you expect.
set -uo pipefail
cd "$(dirname "$0")/.."
export KUBECONFIG=${KUBECONFIG:-/tmp/aro2.kubeconfig}
R=bench/results
NS=scbench
die() { echo "ABORT: $*"; exit 1; }

echo "=== $(date -u +%H:%M:%S) pinning 1 replica for the cache-warm control"
oc -n $NS scale deployment llm-d-sc --replicas=1 >/dev/null || die "scale failed"
oc -n $NS rollout status deploy/llm-d-sc --timeout=600s || die "rollout did not complete"

# Verify, do not assume: exactly one Ready endpoint before any load.
for _ in $(seq 1 60); do
  N=$(oc -n $NS get endpoints llm-d-sc-headless \
        -o jsonpath='{range .subsets[*].addresses[*]}x{end}' | tr -cd x | wc -c | tr -d ' ')
  [ "$N" = "1" ] && break
  sleep 5
done
[ "$N" = "1" ] || die "expected 1 ready classifier endpoint, found $N"
echo "=== verified: 1 ready classifier endpoint"

# The cold ladder must exist to compare against, and must itself be 1 replica.
python3 -I - <<'PY' || exit 1
import json, sys
c = json.load(open("bench/results/campaign-vsr.json"))
# Only the LADDER arms must be single-replica. The file also holds the 2- and
# 3-replica scaling arms by design, and requiring every row to be 1-replica
# aborted a perfectly good comparison.
ladder = [r for r in c if (r.get("replicas") or 1) == 1]
uniq = {r.get("unique_texts") for r in ladder}
if len(ladder) < 4:
    sys.exit(f"ABORT: cold ladder has only {len(ladder)} single-replica arms")
if uniq != {True}:
    sys.exit(f"ABORT: cold ladder arms are not all always-cold: {uniq}")
print(f"=== cold ladder OK: {len(ladder)} single-replica always-cold arms "
      f"(of {len(c)} total; the rest are scaling arms)")
PY

echo "=== $(date -u +%H:%M:%S) START vsr-cachewarm (1 replica, verified)"
# Move the COLD file aside BEFORE the run. campaign-vsr.py always writes
# campaign-vsr.json, so doing this afterwards moves the WARM output and then
# restores it under the cold name -- which is exactly what happened: both files
# ended up holding warm data, and the cold ladder had to be rebuilt from
# vsr.log. The comment above this block previously SAID "FIRST" while the code
# did it last.
mv "$R/campaign-vsr.json" "$R/.vsr-cold.tmp"
if VSR_OUT=bench/results/campaign-vsr-cachewarm.json BENCH_UNIQUE=0 python3 -u bench/campaign-vsr.py > "$R/vsr-cachewarm.log" 2>&1; then
  # the warm run already overwrote it, so recover from the run's own output
  python3 -I - <<'PY'
import json
rows = [json.loads(l) for l in open("bench/results/vsr-cachewarm.log") if l.startswith("{")]
# Drop the discarded warmup arm: campaign-vsr.py prints it but never records it,
# so it appears as a duplicate of the lowest rate.
seen, keep = set(), []
for r in reversed(rows):
    k = (r.get("replicas"), r.get("offered_rate"))
    if k in seen:
        continue
    seen.add(k); keep.append(r)
keep.reverse()
json.dump(keep, open("bench/results/campaign-vsr-cachewarm.json", "w"), indent=2)
print(f"wrote campaign-vsr-cachewarm.json ({len(keep)} arms)")
PY
  mv "$R/.vsr-cold.tmp" "$R/campaign-vsr.json"
  echo "=== $(date -u +%H:%M:%S) DONE  vsr-cachewarm"
else
  echo "=== $(date -u +%H:%M:%S) FAIL  vsr-cachewarm"; tail -8 "$R/vsr-cachewarm.log"
fi
echo "CACHEWARM-RERUN COMPLETE"
