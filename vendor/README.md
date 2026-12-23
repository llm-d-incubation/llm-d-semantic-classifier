# Temporary Candle compatibility patch

`candle-core/` is the complete crates.io `candle-core` 0.11.1 package, with one
upstream source fix applied. Its original manifest, sources, license and tests
are retained. The root Cargo manifest uses a `[patch.crates-io]` path override,
so Candle NN and Transformers resolve the same patched core.

## Provenance

- Published package: https://crates.io/crates/candle-core/0.11.1
- Package archive SHA256: `d11c8be87cfbaef9ebb62fb3f850d1fc8e00cc1d11d393fdbe55a4d5c2cdb325`
- Release source revision: `59f8e903ca80a32ea7f8514b39748fc979e69e82`
  (also recorded in the package's `.cargo_vcs_info.json`).
- Applied upstream commit:
  https://github.com/huggingface/candle/commit/198172a7484167be756866ccfb7c6da8a131940b
- Upstream PR: https://github.com/huggingface/candle/pull/4097

The only difference from the published package is in
`src/quantized/repack_x86.rs`: wrap `__cpuid_count` in `unsafe`, with the upstream
safety comment and `#[allow(unused_unsafe)]`. The intrinsic is unsafe before
Rust 1.94 and safe on newer compilers. This preserves the project's Rust 1.92
support without changing CPU feature detection or inference behavior.

## Validation

The unpatched release reproduces E0133 with the first command below. With the
override, it passes. This cross-check compiles Candle's Linux x86_64 code paths
on the development host; CI's Rust 1.92 job runs the full tests on Linux x86_64.

```sh
rustup target add --toolchain 1.92.0 x86_64-unknown-linux-gnu
cargo +1.92.0 check --locked -p candle-core --target x86_64-unknown-linux-gnu
cargo +1.92.0 test --locked --all-features
make verify
cargo deny check
```

## Removal

When a compatible published Candle release includes upstream commit
`198172a7484167be756866ccfb7c6da8a131940b`, update the Candle dependencies, remove
the root `[patch.crates-io]` entry and this directory, remove the early vendor
copy from `Containerfile`, and regenerate `Cargo.lock`. Run the Rust 1.92
Linux x86_64 CI gate, normal verification and dependency audit before merging.
No advisory exceptions or Git-source permissions are added for this patch.
