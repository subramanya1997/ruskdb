# Benchmark: local-multi-segment

- Target: in-process ruskdb, 0 ms simulated latency
- Machine: 12 cores (load generator and server share them)
- Ingest: 32 clients x 20000 docs per bulk, commit interval 1000 ms
- Cache: 2048 MiB in 1024 KiB blocks
- Queries: 5 cold and 200 warm runs each; throughput with 12 clients for 5 s

## Ingest and index size

| Docs (total) | Step docs/s | Step MB/s | Bulk p50 ms | Bulk p99 ms | Splits before merge | Splits | Index MiB | Index / source | Merge s |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 5000000 | 394038 | 60.49 | 1542.778 | 1813.875 | 8 | 8 | 745.98 | 0.97 | 0 |

## Mixed-query throughput

| Docs | Clients | QPS | p50 ms | p95 ms | p99 ms |
|---:|---:|---:|---:|---:|---:|
| 5000000 | 12 | 581 | 12.863 | 68.548 | 116.43 |

## Queries at 5000000 docs (8 splits)

| Query | Hits | Warm p50 ms | Warm p99 ms | Cold p50 ms | Cold max ms | Cold GETs | Cold KiB | Splits searched / pruned |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `term_rare` | 340 | 0.701 | 0.904 | 5.47 | 5.889 | 162 | 160416.52 | 8 / 0 |
| `term_mid` | 23873 | 0.598 | 0.775 | 5.53 | 5.694 | 162 | 160416.52 | 8 / 0 |
| `term_common` | 1909063 | 1.937 | 2.516 | 6.761 | 6.924 | 162 | 161440.52 | 8 / 0 |
| `and_2` | 3402 | 1.294 | 1.617 | 7.014 | 7.752 | 206 | 205472.52 | 8 / 0 |
| `or_3` | 168826 | 1.863 | 2.232 | 8.325 | 8.66 | 230 | 230048.52 | 8 / 0 |
| `phrase` | 201496 | 16.711 | 18.464 | 22.489 | 22.92 | 218 | 225952.52 | 8 / 0 |
| `recent_errors` | 4616 | 0.661 | 0.762 | 3.664 | 4.179 | 29 | 28575.47 | 1 / 7 |
| `recent_search` | 332 | 0.445 | 0.529 | 3.659 | 4.159 | 30 | 30623.47 | 1 / 7 |
| `newest_10` | 5000000 | 3.128 | 3.569 | 5.487 | 5.945 | 77 | 71352.32 | 8 / 0 |
| `count_filter` | 1248313 | 0.898 | 1.177 | 4.096 | 4.192 | 104 | 94880.52 | 8 / 0 |
| `agg_terms_recent` | 69893 | 0.569 | 0.711 | 1.659 | 2.112 | 8 | 7244.23 | 1 / 7 |
| `agg_terms_all` | 5000000 | 0.961 | 1.318 | 3.407 | 3.523 | 80 | 74424.32 | 8 / 0 |
| `agg_stats_filtered` | 312363 | 0.488 | 0.711 | 5.399 | 5.692 | 163 | 158368.52 | 8 / 0 |

## Query definitions

- `term_rare`: one rare word, top 10
- `term_mid`: one mid-frequency word, top 10
- `term_common`: one very common word, top 10
- `and_2`: two words, both required, top 10
- `or_3`: three words, any, top 10
- `phrase`: two-word phrase, top 10
- `recent_errors`: errors in the newest 2% of time, newest first
- `recent_search`: word search within the newest 2% of time
- `newest_10`: the ten newest documents
- `count_filter`: count of documents with status 500 or 503
- `agg_terms_recent`: documents per service in the newest 2% of time
- `agg_terms_all`: documents per service over everything
- `agg_stats_filtered`: latency stats for one service

## Object-store requests over the whole run

```json
{
  "cache_hit_blocks": 1169488,
  "cache_miss_blocks": 8353,
  "deletes": 0,
  "get_bytes": 8625774915,
  "gets": 8568,
  "lists": 1,
  "put_bytes": 782222578,
  "puts": 17
}
```
