# AC-1 GREEN

- `make verify` -> exit 0; 229 passed, 0 failed, 43 ignored

```
u140_page_matches_the_published_contract ... ok
u141_sample_on_a_bound_counts_in_the_next_bucket ... ok
u141_sample_above_the_last_bound_is_only_in_inf ... ok
u142_empty_registry_exports_every_series_as_zero ... ok
i106_served_request_is_visible_in_an_http_scrape ... ok
```

A local Prometheus 3.5 server scraped `HttpServer` and ran `histogram_quantile` on the result.

Not run: the ignored model tests, and a scrape in a cluster (S-060). `test-status.json`
stays pending because `hack/test-report` also needs the model downloads.
