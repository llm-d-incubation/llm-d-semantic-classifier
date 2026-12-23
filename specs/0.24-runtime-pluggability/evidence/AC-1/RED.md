# AC-1 RED

- Tests: I-103 (`tests/embedded_build.sh`); I-104/I-105 in the same script.
- Command: `./tests/embedded_build.sh`
- Tree: `feat/embedded-runtime-core` at 9c6db7f (= origin/v0.3-staging) plus
  the uncommitted spec, test-plan, matrix rows, `examples/embedded.rs` and the
  script itself. No implementation change.
- Result: exit 1 at I-103.

```
[I-103] dependency graph with --no-default-features
[I-103] FAIL: server stack reachable without the 'server' feature:
    axum v0.8.9
    prost v0.14.4
    prost-build v0.14.4
    tokio v1.54.2
    tokio-stream v0.1.19
    tonic v0.14.6
    tonic-prost v0.14.6
    tonic-prost-build v0.14.6
```

Why this is the expected failure: `--no-default-features` still compiles the
gRPC/HTTP stack (tonic, prost, axum, tokio) and runs protobuf code generation
(`tonic-prost-build` -> `prost-build`, which needs `protoc`). This is exactly the
coupling AC-1 removes; nothing else in the graph is reported.
