#!/usr/bin/env bash
# Build scorer-runner-rr: the IPP scorer with a round_robin gRPC balancer.
#
# Run inside the go builder pod, which holds the source at /build/ipp:
#   oc -n scbench cp bench/patches/apply-rr.sh go-build:/build/apply-rr.sh
#   oc -n scbench exec go-build -- bash /build/apply-rr.sh
#
# sed, not `patch` and not python: the golang image has no python3, and an
# anchored insertion that FAILS LOUDLY on a missing anchor is safer here than a
# fuzzy hunk that silently applies at an offset. Every step is verified.
set -euo pipefail
SRC=${SRC:-/build/ipp}
F="$SRC/pkg/scorer/client.go"
test -f "$F"

ANCHOR='grpc.WithTransportCredentials(insecure.NewCredentials()),'
n=$(grep -c "$ANCHOR" "$F" || true)
[ "$n" = "1" ] || { echo "FAIL: expected 1 anchor in $F, found $n -- upstream changed, re-derive the patch"; exit 1; }
if grep -q 'round_robin' "$F"; then
  echo "already patched"
else
  # The replacement is kept in a file so neither the shell nor sed has to see
  # the backticks and braces of the service-config literal.
  cat > /tmp/rr.sed <<'SEDSCRIPT'
s|grpc.WithTransportCredentials(insecure.NewCredentials()),|&\
\t\t\t// bench: spread RPCs across every address the resolver returns.\
\t\t\t// grpc's default pick_first pins this single multiplexed\
\t\t\t// connection to one classifier pod for its whole lifetime.\
\t\t\tgrpc.WithDefaultServiceConfig(\
\t\t\t\t`{"loadBalancingConfig":[{"round_robin":{}}]}`),|
SEDSCRIPT
  sed -i -f /tmp/rr.sed "$F"
  m=$(grep -c 'round_robin' "$F" || true)
  [ "$m" = "1" ] || { echo "FAIL: post-patch round_robin count is $m, expected 1"; exit 1; }
  echo "patched $F"
  sed -n '/grpc.NewClient(/,/^\t\t)/p' "$F"
fi

cd "$SRC"
go build -o /work/bin/scorer-runner-rr ./cmd/scorer-runner
chmod 0755 /work/bin/scorer-runner-rr
ls -la /work/bin/scorer-runner-rr
echo RR-BUILD-OK
