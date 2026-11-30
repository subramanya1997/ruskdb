# Benchmark: cloudflare-200k

- Target: https://<worker>.workers.dev
- Machine: 12 cores (load generator and server share them)
- Ingest: 4 clients x 5000 docs per bulk, commit interval 1000 ms
- Cache: 2048 MiB in 1024 KiB blocks
- Queries: 0 cold and 60 warm runs each; throughput with 4 clients for 5 s

## Ingest and index size

| Docs (total) | Step docs/s | Step MB/s | Bulk p50 ms | Bulk p99 ms | Splits before merge | Splits | Index MiB | Index / source | Merge s |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 200000 | 6340 | 0.97 | 3102.62 | 3716.823 | 10 | 1 | 29.17 | 0.95 | 7.13 |

## Mixed-query throughput

| Docs | Clients | QPS | p50 ms | p95 ms | p99 ms |
|---:|---:|---:|---:|---:|---:|
| 200000 | 4 | 47 | 73.838 | 153.994 | 225.223 |

## Queries at 200000 docs (1 splits)

| Query | Hits | Warm p50 ms | Warm p99 ms | Cold p50 ms | Cold max ms | Cold GETs | Cold KiB | Splits searched / pruned |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `term_rare` | 11 | 77.637 | 223.376 | - | - | - | - | 1 / 0 |
| `term_mid` | 935 | 70.025 | 153.481 | - | - | - | - | 1 / 0 |
| `term_common` | 76266 | 70.814 | 153.639 | - | - | - | - | 1 / 0 |
| `and_2` | 174 | 77.645 | 166.512 | - | - | - | - | 1 / 0 |
| `or_3` | 6774 | 67.81 | 148.302 | - | - | - | - | 1 / 0 |
| `phrase` | 7992 | 89.245 | 188.263 | - | - | - | - | 1 / 0 |
| `recent_errors` | 207 | 79.219 | 159.695 | - | - | - | - | 1 / 0 |
| `recent_search` | 13 | 80.529 | 170.68 | - | - | - | - | 1 / 0 |
| `newest_10` | 200000 | 84.894 | 167.452 | - | - | - | - | 1 / 0 |
| `count_filter` | 50330 | 75.801 | 167.542 | - | - | - | - | 1 / 0 |
| `agg_terms_recent` | 2917 | 81.722 | 160.484 | - | - | - | - | 1 / 0 |
| `agg_terms_all` | 200000 | 71.335 | 171.605 | - | - | - | - | 1 / 0 |
| `agg_stats_filtered` | 12367 | 74.293 | 177.367 | - | - | - | - | 1 / 0 |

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
  "cache_hit_blocks": 6986,
  "cache_miss_blocks": 103,
  "deletes": 17,
  "get_bytes": 120675635,
  "gets": 200,
  "lists": 16,
  "put_bytes": 84611833,
  "puts": 40
}
```
