# Benchmark: docker-ruskdb-v2

- Target: in-process ruskdb, 0 ms simulated latency
- Machine: 12 cores (load generator and server share them)
- Ingest: 32 clients x 20000 docs per bulk, commit interval 1000 ms
- Cache: 2048 MiB in 1024 KiB blocks
- Queries: 0 cold and 200 warm runs each; throughput with 12 clients for 5 s

## Ingest and index size

| Docs (total) | Step docs/s | Step MB/s | Bulk p50 ms | Bulk p99 ms | Splits before merge | Splits | Index MiB | Index / source | Merge s |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1000000 | 143558 | 22.04 | 3714.354 | 5955.25 | 5 | 5 | 147.69 | 0.96 | 0 |
| 5000000 | 206305 | 31.67 | 2568.361 | 3960.616 | 20 | 11 | 729.84 | 0.95 | 0.82 |
| 20000000 | 171392 | 26.31 | 3443.795 | 8761.123 | 46 | 13 | 2893.61 | 0.94 | 19.97 |

## Mixed-query throughput

| Docs | Clients | QPS | p50 ms | p95 ms | p99 ms |
|---:|---:|---:|---:|---:|---:|
| 1000000 | 12 | 2621 | 2.53 | 18.081 | 27.485 |
| 5000000 | 12 | 670 | 5.405 | 113.87 | 178.073 |
| 20000000 | 12 | 194 | 22.75 | 223.651 | 322.87 |

## Queries at 1000000 docs (5 splits)

| Query | Hits | Warm p50 ms | Warm p99 ms | Cold p50 ms | Cold max ms | Cold GETs | Cold KiB | Splits searched / pruned |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `term_rare` | 63 | 0.439 | 0.621 | - | - | - | - | 5 / 0 |
| `term_mid` | 4820 | 0.403 | 0.709 | - | - | - | - | 5 / 0 |
| `term_common` | 381557 | 0.465 | 0.844 | - | - | - | - | 5 / 0 |
| `and_2` | 670 | 0.501 | 0.691 | - | - | - | - | 5 / 0 |
| `or_3` | 33904 | 0.637 | 0.883 | - | - | - | - | 5 / 0 |
| `phrase` | 40142 | 7.732 | 8.995 | - | - | - | - | 5 / 0 |
| `recent_errors` | 804 | 0.616 | 0.816 | - | - | - | - | 2 / 3 |
| `recent_search` | 57 | 0.381 | 0.51 | - | - | - | - | 2 / 3 |
| `newest_10` | 1000000 | 1.349 | 1.76 | - | - | - | - | 1 / 4 |
| `count_filter` | 249375 | 0.228 | 0.33 | - | - | - | - | 5 / 0 |
| `agg_terms_recent` | 12029 | 0.404 | 0.496 | - | - | - | - | 2 / 3 |
| `agg_terms_all` | 1000000 | 0.204 | 0.31 | - | - | - | - | 5 / 0 |
| `agg_stats_filtered` | 62099 | 0.373 | 0.672 | - | - | - | - | 5 / 0 |

## Queries at 5000000 docs (11 splits)

| Query | Hits | Warm p50 ms | Warm p99 ms | Cold p50 ms | Cold max ms | Cold GETs | Cold KiB | Splits searched / pruned |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `term_rare` | 335 | 0.947 | 1.768 | - | - | - | - | 11 / 0 |
| `term_mid` | 23772 | 0.91 | 1.671 | - | - | - | - | 11 / 0 |
| `term_common` | 1909158 | 0.971 | 1.15 | - | - | - | - | 11 / 0 |
| `and_2` | 3442 | 1.347 | 2.221 | - | - | - | - | 11 / 0 |
| `or_3` | 168437 | 1.676 | 2.269 | - | - | - | - | 11 / 0 |
| `phrase` | 201370 | 33.194 | 40.421 | - | - | - | - | 11 / 0 |
| `recent_errors` | 1538 | 0.673 | 1.329 | - | - | - | - | 3 / 8 |
| `recent_search` | 106 | 0.44 | 0.668 | - | - | - | - | 3 / 8 |
| `newest_10` | 5000000 | 1.419 | 1.689 | - | - | - | - | 1 / 10 |
| `count_filter` | 1247632 | 0.401 | 0.816 | - | - | - | - | 11 / 0 |
| `agg_terms_recent` | 23247 | 0.432 | 0.802 | - | - | - | - | 3 / 8 |
| `agg_terms_all` | 5000000 | 0.386 | 0.594 | - | - | - | - | 11 / 0 |
| `agg_stats_filtered` | 312191 | 1.429 | 4.055 | - | - | - | - | 11 / 0 |

## Queries at 20000000 docs (13 splits)

| Query | Hits | Warm p50 ms | Warm p99 ms | Cold p50 ms | Cold max ms | Cold GETs | Cold KiB | Splits searched / pruned |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `term_rare` | 1349 | 2.111 | 6.866 | - | - | - | - | 13 / 0 |
| `term_mid` | 94276 | 1.971 | 3.99 | - | - | - | - | 13 / 0 |
| `term_common` | 7634555 | 2.544 | 6.869 | - | - | - | - | 13 / 0 |
| `and_2` | 13392 | 2.915 | 6.63 | - | - | - | - | 13 / 0 |
| `or_3` | 673293 | 3.251 | 4.623 | - | - | - | - | 13 / 0 |
| `phrase` | 805163 | 65.801 | 87.991 | - | - | - | - | 13 / 0 |
| `recent_errors` | 1972 | 0.713 | 1.114 | - | - | - | - | 2 / 11 |
| `recent_search` | 132 | 0.524 | 0.665 | - | - | - | - | 2 / 11 |
| `newest_10` | 20000000 | 1.336 | 1.575 | - | - | - | - | 1 / 12 |
| `count_filter` | 4996077 | 0.762 | 1.098 | - | - | - | - | 13 / 0 |
| `agg_terms_recent` | 28621 | 0.664 | 0.786 | - | - | - | - | 2 / 11 |
| `agg_terms_all` | 20000000 | 1.312 | 2.023 | - | - | - | - | 13 / 0 |
| `agg_stats_filtered` | 1251652 | 3.832 | 12.664 | - | - | - | - | 13 / 0 |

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
  "cache_hit_blocks": 1345756,
  "cache_miss_blocks": 1033,
  "deletes": 0,
  "get_bytes": 5524454754,
  "gets": 1002,
  "lists": 1,
  "put_bytes": 7488387884,
  "puts": 187
}
```
