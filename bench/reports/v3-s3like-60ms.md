# Benchmark: v3-s3like-60ms

- Target: in-process ruskdb, 60 ms simulated latency
- Machine: 12 cores (load generator and server share them)
- Ingest: 32 clients x 20000 docs per bulk, commit interval 1000 ms
- Cache: 2048 MiB in 1024 KiB blocks; local split copies up to 16384 MiB
- Hit counts: exact
- Queries: 3 cold and 50 warm runs each; throughput with 12 clients for 5 s

## Ingest and index size

| Docs (total) | Step docs/s | Step MB/s | Bulk p50 ms | Bulk p99 ms | Splits before merge | Splits | Index MiB | Index / source | Merge s |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 5000000 | 248012 | 38.07 | 2496.03 | 2772.729 | 8 | 8 | 726.53 | 0.95 | 0.24 |
| 20000000 | 217201 | 33.34 | 2599.138 | 6258.545 | 16 | 7 | 2888.47 | 0.94 | 1.09 |

## Mixed-query throughput

| Docs | Clients | QPS | p50 ms | p95 ms | p99 ms |
|---:|---:|---:|---:|---:|---:|
| 5000000 | 12 | 1274 | 3.46 | 38.308 | 80.316 |
| 20000000 | 12 | 331 | 15.017 | 130.532 | 205.643 |

## Queries at 5000000 docs (8 splits)

| Query | Hits | Warm p50 ms | Warm p99 ms | Cold p50 ms | Cold max ms | Cold GETs | Cold KiB | Splits searched / pruned |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `term_rare` | 339 | 0.415 | 0.809 | 458.117 | 494.248 | 41 | 33830.2 | 8 / 0 |
| `term_mid` | 23882 | 0.374 | 0.65 | 467.339 | 506.376 | 42 | 34854.2 | 8 / 0 |
| `term_common` | 1908968 | 0.389 | 0.676 | 398.702 | 431.995 | 42 | 34854.2 | 8 / 0 |
| `and_2` | 3424 | 0.603 | 1.101 | 397.088 | 455.512 | 50 | 43046.2 | 8 / 0 |
| `or_3` | 168853 | 0.628 | 1.139 | 432.108 | 467.467 | 58 | 51238.2 | 8 / 0 |
| `phrase` | 201542 | 10.888 | 15.527 | 457.876 | 467.002 | 64.67 | 58406.2 | 8 / 0 |
| `recent_errors` | 4629 | 0.727 | 1.308 | 527.145 | 573.971 | 13.33 | 13086.54 | 1 / 7 |
| `recent_search` | 321 | 0.324 | 0.606 | 543.419 | 564.863 | 15.33 | 15134.54 | 1 / 7 |
| `newest_10` | 5000000 | 1.552 | 2.365 | 299.914 | 315.988 | 9 | 8247.23 | 1 / 7 |
| `count_filter` | 1248403 | 0.308 | 0.771 | 294.196 | 363.215 | 32 | 32806.2 | 8 / 0 |
| `agg_terms_recent` | 70159 | 0.612 | 0.945 | 241.103 | 251.692 | 3 | 2103.23 | 1 / 7 |
| `agg_terms_all` | 5000000 | 0.294 | 0.547 | 214.5 | 301.994 | 16 | 8230.2 | 8 / 0 |
| `agg_stats_filtered` | 312455 | 0.36 | 0.782 | 443.725 | 448.899 | 48 | 72742.2 | 8 / 0 |

## Queries at 20000000 docs (7 splits)

| Query | Hits | Warm p50 ms | Warm p99 ms | Cold p50 ms | Cold max ms | Cold GETs | Cold KiB | Splits searched / pruned |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `term_rare` | 1351 | 0.405 | 0.675 | 400.189 | 443.059 | 74 | 86700.82 | 7 / 0 |
| `term_mid` | 94730 | 0.49 | 0.928 | 392.739 | 395.245 | 74 | 83755.68 | 7 / 0 |
| `term_common` | 7636712 | 0.511 | 1.218 | 392.023 | 453.946 | 74 | 91820.82 | 7 / 0 |
| `and_2` | 13492 | 1.053 | 1.51 | 423.052 | 428.635 | 94 | 107216.99 | 7 / 0 |
| `or_3` | 673926 | 1.193 | 1.941 | 497.946 | 524.129 | 113.33 | 124715.68 | 7 / 0 |
| `phrase` | 805004 | 42.771 | 136.143 | 590.456 | 599.058 | 127.67 | 160428.82 | 7 / 0 |
| `recent_errors` | 670 | 0.372 | 0.661 | 372.604 | 392.725 | 9.33 | 8203.37 | 1 / 6 |
| `recent_search` | 56 | 0.291 | 0.599 | 328.772 | 399.824 | 8 | 6191.54 | 1 / 6 |
| `newest_10` | 20000000 | 0.558 | 0.881 | 251.816 | 257.742 | 7 | 6155.37 | 1 / 6 |
| `count_filter` | 4994701 | 0.446 | 0.643 | 289.835 | 363.656 | 65.67 | 77611.68 | 7 / 0 |
| `agg_terms_recent` | 10021 | 0.271 | 0.438 | 135.05 | 144.64 | 2 | 1035.37 | 1 / 6 |
| `agg_terms_all` | 20000000 | 0.695 | 1.481 | 215.208 | 278.423 | 26 | 18219.68 | 7 / 0 |
| `agg_stats_filtered` | 1250422 | 1.16 | 1.587 | 562.771 | 599.228 | 99.33 | 256811.68 | 7 / 0 |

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
  "cache_hit_blocks": 4833,
  "cache_miss_blocks": 4821,
  "deletes": 0,
  "get_bytes": 4415836812,
  "gets": 3802,
  "lists": 27,
  "put_bytes": 7681318941,
  "puts": 79
}
```
