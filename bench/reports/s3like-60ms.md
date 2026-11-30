# Benchmark: s3like-60ms

- Target: in-process ruskdb, 60 ms simulated latency
- Machine: 12 cores (load generator and server share them)
- Ingest: 32 clients x 20000 docs per bulk, commit interval 1000 ms
- Cache: 2048 MiB in 1024 KiB blocks
- Queries: 3 cold and 100 warm runs each; throughput with 12 clients for 5 s

## Ingest and index size

| Docs (total) | Step docs/s | Step MB/s | Bulk p50 ms | Bulk p99 ms | Splits before merge | Splits | Index MiB | Index / source | Merge s |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1000000 | 189473 | 29.09 | 2835.98 | 2971.922 | 2 | 2 | 145.74 | 0.95 | 0.31 |
| 5000000 | 209793 | 32.2 | 2799.165 | 3106.07 | 9 | 9 | 727.51 | 0.95 | 0.38 |

## Mixed-query throughput

| Docs | Clients | QPS | p50 ms | p95 ms | p99 ms |
|---:|---:|---:|---:|---:|---:|
| 1000000 | 12 | 2565 | 1.593 | 21.51 | 37.574 |
| 5000000 | 12 | 568 | 10.76 | 76.571 | 150.864 |

## Queries at 1000000 docs (2 splits)

| Query | Hits | Warm p50 ms | Warm p99 ms | Cold p50 ms | Cold max ms | Cold GETs | Cold KiB | Splits searched / pruned |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `term_rare` | 68 | 0.287 | 0.373 | 456.917 | 459.67 | 18.33 | 16194.47 | 2 / 0 |
| `term_mid` | 4775 | 0.295 | 0.788 | 456.332 | 549.551 | 18.33 | 16194.47 | 2 / 0 |
| `term_common` | 381567 | 1.532 | 1.912 | 512.911 | 553.799 | 18.33 | 16194.47 | 2 / 0 |
| `and_2` | 661 | 0.432 | 0.846 | 574.841 | 644.922 | 20.33 | 18242.47 | 2 / 0 |
| `or_3` | 33891 | 0.623 | 1.047 | 612.815 | 723.295 | 22.33 | 20290.47 | 2 / 0 |
| `phrase` | 40163 | 15.737 | 82.598 | 654.814 | 660.763 | 23.33 | 22338.47 | 2 / 0 |
| `recent_errors` | 742 | 0.488 | 0.804 | 507.843 | 544.318 | 15.33 | 14079.82 | 1 / 1 |
| `recent_search` | 57 | 0.335 | 0.598 | 606.516 | 659.855 | 16.33 | 15103.82 | 1 / 1 |
| `newest_10` | 1000000 | 2.983 | 3.303 | 342.18 | 366.412 | 16 | 14443.07 | 2 / 0 |
| `count_filter` | 249545 | 0.833 | 1.253 | 242.1 | 329.554 | 6 | 3906.47 | 2 / 0 |
| `agg_terms_recent` | 12101 | 0.38 | 0.863 | 198.47 | 251.395 | 3 | 3112.42 | 1 / 1 |
| `agg_terms_all` | 1000000 | 0.845 | 1.075 | 300.604 | 322.352 | 6.33 | 5227.07 | 2 / 0 |
| `agg_stats_filtered` | 62179 | 0.374 | 0.807 | 410.956 | 561.102 | 10.33 | 14146.47 | 2 / 0 |

## Queries at 5000000 docs (9 splits)

| Query | Hits | Warm p50 ms | Warm p99 ms | Cold p50 ms | Cold max ms | Cold GETs | Cold KiB | Splits searched / pruned |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `term_rare` | 340 | 0.397 | 1.345 | 549.523 | 554.768 | 46.33 | 37739.68 | 9 / 0 |
| `term_mid` | 23702 | 0.387 | 0.532 | 566.618 | 644.089 | 46.33 | 37739.68 | 9 / 0 |
| `term_common` | 1909237 | 1.679 | 2.121 | 492.261 | 511.349 | 46 | 37739.68 | 9 / 0 |
| `and_2` | 3422 | 0.644 | 0.961 | 564.716 | 630.362 | 55.33 | 46955.68 | 9 / 0 |
| `or_3` | 168464 | 0.864 | 1.128 | 717.229 | 796.434 | 63.33 | 55147.68 | 9 / 0 |
| `phrase` | 201420 | 16.642 | 71.728 | 699.104 | 756.251 | 70.33 | 63339.68 | 9 / 0 |
| `recent_errors` | 1332 | 0.375 | 0.693 | 404.318 | 422.578 | 14.33 | 13020.86 | 1 / 8 |
| `recent_search` | 79 | 0.317 | 0.552 | 486.394 | 569.085 | 15.33 | 14044.86 | 1 / 8 |
| `newest_10` | 5000000 | 3.289 | 3.883 | 398.532 | 443.062 | 36.33 | 28176.14 | 9 / 0 |
| `count_filter` | 1247432 | 0.891 | 1.395 | 301.911 | 331.509 | 27.33 | 18283.68 | 9 / 0 |
| `agg_terms_recent` | 20409 | 0.284 | 0.445 | 127.749 | 130.377 | 2 | 1045.37 | 1 / 8 |
| `agg_terms_all` | 5000000 | 0.916 | 1.293 | 292.89 | 302.33 | 26.33 | 18960.14 | 9 / 0 |
| `agg_stats_filtered` | 312180 | 0.646 | 0.933 | 462.296 | 464.424 | 45.33 | 67435.68 | 9 / 0 |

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
  "cache_hit_blocks": 319414,
  "cache_miss_blocks": 2420,
  "deletes": 0,
  "get_bytes": 2530521691,
  "gets": 2812,
  "lists": 1,
  "put_bytes": 762856872,
  "puts": 19
}
```
