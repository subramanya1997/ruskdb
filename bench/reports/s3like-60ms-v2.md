# Benchmark: s3like-60ms-v2

- Target: in-process ruskdb, 60 ms simulated latency
- Machine: 12 cores (load generator and server share them)
- Ingest: 32 clients x 20000 docs per bulk, commit interval 1000 ms
- Cache: 2048 MiB in 1024 KiB blocks
- Queries: 3 cold and 100 warm runs each; throughput with 12 clients for 5 s

## Ingest and index size

| Docs (total) | Step docs/s | Step MB/s | Bulk p50 ms | Bulk p99 ms | Splits before merge | Splits | Index MiB | Index / source | Merge s |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1000000 | 179894 | 27.62 | 3036.716 | 3159.037 | 2 | 2 | 145.81 | 0.95 | 0.29 |
| 5000000 | 210495 | 32.31 | 2807.939 | 3093.017 | 9 | 9 | 727.7 | 0.95 | 0.31 |
| 20000000 | 210494 | 32.31 | 2910.578 | 4403.083 | 14 | 4 | 2886.28 | 0.94 | 8.55 |

## Mixed-query throughput

| Docs | Clients | QPS | p50 ms | p95 ms | p99 ms |
|---:|---:|---:|---:|---:|---:|
| 1000000 | 12 | 2897 | 1.036 | 22.511 | 48.99 |
| 5000000 | 12 | 693 | 4.592 | 85.814 | 175.569 |
| 20000000 | 12 | 198 | 19.916 | 226.144 | 373.363 |

## Queries at 1000000 docs (2 splits)

| Query | Hits | Warm p50 ms | Warm p99 ms | Cold p50 ms | Cold max ms | Cold GETs | Cold KiB | Splits searched / pruned |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `term_rare` | 64 | 0.304 | 0.793 | 356.838 | 404.852 | 18.33 | 16223.44 | 2 / 0 |
| `term_mid` | 4845 | 0.333 | 0.524 | 343.066 | 390.933 | 18 | 15272.92 | 2 / 0 |
| `term_common` | 381822 | 0.373 | 0.615 | 410.58 | 456.371 | 18 | 16223.44 | 2 / 0 |
| `and_2` | 691 | 0.478 | 0.766 | 374.269 | 427.945 | 22 | 20051.67 | 2 / 0 |
| `or_3` | 33893 | 0.642 | 0.949 | 370.925 | 500.73 | 26 | 23879.9 | 2 / 0 |
| `phrase` | 40196 | 15.736 | 79.793 | 449.823 | 537.229 | 25.67 | 24830.34 | 2 / 0 |
| `recent_errors` | 673 | 0.522 | 0.908 | 431.897 | 457.986 | 15.33 | 15132.98 | 1 / 1 |
| `recent_search` | 54 | 0.338 | 0.51 | 441.523 | 654.805 | 16.33 | 15132.98 | 1 / 1 |
| `newest_10` | 1000000 | 1.622 | 1.855 | 356.056 | 386.027 | 13 | 12328.76 | 1 / 1 |
| `count_filter` | 249492 | 0.21 | 0.35 | 271.273 | 272.752 | 12 | 8934.62 | 2 / 0 |
| `agg_terms_recent` | 10579 | 0.379 | 0.536 | 255.188 | 328.306 | 3.33 | 3112.76 | 1 / 1 |
| `agg_terms_all` | 1000000 | 0.235 | 0.378 | 201.415 | 304.589 | 4 | 936.92 | 2 / 0 |
| `agg_stats_filtered` | 62156 | 0.396 | 0.705 | 435.957 | 496.599 | 12 | 16296.92 | 2 / 0 |

## Queries at 5000000 docs (9 splits)

