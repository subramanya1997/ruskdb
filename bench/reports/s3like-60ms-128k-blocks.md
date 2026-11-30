# Benchmark: s3like-60ms-128k-blocks

- Target: in-process ruskdb, 60 ms simulated latency
- Machine: 12 cores (load generator and server share them)
- Ingest: 32 clients x 20000 docs per bulk, commit interval 1000 ms
- Cache: 2048 MiB in 128 KiB blocks
- Queries: 3 cold and 100 warm runs each; throughput with 12 clients for 5 s

## Ingest and index size

| Docs (total) | Step docs/s | Step MB/s | Bulk p50 ms | Bulk p99 ms | Splits before merge | Splits | Index MiB | Index / source | Merge s |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1000000 | 191371 | 29.38 | 2750.845 | 2936.291 | 2 | 2 | 145.75 | 0.95 | 0.29 |
| 5000000 | 210674 | 32.34 | 2796.91 | 3094.902 | 9 | 9 | 727.52 | 0.95 | 0.25 |

## Mixed-query throughput

| Docs | Clients | QPS | p50 ms | p95 ms | p99 ms |
|---:|---:|---:|---:|---:|---:|
| 1000000 | 12 | 2483 | 1.638 | 22.139 | 38.913 |
| 5000000 | 12 | 355 | 13.415 | 125.824 | 259.399 |

## Queries at 1000000 docs (2 splits)

| Query | Hits | Warm p50 ms | Warm p99 ms | Cold p50 ms | Cold max ms | Cold GETs | Cold KiB | Splits searched / pruned |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `term_rare` | 69 | 0.319 | 1.048 | 444.044 | 457.791 | 18.33 | 3018.5 | 2 / 0 |
| `term_mid` | 4813 | 0.327 | 0.671 | 474.121 | 540.861 | 18.33 | 3018.5 | 2 / 0 |
| `term_common` | 381683 | 1.557 | 1.9 | 502.787 | 603.831 | 18.33 | 3274.5 | 2 / 0 |
| `and_2` | 661 | 0.48 | 0.834 | 553.785 | 719.944 | 21.33 | 3530.5 | 2 / 0 |
| `or_3` | 33912 | 0.68 | 0.997 | 688.651 | 769.919 | 23.33 | 3786.5 | 2 / 0 |
| `phrase` | 40052 | 15.776 | 70.375 | 684.688 | 711.825 | 24.33 | 4938.5 | 2 / 0 |
| `recent_errors` | 654 | 0.5 | 0.842 | 531.37 | 610.87 | 15.33 | 2344.52 | 1 / 1 |
| `recent_search` | 54 | 0.319 | 0.655 | 593.984 | 693.012 | 16.33 | 3080.08 | 1 / 1 |
| `newest_10` | 1000000 | 2.982 | 3.248 | 332.784 | 338.07 | 16 | 3562.94 | 2 / 0 |
| `count_filter` | 249734 | 0.84 | 1.291 | 322.199 | 338.767 | 7 | 842.5 | 2 / 0 |
| `agg_terms_recent` | 10600 | 0.403 | 0.8 | 296.937 | 306.606 | 4 | 1064.52 | 1 / 1 |
| `agg_terms_all` | 1000000 | 0.853 | 0.999 | 251.514 | 316.317 | 6 | 1130.94 | 2 / 0 |
| `agg_stats_filtered` | 61952 | 0.388 | 0.705 | 504.811 | 596.41 | 10.33 | 8778.5 | 2 / 0 |

## Queries at 5000000 docs (9 splits)

| Query | Hits | Warm p50 ms | Warm p99 ms | Cold p50 ms | Cold max ms | Cold GETs | Cold KiB | Splits searched / pruned |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `term_rare` | 337 | 0.415 | 0.609 | 516.489 | 588.68 | 46.33 | 10415.69 | 9 / 0 |
| `term_mid` | 23758 | 0.485 | 2.325 | 483.512 | 521.04 | 46.33 | 9949.86 | 9 / 0 |
| `term_common` | 1909350 | 1.797 | 2.291 | 453.384 | 491.751 | 46 | 11951.69 | 9 / 0 |
| `and_2` | 3405 | 0.745 | 0.995 | 593.249 | 649.24 | 59.33 | 11741.86 | 9 / 0 |
| `or_3` | 168439 | 0.944 | 1.187 | 723.383 | 792.383 | 69.33 | 12893.86 | 9 / 0 |
| `phrase` | 201234 | 16.944 | 69.537 | 750.245 | 753.904 | 73.33 | 20655.69 | 9 / 0 |
| `recent_errors` | 1362 | 0.483 | 1.95 | 470.242 | 480.851 | 15.33 | 2325.31 | 1 / 8 |
| `recent_search` | 107 | 0.301 | 0.432 | 594.522 | 715.997 | 16.33 | 2389.83 | 1 / 8 |
| `newest_10` | 5000000 | 3.384 | 5.026 | 354.718 | 522.478 | 37.33 | 13071.62 | 9 / 0 |
| `count_filter` | 1247916 | 0.901 | 1.283 | 343.846 | 358.097 | 32 | 3805.86 | 9 / 0 |
| `agg_terms_recent` | 20072 | 0.277 | 0.427 | 292.505 | 352.673 | 4 | 533.31 | 1 / 8 |
| `agg_terms_all` | 5000000 | 1.033 | 1.475 | 228.164 | 272.266 | 27 | 5647.62 | 9 / 0 |
| `agg_stats_filtered` | 311965 | 0.836 | 1.179 | 518.762 | 532.579 | 45.33 | 43741.86 | 9 / 0 |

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
  "cache_hit_blocks": 652856,
  "cache_miss_blocks": 5514,
  "deletes": 0,
  "get_bytes": 738628348,
  "gets": 2983,
  "lists": 1,
  "put_bytes": 762875953,
  "puts": 19
}
```
