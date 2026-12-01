# Benchmark: v3-local-default-totals

- Target: in-process ruskdb, 0 ms simulated latency
- Machine: 12 cores (load generator and server share them)
- Ingest: 32 clients x 20000 docs per bulk, commit interval 1000 ms
- Cache: 2048 MiB in 1024 KiB blocks; local split copies up to 16384 MiB
- Hit counts: engine default (stop at 10,000)
- Queries: 0 cold and 200 warm runs each; throughput with 12 clients for 5 s

## Ingest and index size

| Docs (total) | Step docs/s | Step MB/s | Bulk p50 ms | Bulk p99 ms | Splits before merge | Splits | Index MiB | Index / source | Merge s |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 20000000 | 255053 | 39.15 | 2308.816 | 5562.946 | 13 | 4 | 2886.72 | 0.94 | 6.83 |

## Mixed-query throughput

| Docs | Clients | QPS | p50 ms | p95 ms | p99 ms |
|---:|---:|---:|---:|---:|---:|
| 20000000 | 12 | 987 | 7.014 | 40.656 | 62.719 |

## Queries at 20000000 docs (4 splits)

| Query | Hits | Warm p50 ms | Warm p99 ms | Cold p50 ms | Cold max ms | Cold GETs | Cold KiB | Splits searched / pruned |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `term_rare` | 1308 | 0.346 | 0.451 | - | - | - | - | 4 / 0 |
| `term_mid` | 95031 | 0.345 | 0.506 | - | - | - | - | 4 / 0 |
| `term_common` | 7636263 | 0.407 | 0.554 | - | - | - | - | 4 / 0 |
| `and_2` | 13256 | 0.797 | 1.065 | - | - | - | - | 4 / 0 |
| `or_3` | 10000 | 0.648 | 0.877 | - | - | - | - | 4 / 0 |
| `phrase` | 10000 | 12.879 | 18.203 | - | - | - | - | 4 / 0 |
| `recent_errors` | 6726 | 0.281 | 0.374 | - | - | - | - | 1 / 3 |
| `recent_search` | 490 | 0.176 | 0.229 | - | - | - | - | 1 / 3 |
| `newest_10` | 20000000 | 0.582 | 0.703 | - | - | - | - | 1 / 3 |
| `count_filter` | 4995290 | 0.276 | 0.387 | - | - | - | - | 4 / 0 |
| `agg_terms_recent` | 100559 | 0.284 | 0.366 | - | - | - | - | 1 / 3 |
| `agg_terms_all` | 20000000 | 0.67 | 0.983 | - | - | - | - | 4 / 0 |
| `agg_stats_filtered` | 1248066 | 1.012 | 1.697 | - | - | - | - | 4 / 0 |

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
  "cache_hit_blocks": 0,
  "cache_miss_blocks": 0,
  "deletes": 0,
  "get_bytes": 0,
  "gets": 68,
  "lists": 14,
  "put_bytes": 7888123393,
  "puts": 73
}
```
