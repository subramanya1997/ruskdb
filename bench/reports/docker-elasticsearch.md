# Benchmark: docker-elasticsearch

- Target: http://ruskdb-bench-es:9200
- Machine: 12 cores (load generator and server share them)
- Ingest: 32 clients x 20000 docs per bulk, commit interval 1000 ms
- Cache: 2048 MiB in 1024 KiB blocks
- Queries: 5 cold and 200 warm runs each; throughput with 12 clients for 5 s

## Ingest and index size

| Docs (total) | Step docs/s | Step MB/s | Bulk p50 ms | Bulk p99 ms | Splits before merge | Splits | Index MiB | Index / source | Merge s |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1000000 | 161033 | 24.72 | 3217.249 | 5121.208 | 29 | 29 | 158.71 | 1.03 | 0 |
| 5000000 | 262733 | 40.33 | 2315.645 | 2871.7 | 56 | 56 | 576.01 | 0.75 | 0 |
| 20000000 | 204844 | 31.44 | 2717.512 | 7890.915 | 107 | 107 | 3514.85 | 1.14 | 0 |

## Mixed-query throughput

| Docs | Clients | QPS | p50 ms | p95 ms | p99 ms |
|---:|---:|---:|---:|---:|---:|
| 1000000 | 12 | 2616 | 2.885 | 15.77 | 24.337 |
| 5000000 | 12 | 784 | 8.847 | 50.624 | 89.504 |
| 20000000 | 12 | 180 | 34.614 | 212.033 | 378.364 |

## Queries at 1000000 docs (29 splits)

| Query | Hits | Warm p50 ms | Warm p99 ms | Cold p50 ms | Cold max ms | Cold GETs | Cold KiB | Splits searched / pruned |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `term_rare` | 66 | 2.381 | 4 | - | - | - | - | - / - |
| `term_mid` | 4830 | 1.605 | 2.574 | - | - | - | - | - / - |
| `term_common` | 381188 | 1.276 | 7.162 | - | - | - | - | - / - |
| `and_2` | 665 | 1.32 | 4.607 | - | - | - | - | - / - |
| `or_3` | 33908 | 1.322 | 2.229 | - | - | - | - | - / - |
| `phrase` | 40004 | 5.124 | 7.956 | - | - | - | - | - / - |
| `recent_errors` | 794 | 1.202 | 3.179 | - | - | - | - | - / - |
| `recent_search` | 58 | 0.933 | 1.343 | - | - | - | - | - / - |
| `newest_10` | 1000000 | 2.148 | 2.957 | - | - | - | - | - / - |
| `count_filter` | 249354 | 0.76 | 1.286 | - | - | - | - | - / - |
| `agg_terms_recent` | 12297 | 1.3 | 2.364 | - | - | - | - | - / - |
| `agg_terms_all` | 1000000 | 1.099 | 2.382 | - | - | - | - | - / - |
| `agg_stats_filtered` | 62107 | 1.063 | 1.489 | - | - | - | - | - / - |

## Queries at 5000000 docs (56 splits)

| Query | Hits | Warm p50 ms | Warm p99 ms | Cold p50 ms | Cold max ms | Cold GETs | Cold KiB | Splits searched / pruned |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `term_rare` | 333 | 0.962 | 1.506 | - | - | - | - | - / - |
| `term_mid` | 23647 | 0.9 | 1.637 | - | - | - | - | - / - |
| `term_common` | 1897892 | 1.001 | 1.685 | - | - | - | - | - / - |
| `and_2` | 3391 | 1.376 | 1.888 | - | - | - | - | - / - |
| `or_3` | 168465 | 2.093 | 4.307 | - | - | - | - | - / - |
| `phrase` | 201226 | 16.796 | 24.12 | - | - | - | - | - / - |
| `recent_errors` | 1764 | 0.647 | 0.976 | - | - | - | - | - / - |
| `recent_search` | 128 | 0.743 | 0.894 | - | - | - | - | - / - |
| `newest_10` | 5000000 | 6.994 | 10.388 | - | - | - | - | - / - |
| `count_filter` | 1247752 | 0.599 | 0.709 | - | - | - | - | - / - |
| `agg_terms_recent` | 24793 | 0.839 | 1.015 | - | - | - | - | - / - |
| `agg_terms_all` | 5000000 | 0.95 | 1.663 | - | - | - | - | - / - |
| `agg_stats_filtered` | 312063 | 1.576 | 2.218 | - | - | - | - | - / - |

## Queries at 20000000 docs (107 splits)

| Query | Hits | Warm p50 ms | Warm p99 ms | Cold p50 ms | Cold max ms | Cold GETs | Cold KiB | Splits searched / pruned |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `term_rare` | 1347 | 1.163 | 2.51 | - | - | - | - | - / - |
| `term_mid` | 94268 | 0.874 | 1.458 | - | - | - | - | - / - |
| `term_common` | 7634171 | 1.171 | 1.611 | - | - | - | - | - / - |
| `and_2` | 13385 | 2.424 | 3.376 | - | - | - | - | - / - |
| `or_3` | 673179 | 4.178 | 20.818 | - | - | - | - | - / - |
| `phrase` | 805216 | 66.304 | 91.37 | - | - | - | - | - / - |
| `recent_errors` | 9273 | 0.998 | 1.569 | - | - | - | - | - / - |
| `recent_search` | 649 | 0.943 | 1.624 | - | - | - | - | - / - |
| `newest_10` | 20000000 | 9.534 | 15.827 | - | - | - | - | - / - |
| `count_filter` | 4996265 | 1.263 | 1.926 | - | - | - | - | - / - |
| `agg_terms_recent` | 137883 | 1.564 | 2.708 | - | - | - | - | - / - |
| `agg_terms_all` | 20000000 | 1.94 | 5.538 | - | - | - | - | - / - |
| `agg_stats_filtered` | 1251535 | 5.478 | 8.978 | - | - | - | - | - / - |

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
