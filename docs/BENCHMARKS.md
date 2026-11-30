# Benchmarks

First measurements of the single-node engine, taken 2026-11-30. Full reports
(Markdown and JSON, every query, every percentile) are in
[`bench/reports/`](../bench/reports).

## Read this first

- **One laptop.** 12 cores, 24 GB of memory, macOS. The load generator and
  the server run in the same process and share the cores.
- **No real bucket.** Data is on local disk. The "S3-like" runs add a
  simulated delay to every object-store request: median about 65 ms, 99th
  percentile about 150 ms, in line with published S3 figures. The simulation
  models round trips, not bandwidth. Nothing here has run against R2 or S3.
- **No Elasticsearch comparison yet.** These numbers say how RuskDB behaves
  as data grows, not how it compares. `ruskdb-bench --url` can drive
  Elasticsearch with the same load; that run has not been done.
- **Synthetic data.** Log-like documents of about 160 bytes with Zipf-distributed
  pseudo-words. Random words compress worse than real text, which inflates
  index size.
- **Closed-loop load.** Clients send the next request when the previous one
  returns, so tail latencies under overload are understated.

## Ingest

| Documents | Docs/s | MB/s of JSON | Ack latency p50 | Index size / source size |
|---:|---:|---:|---:|---:|
| 1M | 206,691 | 31.7 | 2.6 s | 0.95 |
| 5M | 231,866 | 35.6 | 2.5 s | 0.95 |
| 20M | 228,733 | 35.1 | 2.7 s | 0.93 |

32 clients, 20,000 documents per bulk request, default settings.

- **Throughput is flat from 1M to 20M documents.** Nothing in the write path
  depends on how much data already exists.
- **Acknowledgement is slow by design today.** A bulk request returns once
  its split is published, about 2.6 s here. The write-ahead log (roadmap M6)
  is what brings this down to one PUT.
- **The index is about as large as the source.** `_source` is stored with
  LZ4. Zstd and real text should both improve this; it is not good yet.
- **The whole 20M run made 101 PUTs.** Request cost on ingest is negligible.

## Warm query latency as data grows

Median latency in milliseconds with caches warm and no simulated delay.

| Query | 1M docs | 5M docs | 20M docs | Hits at 20M |
|---|---:|---:|---:|---:|
| One rare word, top 10 | 0.27 | 0.38 | 0.58 | 1,346 |
| One mid-frequency word, top 10 | 0.26 | 0.37 | 0.88 | 94,168 |
| Two words, both required | 0.43 | 0.63 | 4.1 | 13,393 |
| Errors in the newest 2% of time | 0.47 | 0.37 | 0.49 | 8,412 |
| Word search in the newest 2% of time | 0.28 | 0.29 | 0.28 | 604 |
| Per-service counts, newest 2% of time | 0.37 | 0.28 | 0.51 | 128,210 |
| One very common word, top 10 | 1.5 | 1.6 | 23 | 7,634,550 |
| Count where status is 500 or 503 | 0.83 | 0.87 | 12 | 4,995,949 |
| Per-service counts over everything | 0.84 | 0.91 | 13 | 20,000,000 |
| Ten newest documents | 3.0 | 3.2 | 58 | 20,000,000 |
| Phrase of the two commonest words | 16 | 16 | 287 | 805,294 |

Two groups:

- **Selective and time-bounded queries stay under 1 ms** as data grows 20
  times. Time-range pruning means a query over the newest 2% reads one split
  no matter how many exist.
- **Queries that touch every matching document grow linearly** with the
  number of matches. These are where efficiency is lost. Each has a known
  fix: stop early when sorting by time, allow approximate hit counts so
  top-k can skip (Elasticsearch caps exact counts at 10,000 by default for
  this reason), and cache per-split results.

The 5M column is flatter than 20M because it had 9 unmerged splits of about
550k documents each, searched in parallel; at 20M compaction had produced 4
splits of 5M documents.

## Throughput under mixed load

12 clients running all 13 queries round-robin.

| Documents | Queries/s | p50 | p99 |
|---:|---:|---:|---:|
| 1M | 2,849 | 1.7 ms | 30 ms |
| 5M | 643 | 11 ms | 105 ms |
| 20M | 139 | 19 ms | 806 ms |

Throughput falls 20 times as data grows 20 times, because the mix includes
the linear queries above (the phrase query alone takes 287 ms across four
cores at 20M). This is the limit to push on next, and it is CPU, not storage.

