# -------------------------------------------------------------------
# Configuration
# -------------------------------------------------------------------

V ?=

ifneq ($(V),)
  _NOCAPTURE := -- --nocapture
endif

.PHONY: all build release check clean \
	test test-unit \
	verify lint fmt doc audit metadata-check \
	playground \
	help

# -------------------------------------------------------------------
# All
# -------------------------------------------------------------------

all: build fmt lint test audit

# -------------------------------------------------------------------
# Build
# -------------------------------------------------------------------

build:
	cargo build --workspace --locked

release:
	cargo build --workspace --release

check:
	cargo check --workspace

clean:
	cargo clean

# -------------------------------------------------------------------
# Test
# -------------------------------------------------------------------

test: test-unit test-fetch-model test-placement-guard test-embedded-build

test-unit:
	cargo test --workspace --all-features --locked $(_NOCAPTURE)

# Issue #5: a present artifact must match its recorded source. Shell rather than
# a Rust test because what is under test IS hack/fetch-model, a shell script.
# Arrived as ./hack/verify in PR #34; that script no longer exists, so the step
# lives here instead of being dropped with it.
# 0.24 AC-1: the runtime core builds without the server stack (I-103..I-105).
test-embedded-build:
	./tests/embedded_build.sh

test-fetch-model:
	./tests/fetch_model.sh

# Offline check of the placement arm's guard: only a genuine same-node or
# cross-node relationship may label a result. Same migration as above -- it
# arrived in PR #33 attached to ./hack/verify, which no longer exists.
test-placement-guard:
	python3 -m unittest discover -s bench -p 'test_*.py'

# -------------------------------------------------------------------
# Quality
# -------------------------------------------------------------------

# The local gate: fmt, lint, build, tests. Must be GREEN before review.
verify: metadata-check lint build test

lint:
	cargo fmt --all -- --check
	cargo clippy --workspace --all-targets --all-features -- -D warnings

fmt:
	cargo fmt --all

doc:
	RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --document-private-items

audit:
	cargo deny check

metadata-check:
	./tests/fetch_model_metadata.sh

# -------------------------------------------------------------------
# Convenience
# -------------------------------------------------------------------

# Interactive semantic-cache playground (Redis Stack + web UI on :8080).
playground:
	./hack/playground

# -------------------------------------------------------------------
# Help
# -------------------------------------------------------------------

help:
	@echo "Variables:"
	@echo "  V=1   show test output (--nocapture)"
	@echo ""
	@echo "Top-level:"
	@echo "  all       build + fmt + lint + test + audit"
	@echo ""
	@echo "Build:"
	@echo "  build     cargo build --workspace --locked"
	@echo "  release   cargo build --workspace --release"
	@echo "  check     cargo check --workspace"
	@echo "  clean     cargo clean"
	@echo ""
	@echo "Test:"
	@echo "  test      run all tests"
	@echo ""
	@echo "Quality:"
	@echo "  verify    the local gate: metadata + fmt + clippy + build + tests"
	@echo "  lint      rustfmt check + clippy -D warnings"
	@echo "  fmt       format with rustfmt"
	@echo "  doc       build docs with warnings denied"
	@echo "  audit     cargo deny check"
	@echo ""
	@echo "Convenience:"
	@echo "  playground  launch the interactive playground"
