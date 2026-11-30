# Benchmark: docker-ruskdb

- Target: in-process ruskdb, 0 ms simulated latency
- Machine: 12 cores (load generator and server share them)
- Ingest: 32 clients x 20000 docs per bulk, commit interval 1000 ms
- Cache: 2048 MiB in 1024 KiB blocks
- Queries: 0 cold and 200 warm runs each; throughput with 12 clients for 5 s

## Ingest and index size

| Docs (total) | Step docs/s | Step MB/s | Bulk p50 ms | Bulk p99 ms | Splits before merge | Splits | Index MiB | Index / source | Merge s |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1000000 | 197458 | 30.31 | 2856.257 | 3250.238 | 3 | 3 | 146.57 | 0.95 | 0 |
| 5000000 | 230929 | 35.45 | 2380.097 | 3932.825 | 17 | 8 | 723.97 | 0.94 | 6.57 |
| 20000000 | 237248 | 36.42 | 2528.953 | 4150.92 | 28 | 4 | 2856.14 | 0.93 | 71.64 |

## Mixed-query throughput

| Docs | Clients | QPS | p50 ms | p95 ms | p99 ms |
|---:|---:|---:|---:|---:|---:|
| 1000000 | 12 | 2498 | 2.762 | 20.609 | 28.971 |
| 5000000 | 12 | 554 | 7.778 | 142.868 | 174.097 |
| 20000000 | 12 | 127 | 30.521 | 551.215 | 709.416 |

## Queries at 1000000 docs (3 splits)

| Query | Hits | Warm p50 ms | Warm p99 ms | Cold p50 ms | Cold max ms | Cold GETs | Cold KiB | Splits searched / pruned |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `term_rare` | 62 | 0.36 | 0.47 | - | - | - | - | 3 / 0 |
| `term_mid` | 4816 | 0.357 | 0.503 | - | - | - | - | 3 / 0 |
| `term_common` | 381980 | 1.236 | 1.382 | - | - | - | - | 3 / 0 |
| `and_2` | 681 | 0.467 | 0.797 | - | - | - | - | 3 / 0 |
| `or_3` | 34003 | 0.601 | 0.696 | - | - | - | - | 3 / 0 |
| `phrase` | 40061 | 10.248 | 11.424 | - | - | - | - | 3 / 0 |
| `recent_errors` | 703 | 0.602 | 0.859 | - | - | - | - | 1 / 2 |
| `recent_search` | 48 | 0.383 | 0.541 | - | - | - | - | 1 / 2 |
| `newest_10` | 1000000 | 2.202 | 2.441 | - | - | - | - | 3 / 0 |
| `count_filter` | 249394 | 0.625 | 0.741 | - | - | - | - | 3 / 0 |
| `agg_terms_recent` | 10693 | 0.429 | 0.54 | - | - | - | - | 1 / 2 |
| `agg_terms_all` | 1000000 | 0.658 | 0.781 | - | - | - | - | 3 / 0 |
| `agg_stats_filtered` | 62197 | 0.404 | 0.792 | - | - | - | - | 3 / 0 |

## Queries at 5000000 docs (8 splits)

| Query | Hits | Warm p50 ms | Warm p99 ms | Cold p50 ms | Cold max ms | Cold GETs | Cold KiB | Splits searched / pruned |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `term_rare` | 337 | 0.765 | 2.318 | - | - | - | - | 8 / 0 |
| `term_mid` | 23740 | 0.671 | 1.513 | - | - | - | - | 8 / 0 |
| `term_common` | 1909567 | 6.959 | 8.912 | - | - | - | - | 8 / 0 |
| `and_2` | 3439 | 1.859 | 3.642 | - | - | - | - | 8 / 0 |
| `or_3` | 168556 | 2.687 | 5.878 | - | - | - | - | 8 / 0 |
| `phrase` | 201224 | 77.059 | 103.248 | - | - | - | - | 8 / 0 |
| `recent_errors` | 1387 | 0.496 | 0.679 | - | - | - | - | 2 / 6 |
| `recent_search` | 85 | 0.377 | 0.516 | - | - | - | - | 2 / 6 |
| `newest_10` | 5000000 | 15.063 | 16.571 | - | - | - | - | 8 / 0 |
| `count_filter` | 1247491 | 3.743 | 5.351 | - | - | - | - | 8 / 0 |
| `agg_terms_recent` | 20520 | 0.367 | 0.441 | - | - | - | - | 2 / 6 |
| `agg_terms_all` | 5000000 | 4.015 | 4.669 | - | - | - | - | 8 / 0 |
| `agg_stats_filtered` | 312171 | 3.513 | 14.374 | - | - | - | - | 8 / 0 |

## Queries at 20000000 docs (4 splits)

| Query | Hits | Warm p50 ms | Warm p99 ms | Cold p50 ms | Cold max ms | Cold GETs | Cold KiB | Splits searched / pruned |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `term_rare` | 1354 | 1.033 | 9.125 | - | - | - | - | 4 / 0 |
| `term_mid` | 94271 | 1.379 | 7.168 | - | - | - | - | 4 / 0 |
| `term_common` | 7635017 | 27.111 | 51.415 | - | - | - | - | 4 / 0 |
| `and_2` | 13382 | 5.473 | 12.943 | - | - | - | - | 4 / 0 |
| `or_3` | 673230 | 7.264 | 46.036 | - | - | - | - | 4 / 0 |
| `phrase` | 805076 | 299.986 | 340.583 | - | - | - | - | 4 / 0 |
| `recent_errors` | 677 | 6.966 | 7.602 | - | - | - | - | 1 / 3 |
| `recent_search` | 64 | 6.569 | 6.977 | - | - | - | - | 1 / 3 |
| `newest_10` | 20000000 | 64.103 | 254.478 | - | - | - | - | 4 / 0 |
| `count_filter` | 4996064 | 13.483 | 19.839 | - | - | - | - | 4 / 0 |
| `agg_terms_recent` | 9989 | 6.382 | 8.074 | - | - | - | - | 1 / 3 |
| `agg_terms_all` | 20000000 | 14.381 | 21.166 | - | - | - | - | 4 / 0 |
| `agg_stats_filtered` | 1251737 | 36.339 | 47.217 | - | - | - | - | 4 / 0 |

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
  "cache_hit_blocks": 634186,
  "cache_miss_blocks": 663,
  "deletes": 0,
  "get_bytes": 5747333156,
  "gets": 648,
  "lists": 1,
  "put_bytes": 8050621982,
  "puts": 147
}
```
