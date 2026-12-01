# Benchmark: v3-local-exact

- Target: in-process ruskdb, 0 ms simulated latency
- Machine: 12 cores (load generator and server share them)
- Ingest: 32 clients x 20000 docs per bulk, commit interval 1000 ms
- Cache: 2048 MiB in 1024 KiB blocks; local split copies up to 16384 MiB
- Hit counts: exact
- Queries: 5 cold and 200 warm runs each; throughput with 12 clients for 5 s

## Ingest and index size

| Docs (total) | Step docs/s | Step MB/s | Bulk p50 ms | Bulk p99 ms | Splits before merge | Splits | Index MiB | Index / source | Merge s |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 5000000 | 285848 | 43.88 | 2164.875 | 2356.801 | 8 | 8 | 726.55 | 0.95 | 0 |
| 20000000 | 225228 | 34.57 | 2366.966 | 8617.766 | 15 | 6 | 2889.35 | 0.94 | 2.09 |

## Mixed-query throughput

| Docs | Clients | QPS | p50 ms | p95 ms | p99 ms |
|---:|---:|---:|---:|---:|---:|
| 5000000 | 12 | 1302 | 2.828 | 39.912 | 88.346 |
| 20000000 | 12 | 326 | 15.617 | 145.638 | 216.706 |

## Queries at 5000000 docs (8 splits)

| Query | Hits | Warm p50 ms | Warm p99 ms | Cold p50 ms | Cold max ms | Cold GETs | Cold KiB | Splits searched / pruned |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `term_rare` | 341 | 0.218 | 0.274 | 1.923 | 4.855 | 42 | 35865.31 | 8 / 0 |
| `term_mid` | 23860 | 0.18 | 0.238 | 2.001 | 3.19 | 42 | 34841.31 | 8 / 0 |
| `term_common` | 1908995 | 0.211 | 0.328 | 1.636 | 3.32 | 41 | 33817.31 | 8 / 0 |
| `and_2` | 3412 | 0.316 | 0.5 | 2.598 | 8.681 | 50 | 44057.31 | 8 / 0 |
| `or_3` | 168903 | 0.455 | 1.257 | 3.036 | 4.335 | 58 | 51225.31 | 8 / 0 |
| `phrase` | 201407 | 10.856 | 14.592 | 12.952 | 17.5 | 64.6 | 58393.31 | 8 / 0 |
| `recent_errors` | 4672 | 0.437 | 0.538 | 1.466 | 1.724 | 13 | 13066.16 | 1 / 7 |
| `recent_search` | 330 | 0.192 | 0.249 | 1.017 | 1.266 | 12 | 11018.16 | 1 / 7 |
| `newest_10` | 5000000 | 1.509 | 1.824 | 2.023 | 2.27 | 9 | 8247.23 | 1 / 7 |
| `count_filter` | 1248446 | 0.175 | 0.281 | 1.835 | 2.879 | 32 | 32793.31 | 8 / 0 |
| `agg_terms_recent` | 70218 | 0.335 | 0.434 | 0.682 | 1.005 | 3 | 2103.23 | 1 / 7 |
| `agg_terms_all` | 5000000 | 0.096 | 0.153 | 0.504 | 0.698 | 16 | 8217.31 | 8 / 0 |
| `agg_stats_filtered` | 312350 | 0.253 | 0.467 | 4.08 | 6.809 | 48 | 72729.31 | 8 / 0 |

## Queries at 20000000 docs (6 splits)

| Query | Hits | Warm p50 ms | Warm p99 ms | Cold p50 ms | Cold max ms | Cold GETs | Cold KiB | Splits searched / pruned |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `term_rare` | 1359 | 0.325 | 1.031 | 10.118 | 31.054 | 71 | 82492.44 | 6 / 0 |
| `term_mid` | 94663 | 0.34 | 0.469 | 4.368 | 13.437 | 73 | 82695.15 | 6 / 0 |
| `term_common` | 7636944 | 0.424 | 0.576 | 4.751 | 14.645 | 73 | 92732.44 | 6 / 0 |
| `and_2` | 13492 | 0.838 | 3.67 | 5.972 | 15.624 | 93 | 105131.08 | 6 / 0 |
| `or_3` | 674050 | 1.125 | 1.436 | 7.553 | 13.564 | 112.4 | 124064.75 | 6 / 0 |
| `phrase` | 804907 | 43.168 | 51.348 | 52.173 | 53.313 | 124.8 | 162569.24 | 6 / 0 |
| `recent_errors` | 654 | 0.264 | 0.355 | 0.925 | 1.413 | 9 | 9014.69 | 1 / 5 |
| `recent_search` | 41 | 0.191 | 0.3 | 0.98 | 1.198 | 10 | 9014.69 | 1 / 5 |
| `newest_10` | 20000000 | 0.589 | 0.718 | 1.033 | 1.315 | 8 | 7187.35 | 1 / 5 |
| `count_filter` | 4994987 | 0.288 | 0.408 | 4.067 | 15.424 | 63.4 | 78599.15 | 6 / 0 |
| `agg_terms_recent` | 9979 | 0.198 | 0.267 | 0.384 | 0.614 | 2 | 1043.35 | 1 / 5 |
| `agg_terms_all` | 20000000 | 0.505 | 0.765 | 1.26 | 1.616 | 25 | 18183.15 | 6 / 0 |
| `agg_stats_filtered` | 1250304 | 1.041 | 1.577 | 10.327 | 53.49 | 101 | 255751.15 | 6 / 0 |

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
  "cache_hit_blocks": 8082,
  "cache_miss_blocks": 7963,
  "deletes": 0,
  "get_bytes": 7346448423,
  "gets": 6081,
  "lists": 27,
  "put_bytes": 7682234966,
  "puts": 77
}
```