| Query | Hits | Warm p50 ms | Warm p99 ms | Cold p50 ms | Cold max ms | Cold GETs | Cold KiB | Splits searched / pruned |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `term_rare` | 335 | 0.462 | 0.742 | 462.364 | 484.294 | 46.33 | 37784.99 | 9 / 0 |
| `term_mid` | 23808 | 0.418 | 0.721 | 483.832 | 517.126 | 46.33 | 35887.84 | 9 / 0 |
| `term_common` | 1909635 | 0.49 | 0.792 | 404.388 | 454.586 | 46.33 | 37784.99 | 9 / 0 |
| `and_2` | 3451 | 0.646 | 0.887 | 460.54 | 487.784 | 64.33 | 55585.78 | 9 / 0 |
| `or_3` | 168434 | 0.938 | 1.628 | 474.783 | 486.197 | 82.33 | 73386.56 | 9 / 0 |
| `phrase` | 201554 | 17.867 | 78.914 | 514.464 | 584.877 | 82 | 74700.44 | 9 / 0 |
| `recent_errors` | 1392 | 0.421 | 0.81 | 434.776 | 475.111 | 15.33 | 14035.83 | 1 / 8 |
| `recent_search` | 91 | 0.315 | 0.661 | 406.312 | 580.893 | 15.33 | 14035.83 | 1 / 8 |
| `newest_10` | 5000000 | 0.891 | 1.321 | 288.809 | 298.012 | 12.33 | 11285.06 | 1 / 8 |
| `count_filter` | 1247504 | 0.264 | 0.536 | 298.802 | 305.636 | 54 | 48719.48 | 9 / 0 |
| `agg_terms_recent` | 20333 | 0.303 | 0.479 | 122.35 | 169.606 | 2 | 1045.06 | 1 / 8 |
| `agg_terms_all` | 5000000 | 0.289 | 0.518 | 174.941 | 177.452 | 18 | 7215.84 | 9 / 0 |
| `agg_stats_filtered` | 312187 | 0.866 | 1.373 | 421.6 | 465.646 | 54 | 75823.84 | 9 / 0 |

## Queries at 20000000 docs (4 splits)

| Query | Hits | Warm p50 ms | Warm p99 ms | Cold p50 ms | Cold max ms | Cold GETs | Cold KiB | Splits searched / pruned |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `term_rare` | 1356 | 0.923 | 1.713 | 457.16 | 511.058 | 65.33 | 83822.23 | 4 / 0 |
| `term_mid` | 94375 | 0.898 | 1.164 | 492.803 | 520.949 | 65.33 | 83822.23 | 4 / 0 |
| `term_common` | 7634924 | 1.045 | 1.386 | 411.521 | 464.603 | 65.33 | 89966.23 | 4 / 0 |
| `and_2` | 13409 | 1.968 | 3.111 | 470.536 | 501.275 | 99.33 | 118596.32 | 4 / 0 |
| `or_3` | 673162 | 2.386 | 2.836 | 437.382 | 449.631 | 133 | 153370.4 | 4 / 0 |
| `phrase` | 805390 | 69.052 | 140.325 | 549.319 | 632.932 | 133 | 183449.65 | 4 / 0 |
| `recent_errors` | 8246 | 0.568 | 1.059 | 423.579 | 446.192 | 15.33 | 14490.99 | 1 / 3 |
| `recent_search` | 605 | 0.36 | 0.685 | 511.003 | 511.497 | 16.33 | 15514.99 | 1 / 3 |
| `newest_10` | 20000000 | 1.306 | 1.817 | 352.401 | 389.059 | 13 | 12320.76 | 1 / 3 |
| `count_filter` | 4995992 | 0.394 | 0.57 | 272.124 | 291.592 | 88.67 | 112110.98 | 4 / 0 |
| `agg_terms_recent` | 126668 | 0.517 | 0.843 | 237.801 | 257.586 | 3 | 2080.76 | 1 / 3 |
| `agg_terms_all` | 20000000 | 0.78 | 1.186 | 202.228 | 278.716 | 21.33 | 18286.23 | 4 / 0 |
| `agg_stats_filtered` | 1251626 | 3.014 | 8.68 | 622.163 | 682.032 | 89.33 | 248686.23 | 4 / 0 |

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
  "cache_hit_blocks": 642489,
  "cache_miss_blocks": 6517,
  "deletes": 0,
  "get_bytes": 11502284909,
  "gets": 5933,
  "lists": 1,
  "put_bytes": 7758814008,
  "puts": 76
}
```
