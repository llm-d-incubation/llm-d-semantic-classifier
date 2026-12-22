#!/usr/bin/env bash
# 0.24 AC-1: the runtime core builds without the network server stack.
#   I-103  --no-default-features graph (normal + build) excludes the server stack
#   I-104  the embedder import set (examples/embedded.rs) compiles without it
#   I-105  the default feature set still builds every server binary
set -euo pipefail
cd "$(dirname "$0")/.."

FORBIDDEN='^(tonic|tonic-prost|tonic-prost-build|prost|prost-build|axum|tokio|tokio-stream) v'

echo "[I-103] dependency graph with --no-default-features"
graph=$(cargo tree --locked --no-default-features -e normal,build --prefix none --format '{p}' | sed 's/ (\*)$//' | sort -u)
leaked=$(grep -E "$FORBIDDEN" <<<"$graph" || true)
if [ -n "$leaked" ]; then
  echo "[I-103] FAIL: server stack reachable without the 'server' feature:"
  sed 's/^/    /' <<<"$leaked"
  exit 1
fi
echo "[I-103] PASS"

echo "[I-104] embedder import set compiles warning-free with --no-default-features"
RUSTFLAGS="${RUSTFLAGS:-} -D warnings" cargo check --locked --no-default-features --lib --example embedded
echo "[I-104] PASS"

echo "[I-105] default features build every server binary"
cargo check --locked --bins
echo "[I-105] PASS"
