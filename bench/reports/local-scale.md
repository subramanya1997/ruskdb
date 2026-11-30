# Benchmark: local-scale

- Target: in-process ruskdb, 0 ms simulated latency
- Machine: 12 cores (load generator and server share them)
- Ingest: 32 clients x 20000 docs per bulk, commit interval 1000 ms
- Cache: 2048 MiB in 1024 KiB blocks
- Queries: 5 cold and 200 warm runs each; throughput with 12 clients for 5 s

## Ingest and index size

| Docs (total) | Step docs/s | Step MB/s | Bulk p50 ms | Bulk p99 ms | Splits before merge | Splits | Index MiB | Index / source | Merge s |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1000000 | 206691 | 31.73 | 2626.267 | 2760.523 | 2 | 2 | 145.77 | 0.95 | 0 |
| 5000000 | 231866 | 35.59 | 2545.124 | 2806.452 | 9 | 9 | 727.62 | 0.95 | 0 |
| 20000000 | 228733 | 35.11 | 2691.946 | 3542.501 | 16 | 4 | 2854.36 | 0.93 | 18.86 |

## Mixed-query throughput

| Docs | Clients | QPS | p50 ms | p95 ms | p99 ms |
|---:|---:|---:|---:|---:|---:|
| 1000000 | 12 | 2849 | 1.658 | 21.392 | 30.14 |
| 5000000 | 12 | 643 | 10.567 | 63.454 | 104.969 |
| 20000000 | 12 | 139 | 18.593 | 643.423 | 805.768 |

## Queries at 1000000 docs (2 splits)

| Query | Hits | Warm p50 ms | Warm p99 ms | Cold p50 ms | Cold max ms | Cold GETs | Cold KiB | Splits searched / pruned |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `term_rare` | 60 | 0.268 | 0.378 | 1.34 | 1.456 | 18 | 16198.11 | 2 / 0 |
| `term_mid` | 4782 | 0.264 | 0.339 | 1.212 | 1.473 | 18 | 16198.11 | 2 / 0 |
| `term_common` | 381710 | 1.526 | 3.36 | 2.463 | 2.57 | 18 | 16198.11 | 2 / 0 |
| `and_2` | 669 | 0.427 | 0.641 | 1.665 | 1.876 | 20 | 18246.11 | 2 / 0 |
| `or_3` | 33967 | 0.626 | 0.912 | 1.888 | 1.99 | 22 | 20294.11 | 2 / 0 |
| `phrase` | 40211 | 15.675 | 16.127 | 17.385 | 17.586 | 23 | 22342.11 | 2 / 0 |
| `recent_errors` | 777 | 0.472 | 0.606 | 1.56 | 2.323 | 15.2 | 14083.63 | 1 / 1 |
| `recent_search` | 50 | 0.283 | 0.372 | 1.448 | 1.782 | 16 | 15107.63 | 1 / 1 |
| `newest_10` | 1000000 | 2.966 | 3.251 | 3.902 | 4.201 | 16 | 14443.1 | 2 / 0 |
| `count_filter` | 249196 | 0.831 | 0.963 | 1.256 | 1.458 | 6 | 3910.11 | 2 / 0 |
| `agg_terms_recent` | 12130 | 0.366 | 0.487 | 0.781 | 1.972 | 3 | 3112.62 | 1 / 1 |
| `agg_terms_all` | 1000000 | 0.838 | 1.045 | 1.183 | 1.452 | 6 | 5227.1 | 2 / 0 |
| `agg_stats_filtered` | 62316 | 0.359 | 0.535 | 1.365 | 2.203 | 10 | 14150.11 | 2 / 0 |

## Queries at 5000000 docs (9 splits)

