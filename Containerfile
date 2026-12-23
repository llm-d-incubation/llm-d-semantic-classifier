# llm-d-sc Kubernetes service container: multi-stage build, no model baked in.
#
# The model is NOT in this image. It arrives via a ModelCar mount at /models
# (LLM_D_SC_MODEL_DIR), so the image is model-agnostic and a classifier revision
# change never requires rebuilding the service.
#
# The classifier DEFINITION (labels + anchors) IS compiled in: the three built-in
# taxonomies are small text files, and shipping them means an instance can always
# classify against a real taxonomy with no external file. A custom definition can
# still be supplied at runtime by pointing LLM_D_SC_CLASSIFIER at a path.

# The image is built WITH `redis-semantic` so the L2 semantic cache can be
# switched on at runtime via `LLM_D_SC_CACHE=redis-semantic` (default `exact`,
# i.e. off) without needing a different image. The crate's DEFAULT build stays
# dependency-light; this builder must satisfy the crate's Rust 1.92 MSRV.
FROM rust:1-bookworm AS builder
RUN apt-get update \
 && apt-get install -y --no-install-recommends protobuf-compiler build-essential \
 && rm -rf /var/lib/apt/lists/*

WORKDIR /src

# Layer 1: copy manifests so dependency compilation is cacheable.
COPY Cargo.toml Cargo.lock ./
# The Cargo override must be present even during the dependency-cache build.
COPY vendor/candle-core ./vendor/candle-core
RUN mkdir -p src/bin \
 && echo 'fn main() {}' > src/lib.rs \
 && echo 'fn main() {}' > src/bin/server.rs \
 && echo 'fn main() {}' > src/bin/classify.rs \
 && echo 'fn main() {}' > src/bin/gateway-probe.rs \
 && cargo build --release --features redis-semantic \
        --bin llm-d-sc-server \
        --bin llm-d-sc-classify \
        --bin llm-d-sc-gateway-probe \
 && rm -rf target/release/deps target/release/.fingerprint target/release/build

# Layer 2: copy source; only the final build is incremental.
COPY . .
RUN cargo build --release --features redis-semantic \
      --bin llm-d-sc-server \
      --bin llm-d-sc-classify \
      --bin llm-d-sc-gateway-probe

# Runtime base MUST match the builder's glibc. The previous pairing was
# `rust:1-slim` (current Debian, glibc 2.39+) against ubi9/ubi-minimal
# (glibc 2.34), which produces an image that builds and pushes cleanly and then
# dies instantly with:
#   /usr/local/bin/llm-d-sc: /lib64/libc.so.6: version `GLIBC_2.39' not found
# A successful build proves nothing about a dynamically linked binary, because
# the build never executes it. Both stages are pinned to bookworm so the glibc
# the binary is linked against is the glibc it runs on.
#
# FOLLOW-UP: a Red Hat project should ship a UBI runtime. That needs a UBI-based
# Rust builder (ubi9/rust-toolset) or a static musl build, and is tracked
# separately rather than blocking the topology evidence.
# ONNX Runtime, the default engine since ADR-0008 (INT8 by default, Candle as
# fallback). ort is `load-dynamic`, so the library is opened at runtime from
# ORT_DYLIB_PATH; without it every pod would silently serve on Candle. Pinned to
# 1.30.0, the exact library the v0.3 benchmark campaign measured (the x64 .so is
# byte-identical: sha256 245a6f8c...542e), and verified by tarball checksum.
FROM debian:bookworm-slim AS ort
ARG TARGETARCH
ARG ORT_VERSION=1.30.0
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl \
 && rm -rf /var/lib/apt/lists/*
RUN set -eu; \
    case "${TARGETARCH:-amd64}" in \
      amd64) arch=x64;     sum=a5ed5a3cac51fbb2e90da632ae43d19212faaa20e76484e62bcb7c23ddb3b3fd ;; \
      arm64) arch=aarch64; sum=e16a27a8ed330bbc698df7330b0cf56e722f354e3bcc92118682c74ef3c3e3da ;; \
      *) echo "unsupported TARGETARCH=${TARGETARCH}" >&2; exit 1 ;; \
    esac; \
    f="onnxruntime-linux-${arch}-${ORT_VERSION}.tgz"; \
    curl -sSfL -o "/tmp/$f" "https://github.com/microsoft/onnxruntime/releases/download/v${ORT_VERSION}/$f"; \
    echo "$sum  /tmp/$f" | sha256sum -c -; \
    mkdir -p /ort; \
    tar xzf "/tmp/$f" -C /tmp; \
    cp "/tmp/onnxruntime-linux-${arch}-${ORT_VERSION}/lib/libonnxruntime.so.${ORT_VERSION}" /ort/

FROM debian:bookworm-slim AS runtime
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/*
ENV LLM_D_SC_LISTEN=0.0.0.0:50051 \
    LLM_D_SC_MODEL_DIR=/models \
    LLM_D_SC_CLASSIFIER=complexity \
    ORT_DYLIB_PATH=/usr/local/lib/libonnxruntime.so.1.30.0

# ONNX Runtime for the default INT8 engine (ADR-0008). A ModelCar without an
# onnx/ export still serves on Candle, and LLM_D_SC_DISABLE_ONNX=1 forces Candle.
COPY --from=ort /ort/libonnxruntime.so.1.30.0 /usr/local/lib/libonnxruntime.so.1.30.0

# Service binary.
COPY --from=builder /src/target/release/llm-d-sc-server /usr/local/bin/llm-d-sc
# Demo CLI, and the dummy-gateway RTT probe used for the topology evidence
# (P-030..P-033): the probe must run INSIDE the cluster to measure the real
# same-Pod and ClusterIP network paths.
COPY --from=builder /src/target/release/llm-d-sc-classify /usr/local/bin/llm-d-sc-classify
COPY --from=builder /src/target/release/llm-d-sc-gateway-probe /usr/local/bin/llm-d-sc-gateway-probe

# Deterministic synthetic fixtures for the weight-free pipeline. These are NOT a
# model; the real model is mounted at /models.
COPY --from=builder /src/tests/fixtures/modelcar/tokenizer.json \
     /src/tests/fixtures/modelcar/tokenizer.json
COPY --from=builder /src/tests/fixtures/modelcar/synthetic-prototypes.json \
     /src/tests/fixtures/modelcar/synthetic-prototypes.json

USER 65534
EXPOSE 50051
ENTRYPOINT ["/usr/local/bin/llm-d-sc"]
