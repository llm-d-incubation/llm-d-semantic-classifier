#!/usr/bin/env bash
# Build the frozen benchmark corpus: a DETERMINISTIC shuffle of /work/corpus.jsonl.
#
# Why this exists: /work/corpus.jsonl is length-stratified by position. Measured
# over 3000-row windows, mean text length is 539 chars at offset 0, 1353 at 50k,
# 1628 at 120k, 1718 at 190k; the median runs 77 -> 400 -> 506 -> 582. Since
# classification cost tracks token count up to the model's sequence cap, WHERE a
# campaign reads the corpus is most of its workload definition. Arms that read
# different slices are not comparable, and campaign.py was drawing a per-arm
# offset from `hash(label) % 190000` -- a different workload at every rung of
# the rate ladder, and not reproducible across runs either, because Python
# randomises string hashes per process.
#
# The shuffle is seeded so the file is byte-reproducible. `shuf` takes its
# randomness from --random-source, and an AES-CTR keystream over /dev/zero with
# a fixed passphrase is a deterministic, high-quality byte source. (/dev/zero
# alone is deterministic but a degenerate shuffle.)
#
# Run from a pod that mounts the bench RWX PVC, e.g.:
#   oc -n scbench exec sc-build -- bash /work/make-bench-corpus.sh
set -euo pipefail

SRC=${SRC:-/work/corpus.jsonl}
DST=${DST:-/work/corpus-bench.jsonl}
SEED=${SEED:-llm-d-sc-v0.2-bench}

test -s "$SRC"
echo "source: $SRC ($(wc -l < "$SRC") rows)"

shuf --random-source=<(openssl enc -aes-256-ctr -pass "pass:${SEED}" -nosalt </dev/zero 2>/dev/null) \
     "$SRC" > "${DST}.tmp"
mv "${DST}.tmp" "$DST"

echo "wrote: $DST ($(wc -l < "$DST") rows)"
echo "sha256: $(sha256sum "$DST" | cut -d' ' -f1)"

# Prove the stratification is gone: mean/median length must be flat across
# offsets. If it is not, the shuffle did not happen and every downstream number
# is suspect, so this check is part of the build rather than a separate step.
echo "length distribution by offset (must be flat):"
# `head` closing the pipe early makes `tail` die of SIGPIPE, which `pipefail`
# turns into exit 141 and `set -e` turns into an abort halfway through the
# check. The check is a report, not a gate on the write that already happened,
# so pipefail is relaxed for it.
set +o pipefail
for off in 0 50000 120000 190000; do
  # Each record carries its own "bytes" field, so the check reads that rather
  # than trying to recover the length of an escaped JSON string with sed.
  # Sorted by sort(1) and indexed by awk: an earlier version used awk's
  # asort(), a gawk extension that Debian's mawk does not have, so the check
  # failed open and validated nothing.
  tail -n +$((off + 1)) "$DST" | head -3000 \
    | grep -o '"bytes": *[0-9]*' | grep -o '[0-9]*$' \
    | sort -n \
    | awk -v off="$off" '{ L[NR] = $1; s += $1 }
        END { if (NR == 0) { printf "  offset %s: NO ROWS PARSED\n", off; exit 1 }
              printf "  offset %-7s n=%d mean=%8.1f p50=%6d p90=%6d\n", off, NR, s/NR, L[int(NR/2)], L[int(NR*0.9)] }'
done

# Verified 2026-10-13 against corpus-bench.jsonl
# sha256 5e3d343763c3836512a73a373cd4cb1b5a6eba2f86a75cc1e561e954b13f80c4:
#   offset 0       n=3000 mean=  1480.5 p50=447 p90=4566 p99=14223
#   offset 50000   n=3000 mean=  1381.6 p50=452 p90=4529 p99=12906
#   offset 120000  n=3000 mean=  1409.7 p50=426 p90=4377 p99=14566
#   offset 190000  n=3000 mean=  1467.7 p50=467 p90=4694 p99=14079
#   offset 197000  n=3000 mean=  1460.8 p50=458 p90=4631 p99=14100
# Compare the same windows on the UNSHUFFLED corpus.jsonl, which is what this
# script exists to replace:
#   offset 0       mean=   539.5 p50= 77 p90= 847
#   offset 50000   mean=  1352.6 p50=400 p90=4135
#   offset 120000  mean=  1628.2 p50=506 p90=5216
#   offset 190000  mean=  1717.5 p50=582 p90=5568
