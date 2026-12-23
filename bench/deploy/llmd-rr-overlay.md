# llm-d round_robin counterpart arm

Two changes to the `llmd` arm, applied together, to measure what the scorer's
default gRPC balancer costs at >1 replica:

1. **Binary**: `/work/bin/scorer-runner-rr`, built by
   `bench/patches/apply-rr.sh` (adds `round_robin` via
   `WithDefaultServiceConfig`).
2. **Endpoint**: the HEADLESS service, so the resolver returns every pod IP
   instead of the single ClusterIP VIP.

Both are required. `round_robin` over a ClusterIP still sees one address and
changes nothing — exactly the trap the Praxis arm fell into first.

No `dns:///` prefix, for two reasons. The scorer's own `Config.validate()`
rejects any endpoint containing `://` or `/` ("endpoint must be a host:port
authority, not a URL"), so the scheme form fails at startup. And it is
unnecessary: `grpc.NewClient` — unlike the deprecated `grpc.Dial` — defaults to
the `dns` resolver, confirmed in the vendored grpc v1.83.0 `clientconn.go`
("The default resolver is dns"), so a bare `host:port` against a headless
service already yields every pod IP.

Apply:

```sh
oc -n scbench apply -f bench/deploy/llmd-stack.yaml          # base
oc -n scbench patch cm ipp-config --type merge \
  -p "$(cat bench/deploy/llmd-rr-ipp-config.json)"
oc -n scbench patch deploy ipp --type json \
  -p '[{"op":"replace","path":"/spec/template/spec/containers/0/command",
        "value":["/work/bin/scorer-runner-rr"]}]'
oc -n scbench rollout status deploy/ipp --timeout=300s
python3 -u bench/campaign-llmd-rr.py
```

Revert by re-applying `llmd-stack.yaml` and restarting `deploy/ipp`.

Only the SCALING arms are re-run. At one replica there is nothing to balance,
so the knee ladder is identical by construction and re-running it would only
add noise to the comparison.
