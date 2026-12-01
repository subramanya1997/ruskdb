# Benchmark: base-before

- Target: in-process ruskdb, 0 ms simulated latency
- Machine: 12 cores (load generator and server share them)
- Ingest: 32 clients x 20000 docs per bulk, commit interval 1000 ms
- Cache: 2048 MiB in 1024 KiB blocks
- Queries: 5 cold and 200 warm runs each; throughput with 12 clients for 5 s

## Ingest and index size

| Docs (total) | Step docs/s | Step MB/s | Bulk p50 ms | Bulk p99 ms | Splits before merge | Splits | Index MiB | Index / source | Merge s |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 5000000 | 274806 | 42.19 | 2213.439 | 2741.383 | 8 | 8 | 726.74 | 0.95 | 0 |
| 20000000 | 144658 | 22.21 | 3756.395 | 11292.364 | 25 | 13 | 2893.27 | 0.94 | 12.74 |

## Mixed-query throughput

| Docs | Clients | QPS | p50 ms | p95 ms | p99 ms |
|---:|---:|---:|---:|---:|---:|
| 5000000 | 12 | 1198 | 2.939 | 46.006 | 102.478 |
| 20000000 | 12 | 308 | 16.642 | 145.649 | 204.463 |

## Queries at 5000000 docs (8 splits)

| Query | Hits | Warm p50 ms | Warm p99 ms | Cold p50 ms | Cold max ms | Cold GETs | Cold KiB | Splits searched / pruned |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `term_rare` | 340 | 0.298 | 0.405 | 1.691 | 3.587 | 42 | 34911.84 | 8 / 0 |
| `term_mid` | 23870 | 0.272 | 0.43 | 1.78 | 3.437 | 42 | 33980.62 | 8 / 0 |
| `term_common` | 1909185 | 0.314 | 0.418 | 1.739 | 5.809 | 42 | 34911.84 | 8 / 0 |
| `and_2` | 3397 | 0.428 | 0.671 | 2.528 | 5.002 | 57.4 | 50354.13 | 8 / 0 |
| `or_3` | 168817 | 0.555 | 1.003 | 3.168 | 4.221 | 72 | 63950.03 | 8 / 0 |
| `phrase` | 201572 | 11.18 | 16.745 | 14.316 | 16.045 | 73.6 | 67670.17 | 8 / 0 |
| `recent_errors` | 4676 | 0.486 | 0.932 | 1.92 | 2.802 | 16 | 16163.04 | 1 / 7 |
| `recent_search` | 350 | 0.212 | 0.323 | 1.083 | 1.636 | 16 | 15139.04 | 1 / 7 |
| `newest_10` | 5000000 | 1.373 | 1.696 | 1.888 | 2.212 | 13 | 12343.58 | 1 / 7 |
| `count_filter` | 1248501 | 0.175 | 0.296 | 2.004 | 4.377 | 45.4 | 42961.27 | 8 / 0 |
| `agg_terms_recent` | 71015 | 0.354 | 0.459 | 0.57 | 0.931 | 3 | 2103.58 | 1 / 7 |
| `agg_terms_all` | 5000000 | 0.123 | 0.195 | 0.524 | 0.649 | 16 | 6402.67 | 8 / 0 |
| `agg_stats_filtered` | 312280 | 0.608 | 0.982 | 2.869 | 4.992 | 48 | 70914.67 | 8 / 0 |

## Queries at 20000000 docs (13 splits)

| Query | Hits | Warm p50 ms | Warm p99 ms | Cold p50 ms | Cold max ms | Cold GETs | Cold KiB | Splits searched / pruned |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `term_rare` | 1353 | 0.757 | 0.99 | 5.595 | 45.208 | 97 | 97138.49 | 13 / 0 |
| `term_mid` | 94759 | 0.718 | 0.957 | 5.059 | 14.848 | 97.8 | 97013.06 | 13 / 0 |
| `term_common` | 7637467 | 0.88 | 1.125 | 5.526 | 14.35 | 98 | 104306.49 | 13 / 0 |
| `and_2` | 13459 | 1.395 | 1.721 | 7.832 | 23.03 | 147.2 | 143639.29 | 13 / 0 |
| `or_3` | 673775 | 1.975 | 2.436 | 9.805 | 17.397 | 186.4 | 180214.23 | 13 / 0 |
| `phrase` | 805067 | 43.485 | 48.83 | 52.034 | 56.869 | 186.4 | 210611.5 | 13 / 0 |
| `recent_errors` | 682 | 0.375 | 0.517 | 1.516 | 5.562 | 16 | 15394.63 | 1 / 12 |
| `recent_search` | 64 | 0.229 | 0.308 | 1.17 | 1.329 | 16 | 14422.53 | 1 / 12 |
| `newest_10` | 20000000 | 1.004 | 1.145 | 1.592 | 1.745 | 13 | 12322.63 | 1 / 12 |
| `count_filter` | 4994857 | 0.336 | 0.459 | 5.389 | 15.274 | 131.8 | 127244.14 | 13 / 0 |
| `agg_terms_recent` | 9997 | 0.262 | 0.348 | 0.546 | 0.869 | 3 | 2082.63 | 1 / 12 |
| `agg_terms_all` | 20000000 | 0.596 | 1.111 | 1.536 | 2.038 | 38 | 20417.86 | 13 / 0 |
| `agg_stats_filtered` | 1249987 | 2.519 | 3.049 | 11.092 | 42.47 | 128 | 273345.86 | 13 / 0 |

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
  "cache_hit_blocks": 927553,
  "cache_miss_blocks": 9460,
  "deletes": 0,
  "get_bytes": 13892219635,
  "gets": 8834,
  "lists": 1,
  "put_bytes": 7390502416,
  "puts": 95
}
```
