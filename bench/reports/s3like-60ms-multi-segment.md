# Benchmark: s3like-60ms-multi-segment

- Target: in-process ruskdb, 60 ms simulated latency
- Machine: 12 cores (load generator and server share them)
- Ingest: 32 clients x 20000 docs per bulk, commit interval 1000 ms
- Cache: 2048 MiB in 1024 KiB blocks
- Queries: 3 cold and 100 warm runs each; throughput with 12 clients for 5 s

## Ingest and index size

| Docs (total) | Step docs/s | Step MB/s | Bulk p50 ms | Bulk p99 ms | Splits before merge | Splits | Index MiB | Index / source | Merge s |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1000000 | 275359 | 42.27 | 1841.241 | 1976.314 | 2 | 2 | 149.64 | 0.97 | 0.29 |
| 5000000 | 317042 | 48.67 | 1805.205 | 2030.233 | 9 | 9 | 746.52 | 0.97 | 0.37 |

## Mixed-query throughput

| Docs | Clients | QPS | p50 ms | p95 ms | p99 ms |
|---:|---:|---:|---:|---:|---:|
| 1000000 | 12 | 2141 | 2.19 | 22.28 | 41.277 |
| 5000000 | 12 | 461 | 14.249 | 83.654 | 148.685 |

## Queries at 1000000 docs (2 splits)

| Query | Hits | Warm p50 ms | Warm p99 ms | Cold p50 ms | Cold max ms | Cold GETs | Cold KiB | Splits searched / pruned |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `term_rare` | 61 | 0.52 | 1.104 | 1688.161 | 1737.578 | 47.67 | 44839.37 | 2 / 0 |
| `term_mid` | 4792 | 0.436 | 0.769 | 1643.564 | 1704.258 | 47.67 | 44839.37 | 2 / 0 |
| `term_common` | 381545 | 1.827 | 2.23 | 1524.932 | 1738.744 | 47.67 | 44839.37 | 2 / 0 |
| `and_2` | 688 | 0.94 | 1.248 | 1909.179 | 2218.516 | 53.67 | 50983.37 | 2 / 0 |
| `or_3` | 33796 | 1.353 | 1.802 | 2249.705 | 2449.178 | 61.67 | 59175.37 | 2 / 0 |
| `phrase` | 40140 | 16.33 | 31.987 | 2251.498 | 2264.519 | 60.67 | 59175.37 | 2 / 0 |
| `recent_errors` | 680 | 0.497 | 0.797 | 1391.469 | 1452.446 | 27.67 | 25876.09 | 1 / 1 |
| `recent_search` | 47 | 0.345 | 0.745 | 1572.3 | 1626.317 | 28.67 | 26900.09 | 1 / 1 |
| `newest_10` | 1000000 | 3.071 | 3.52 | 720.799 | 804.072 | 24.33 | 22676.09 | 2 / 0 |
| `count_filter` | 249311 | 0.825 | 1.159 | 993.818 | 1079.89 | 26.33 | 23335.37 | 2 / 0 |
| `agg_terms_recent` | 10448 | 0.406 | 0.692 | 522.935 | 694.634 | 7.33 | 6203.66 | 1 / 1 |
| `agg_terms_all` | 1000000 | 0.88 | 1.282 | 785.286 | 987.777 | 18.33 | 16532.09 | 2 / 0 |
| `agg_stats_filtered` | 62240 | 0.338 | 0.661 | 1492.665 | 1621.883 | 38.67 | 35623.37 | 2 / 0 |

## Queries at 5000000 docs (9 splits)

| Query | Hits | Warm p50 ms | Warm p99 ms | Cold p50 ms | Cold max ms | Cold GETs | Cold KiB | Splits searched / pruned |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `term_rare` | 333 | 0.878 | 1.097 | 1673.007 | 1705.631 | 172.67 | 168158.19 | 9 / 0 |
| `term_mid` | 23698 | 0.67 | 0.847 | 1692.519 | 1720.97 | 175.67 | 170206.19 | 9 / 0 |
| `term_common` | 1909104 | 2.206 | 2.635 | 1669.136 | 1780.013 | 174.67 | 171230.19 | 9 / 0 |
| `and_2` | 3444 | 1.56 | 1.855 | 2093.426 | 2095.882 | 212.67 | 208094.19 | 9 / 0 |
| `or_3` | 168241 | 2.196 | 2.623 | 2509.514 | 2553.497 | 238.67 | 235742.19 | 9 / 0 |
| `phrase` | 201260 | 17.597 | 19.396 | 2358.359 | 2528.774 | 235.67 | 238814.19 | 9 / 0 |
| `recent_errors` | 1351 | 0.411 | 0.717 | 882.078 | 950.918 | 20.33 | 18915.72 | 1 / 8 |
| `recent_search` | 114 | 0.472 | 0.794 | 1154.498 | 1195.972 | 22.67 | 20963.72 | 1 / 8 |
| `newest_10` | 5000000 | 3.359 | 3.885 | 826.048 | 968.336 | 79.33 | 72394.63 | 9 / 0 |
| `count_filter` | 1247356 | 0.921 | 1.323 | 1193.861 | 1196.516 | 118.67 | 106718.19 | 9 / 0 |
| `agg_terms_recent` | 20500 | 0.35 | 0.662 | 538.114 | 652.402 | 7.33 | 6182.89 | 1 / 8 |
| `agg_terms_all` | 5000000 | 0.994 | 1.262 | 883.53 | 944.455 | 84.33 | 77514.63 | 9 / 0 |
| `agg_stats_filtered` | 312179 | 0.592 | 0.829 | 1750.735 | 1763.958 | 174.67 | 166110.19 | 9 / 0 |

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
  "cache_hit_blocks": 1538324,
  "cache_miss_blocks": 7358,
  "deletes": 0,
  "get_bytes": 7562984182,
  "gets": 7770,
  "lists": 1,
  "put_bytes": 782793158,
  "puts": 19
}
```