## Cold queries with S3-like latency

Caches emptied before every query; about 65 ms per object-store round trip.
5M documents in 9 splits.

| Query | Cold p50 | GETs | MiB fetched | Splits read / skipped |
|---|---:|---:|---:|---:|
| Per-service counts, newest 2% of time | 128 ms | 2 | 1.0 | 1 / 8 |
| Per-service counts over everything | 293 ms | 26 | 18.5 | 9 / 0 |
| Count where status is 500 or 503 | 302 ms | 27 | 17.9 | 9 / 0 |
| Ten newest documents | 399 ms | 36 | 27.5 | 9 / 0 |
| Errors in the newest 2% of time | 404 ms | 14 | 12.7 | 1 / 8 |
| One rare word, top 10 | 550 ms | 46 | 36.9 | 9 / 0 |
| Two words, both required | 565 ms | 55 | 45.9 | 9 / 0 |
| Three words, any | 717 ms | 63 | 53.9 | 9 / 0 |

- **Cold latency does not grow with the number of splits**: a rare-word
  search took 457 ms on 2 splits and 550 ms on 9, because splits are read in
  parallel.
- **It is bounded by the chain of dependent reads inside one split**, about 5
  for a term search with hits (open, term dictionary, postings, norms, then
  documents), after one manifest check. Quickwit reports a chain of 4 and about 150 ms. Fetching
  everything a query needs in one concurrent batch (roadmap M2) is the fix,
  and should bring a cold term search to 2 or 3 round trips.
- For reference, turbopuffer publishes a cold p50 of 874 ms and warm p50 of
  14 ms at 1M documents. Their figures are from production infrastructure
  and include vector search, so this is orientation, not a comparison.

## Three design choices, measured

### One segment per split

Tantivy writes one segment per indexing thread. A cold query pays a chain of
reads per segment, so RuskDB merges each split to one segment before upload.

| | Ingest docs/s | Cold rare-word search | GETs | MiB fetched |
|---|---:|---:|---:|---:|
| Several segments per split | 317,042 | 1,673 ms | 173 | 164 |
| One segment per split (default) | 209,793 | 550 ms | 46 | 37 |

5M documents, S3-like latency. The merge costs a third of ingest throughput
and makes cold queries 3 times faster with a quarter of the requests.
`--multi-segment-splits` reverses the choice for ingest-heavy workloads.

### Cache block size

| Block size | Cold rare-word search | GETs | MiB fetched | Mixed queries/s (warm) |
|---|---:|---:|---:|---:|
| 1 MiB (default) | 550 ms | 46 | 36.9 | 568 |
| 128 KiB | 516 ms | 46 | 10.2 | 355 |

Smaller blocks fetch 3.6 times fewer bytes for the same number of requests,
which matters on a real network (the simulation does not model bandwidth).
Warm throughput dropped, most likely because reads that span several blocks
are copied on every query. A cache that hands out large reads without
copying would remove that trade-off; until then the default stays at 1 MiB.

### Pipelined commits

Building and uploading a split used to block the indexer. Now the next
batch fills while up to two earlier ones upload. Ingest roughly doubled in
informal before-and-after runs, but those runs also differed in client
count, so there is no controlled number for this change.

## Bugs the tests and benchmarks found

- Date ranges were truncated to whole seconds and matched extra documents.
  Found by a test that compares search results with a brute-force scan.
- Shutdown deadlocked when a write was still waiting on its commit.
- The merge policy looped forever on a pathological split size.
- The first scaling run measured queries while compaction was still running.
  Force-merge now waits for in-flight compaction.

## What has not been measured

- A real R2 or S3 bucket, including R2 range-read latency from a deployment
  region.
- Elasticsearch or Quickwit on the same machine and data.
- Datasets larger than memory, where the block cache evicts.
- Ingest and search running at the same time.
- Real text (Rally `http_logs`, Wikipedia).
- More than one node.

## Reproducing

```bash
cargo run --release -p ruskdb-bench -- --steps 1000000,5000000,20000000 --clients 32 --label local-scale
```

```bash
cargo run --release -p ruskdb-bench -- --steps 1000000,5000000 --clients 32 --latency-ms 60 --cold-iters 3 --warm-iters 100 --label s3like-60ms
```

Add `--multi-segment-splits` or `--block-kb 128` for the comparison runs.
