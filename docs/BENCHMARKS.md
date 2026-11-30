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
- **The Elasticsearch comparison is on Elasticsearch's home ground**: one
  node, local disk, everything warm. See the next section. The other
  sections were measured natively on macOS and are not comparable with it.
- **Synthetic data.** Log-like documents of about 160 bytes with Zipf-distributed
  pseudo-words. Random words compress worse than real text, which inflates
  index size.
- **Closed-loop load.** Clients send the next request when the previous one
  returns, so tail latencies under overload are understated.

## RuskDB and Elasticsearch side by side

**Summary: Elasticsearch is faster today on most queries once the data is
past a few million documents. RuskDB is faster on selective queries at small
scale and about level on ingest.**

Setup, identical for both: the same Docker Linux VM (12 CPUs, 8 GB), one at
a time with the other stopped, data on a Docker volume, the same load
generator in a container beside it, the same documents and queries, exact
hit counts requested. Elasticsearch 9.2.1, 4 GB heap, one shard, no
replicas, request cache off. RuskDB with default settings and a 2 GB block
cache. RuskDB's block cache was warm, so the bucket design is not what is
being tested here.

### Ingest

| Documents | RuskDB docs/s | Elasticsearch docs/s | RuskDB index MiB | Elasticsearch index MiB |
|---:|---:|---:|---:|---:|
| 1M | 197,458 | 161,033 | 147 | 159 |
| 5M | 230,929 | 262,733 | 724 | 576 |
| 20M | 237,248 | 204,844 | 2,856 | 3,515 |

Level, within run-to-run variation. The acknowledgements mean different
things: RuskDB's means durable and searchable, Elasticsearch's means durable
and searchable within about a second. Elasticsearch's index size depends on
how far its background merges had got.

### Warm query latency (p50, ms)

| Query | RuskDB 1M | ES 1M | RuskDB 5M | ES 5M | RuskDB 20M | ES 20M |
|---|---:|---:|---:|---:|---:|---:|
| One rare word, top 10 | **0.36** | 2.4 | **0.77** | 0.96 | **1.0** | 1.2 |
| One mid-frequency word, top 10 | **0.36** | 1.6 | **0.67** | 0.90 | 1.4 | **0.87** |
| Two words, both required | **0.47** | 1.3 | 1.9 | **1.4** | 5.5 | **2.4** |
| Three words, any | **0.60** | 1.3 | 2.7 | **2.1** | 7.3 | **4.2** |
| One very common word, top 10 | 1.2 | 1.3 | 7.0 | **1.0** | 27 | **1.2** |
| Count where status is 500 or 503 | **0.63** | 0.76 | 3.7 | **0.60** | 13 | **1.3** |
| Per-service counts over everything | **0.66** | 1.1 | 4.0 | **0.95** | 14 | **1.9** |
| Latency stats for one service | **0.40** | 1.1 | 3.5 | **1.6** | 36 | **5.5** |
| Ten newest documents | 2.2 | 2.1 | 15 | **7.0** | 64 | **9.5** |
| Phrase of the two commonest words | 10 | **5.1** | 77 | **17** | 300 | **66** |

The three time-window queries are left out: the two runs ended up with
different time spans, so their windows held different numbers of documents.
At 20M RuskDB took about 7 ms on them against Elasticsearch's 1 ms, for the
range-filter reason below.

### Mixed-load throughput (12 clients)

| Documents | RuskDB queries/s | Elasticsearch queries/s |
|---:|---:|---:|
| 1M | 2,498 | 2,616 |
| 5M | 554 | 784 |
| 20M | 127 | 180 |

### Why Elasticsearch wins the broad queries

1. **It answers from index statistics.** Counting matches for a single term,
   a term set, or everything does not visit documents in Lucene: the term
   dictionary and the points index already hold the counts, and terms
   aggregations over everything use the same trick. RuskDB iterates every
   matching document. This explains the 10-20 times gaps on the count and
   aggregation rows, and it is the cheapest to close.
2. **It searches one shard on many cores.** Elasticsearch had 56 to 107
   segments and searches them concurrently. RuskDB's parallelism is per
   split, and after compaction there were 4 splits of one segment each, so a
   heavy query used 4 cores of 12. Single-segment splits were chosen to make
   cold queries cheap; this is the other side of that choice.
3. **Range filters use an index.** Lucene's points index finds a numeric or
   date range in logarithmic time. RuskDB scans the column of every split it
   cannot prune, about 6 ms for a 5M-document split.
4. **Sorting by a field can skip.** Lucene uses the points index to find the
   newest documents without reading the whole column.

Elasticsearch was also asked for exact hit counts here. With its default
(stop counting at 10,000) its top-10 queries would be faster still.

### What this comparison does not show

It does not test what RuskDB is designed for: data in a bucket at a fraction
of the storage cost, no replicas, search nodes that hold no state and can
scale to zero. It also does not test Elasticsearch on object storage
(searchable snapshots), which is the like-for-like architecture. What it
does show is that the engine underneath is not yet competitive on raw query
speed for broad queries, and why.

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
- Compaction ran out of memory at 20M documents in an 8 GB VM, because
  merges and uploads held whole splits in memory. Splits now stream through
  local files in both directions.

## What has not been measured

- A real R2 or S3 bucket, including R2 range-read latency from a deployment
  region.
- Quickwit on the same machine and data, and Elasticsearch searchable snapshots.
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
