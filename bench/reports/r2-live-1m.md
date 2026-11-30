# Benchmark: r2-live-1m

- Target: http://127.0.0.1:9200
- Machine: 12 cores (load generator and server share them)
- Ingest: 32 clients x 20000 docs per bulk, commit interval 1000 ms
- Cache: 2048 MiB in 1024 KiB blocks
- Queries: 0 cold and 200 warm runs each; throughput with 12 clients for 5 s

## Ingest and index size

| Docs (total) | Step docs/s | Step MB/s | Bulk p50 ms | Bulk p99 ms | Splits before merge | Splits | Index MiB | Index / source | Merge s |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1000000 | 10195 | 1.57 | 63056.291 | 63218.938 | 2 | 2 | 145.79 | 0.95 | 2.24 |

## Mixed-query throughput

| Docs | Clients | QPS | p50 ms | p95 ms | p99 ms |
|---:|---:|---:|---:|---:|---:|
| 1000000 | 12 | 3350 | 1.191 | 21.562 | 32.986 |

## Queries at 1000000 docs (2 splits)

| Query | Hits | Warm p50 ms | Warm p99 ms | Cold p50 ms | Cold max ms | Cold GETs | Cold KiB | Splits searched / pruned |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `term_rare` | 63 | 0.313 | 0.9 | - | - | - | - | 2 / 0 |
| `term_mid` | 4773 | 0.276 | 0.467 | - | - | - | - | 2 / 0 |
| `term_common` | 382011 | 0.322 | 0.525 | - | - | - | - | 2 / 0 |
| `and_2` | 687 | 0.439 | 0.665 | - | - | - | - | 2 / 0 |
| `or_3` | 34108 | 0.588 | 0.78 | - | - | - | - | 2 / 0 |
| `phrase` | 40137 | 15.753 | 16.539 | - | - | - | - | 2 / 0 |
| `recent_errors` | 661 | 0.518 | 0.645 | - | - | - | - | 1 / 1 |
| `recent_search` | 42 | 0.311 | 0.379 | - | - | - | - | 1 / 1 |
| `newest_10` | 1000000 | 1.681 | 1.914 | - | - | - | - | 1 / 1 |
| `count_filter` | 249863 | 0.187 | 0.349 | - | - | - | - | 2 / 0 |
| `agg_terms_recent` | 10414 | 0.365 | 0.536 | - | - | - | - | 1 / 1 |
| `agg_terms_all` | 1000000 | 0.118 | 0.272 | - | - | - | - | 2 / 0 |
| `agg_stats_filtered` | 62217 | 0.33 | 0.629 | - | - | - | - | 2 / 0 |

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
  "cache_hit_blocks": 217687,
  "cache_miss_blocks": 151,
  "deletes": 0,
  "get_bytes": 156893358,
  "gets": 60,
  "lists": 4,
  "put_bytes": 152877067,
  "puts": 5
}
```
