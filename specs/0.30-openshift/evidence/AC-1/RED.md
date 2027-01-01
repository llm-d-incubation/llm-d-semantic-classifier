# AC-1 RED

- Tree: 27f58f6 plus the spec, matrix rows, fixture, tests and an empty `render`.
- `cargo test --locked --lib prometheus` -> 0 passed, 4 failed
- `cargo test --locked --test metrics` -> 3 passed, 1 failed (I-106)

```
u140: assertion `left == right` failed, left: ""
u141: no bucket with le=0.000008
u141: no bucket with le=16.777216
u142: assertion `left == right` failed, left: []
i106: content-type: text/plain; charset=utf-8
      # Placeholder format — Prometheus exposition format is next.
```

These are the expected failures: `render` returns nothing yet, and `/metrics`
still serves the placeholder without the Prometheus content type.
