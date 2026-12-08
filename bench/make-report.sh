#!/usr/bin/env bash
# Assemble the shareable deliverable from the campaign results.
#
# Three inputs, in this order, because that is the order a reader needs them:
#   METHOD.md        how it was measured, and the five things that were wrong first
#   (generated)      the ladders, scaling tables, decision cost, engine comparison
#   FINDINGS-v02.md  the findings register with stable IDs
#
# METHOD comes FIRST deliberately. Three of its preconditions changed results by
# more than the effects the campaign set out to measure, so a reader who starts
# at the tables will mis-read them.
set -euo pipefail
cd "$(dirname "$0")/.."
R=bench/results
OUT=$R/REPORT-v02.md

# Drop a leading H1 so the assembled document has exactly one.
strip_h1() { awk 'NR==1 && /^# /{next} {print}' "$1"; }

test -s "$R/METHOD.md"
test -s "$R/FINDINGS-v02.md"

# The generated middle section. stderr carries the "wrote ..." lines for the raw
# CSVs; keep it on the terminal rather than in the document.
python3 bench/report-all.py > "$R/.tables.md"

{
  echo "# llm-d-sc v0.2 — cross-stack benchmark report"
  echo
  echo "Generated $(date -u '+%Y-%m-%d %H:%M UTC') from \`$R/*.json\`."
  echo "Raw data: \`$R/raw/\` (see its README). Regenerate with \`bench/make-report.sh\`."
  echo
  echo "---"
  echo
  # awk, not sed: BSD sed (macOS) rejects the `1{/^# /d}` block form that GNU
  # sed accepts, and this script runs in both places.
  strip_h1 "$R/METHOD.md"
  echo
  echo "---"
  echo
  echo "# Results"
  echo
  strip_h1 "$R/.tables.md"
  echo
  echo "---"
  echo
  echo "# Findings register"
  echo
  strip_h1 "$R/FINDINGS-v02.md"
} > "$OUT"
rm -f "$R/.tables.md"

echo "wrote $OUT ($(grep -c '' "$OUT") lines)"
echo "raw data:"
ls -la "$R/raw/" | tail -n +4 | awk '{printf "  %8s  %s\n", $5, $9}'