| Query | Hits | Warm p50 ms | Warm p99 ms | Cold p50 ms | Cold max ms | Cold GETs | Cold KiB | Splits searched / pruned |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `term_rare` | 331 | 0.375 | 0.465 | 2.101 | 4.977 | 46 | 37761.57 | 9 / 0 |
| `term_mid` | 23692 | 0.369 | 0.442 | 1.899 | 3.334 | 46 | 37761.57 | 9 / 0 |
| `term_common` | 1909151 | 1.635 | 2.064 | 3.214 | 4.751 | 46 | 37761.57 | 9 / 0 |
| `and_2` | 3427 | 0.628 | 0.826 | 2.397 | 4.737 | 55 | 46977.57 | 9 / 0 |
| `or_3` | 168522 | 0.843 | 1.117 | 2.973 | 4.885 | 63 | 55169.57 | 9 / 0 |
| `phrase` | 201458 | 16.182 | 17.353 | 19.654 | 27.439 | 70 | 63361.57 | 9 / 0 |
| `recent_errors` | 1387 | 0.371 | 0.433 | 1.299 | 1.855 | 14 | 13018.84 | 1 / 8 |
| `recent_search` | 85 | 0.289 | 0.342 | 1.316 | 1.584 | 15 | 14042.84 | 1 / 8 |
| `newest_10` | 5000000 | 3.169 | 3.547 | 4.898 | 5.288 | 36 | 28176 | 9 / 0 |
| `count_filter` | 1247301 | 0.873 | 1.125 | 1.736 | 3.26 | 27 | 18305.57 | 9 / 0 |
| `agg_terms_recent` | 20200 | 0.277 | 0.357 | 0.577 | 0.782 | 2 | 1045.24 | 1 / 8 |
| `agg_terms_all` | 5000000 | 0.909 | 1.202 | 1.728 | 3.135 | 26 | 18960 | 9 / 0 |
| `agg_stats_filtered` | 312289 | 0.648 | 0.934 | 2.95 | 5.693 | 45 | 67457.57 | 9 / 0 |

## Queries at 20000000 docs (4 splits)

| Query | Hits | Warm p50 ms | Warm p99 ms | Cold p50 ms | Cold max ms | Cold GETs | Cold KiB | Splits searched / pruned |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `term_rare` | 1346 | 0.579 | 0.684 | 3.108 | 9.149 | 26 | 40916.26 | 4 / 0 |
| `term_mid` | 94168 | 0.881 | 1.089 | 3.008 | 6.839 | 26 | 40916.26 | 4 / 0 |
| `term_common` | 7634550 | 23.328 | 36.463 | 25.551 | 27.915 | 26 | 46036.26 | 4 / 0 |
| `and_2` | 13393 | 4.13 | 4.488 | 6.684 | 10.524 | 30 | 45012.26 | 4 / 0 |
| `or_3` | 673236 | 5.877 | 10.013 | 8.505 | 12.652 | 34 | 49108.26 | 4 / 0 |
| `phrase` | 805294 | 287.152 | 290.388 | 290.941 | 299.167 | 37.2 | 80852.26 | 4 / 0 |
| `recent_errors` | 8412 | 0.485 | 0.697 | 1.572 | 5.425 | 15.2 | 13460.49 | 1 / 3 |
| `recent_search` | 604 | 0.278 | 0.402 | 1.395 | 3.163 | 16 | 14484.49 | 1 / 3 |
| `newest_10` | 20000000 | 57.927 | 59.04 | 60.242 | 60.939 | 22 | 39849.28 | 4 / 0 |
| `count_filter` | 4995949 | 12.378 | 12.713 | 13.442 | 15.147 | 13 | 12244.26 | 4 / 0 |
| `agg_terms_recent` | 128210 | 0.51 | 0.728 | 0.964 | 3.723 | 3 | 2080.57 | 1 / 3 |
| `agg_terms_all` | 20000000 | 13.134 | 13.496 | 14.094 | 15.243 | 12 | 18345.28 | 4 / 0 |
| `agg_stats_filtered` | 1252037 | 5.049 | 5.483 | 13.933 | 49.233 | 20 | 171988.26 | 4 / 0 |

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
  "cache_hit_blocks": 574416,
  "cache_miss_blocks": 6452,
  "deletes": 0,
  "get_bytes": 11517874908,
  "gets": 5524,
  "lists": 1,
  "put_bytes": 7703151609,
  "puts": 77
}
```
