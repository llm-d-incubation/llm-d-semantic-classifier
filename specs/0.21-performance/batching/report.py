#!/usr/bin/env python3
"""Summarize paired batching arms; raw request samples stay in the JSON."""
import json
import statistics
import sys

with open(sys.argv[1]) as handle:
    report = json.load(handle)
print(f"CPU: {report['cpu']} ({report['arch']}, {report['logical_cpus']} logical CPUs)")
print(f"Artifact digest: `{report['artifact_digest']}`")
print()
print("Each cell is the median of the per-repeat metric; these are not pooled percentiles.")
print()
print("| Workers | Input | Concurrency | Batch | req/s | p50 ms | p95 ms | p99 ms | Encoder forwards |")
print("|---:|---|---:|---:|---:|---:|---:|---:|---:|")
groups = {}
for row in report["rows"]:
    key = (row["workers"], row["mixed_lengths"], row["concurrency"], row["batch_size"])
    groups.setdefault(key, []).append(row)
for (workers, mixed, concurrency, batch), rows in sorted(groups.items()):
    median = lambda key: statistics.median(row[key] for row in rows)
    print(f"| {workers} | {'mixed' if mixed else 'short'} | {concurrency} | {batch} | "
          f"{median('requests_per_second'):.1f} | {median('p50_ms'):.2f} | "
          f"{median('p95_ms'):.2f} | {median('p99_ms'):.2f} | {median('encoder_forwards'):g} |")
