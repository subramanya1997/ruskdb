# Benchmarks

Measurements of the single-node engine, taken 2026-11-30. Full reports
(Markdown and JSON, every query, every percentile) are in
[`bench/reports/`](../bench/reports).

## Read this first

- **One laptop.** 12 cores, 24 GB of memory, macOS. The load generator and
  the server share the cores.
- **Mostly no real bucket.** Except in the R2 section, data is on local
  disk. The "S3-like" runs add a simulated delay to every object-store
  request: median about 65 ms, 99th percentile about 150 ms, in line with
  published S3 figures. The simulation models round trips, not bandwidth.
- **Synthetic data.** Log-like documents of about 160 bytes with
  Zipf-distributed pseudo-words. Random words compress worse than real text.
- **Closed-loop load.** Clients send the next request when the previous one
  returns, so tail latencies under overload are understated.
- **Single runs.** Each configuration ran once. Differences of 10-20% are
  within what a rerun can change, especially where compaction timing differs.

## Second round: local split copies, cached statistics, capped counts

Measured 2026-11-30 on the same laptop, natively, before and after this
round of engine work. 20M documents, warm, p50 in milliseconds.

| Query | Before | After, exact counts | After, default counts |
|---|---:|---:|---:|
| One rare word, top 10 | 0.76 | 0.33 | 0.35 |
| One mid-frequency word, top 10 | 0.72 | 0.34 | 0.35 |
| One very common word, top 10 | 0.88 | 0.42 | 0.41 |
| Two words, both required | 1.40 | 0.84 | 0.80 |
| Three words, any | 1.98 | 1.13 | 0.65 |
| Phrase of the two commonest words | 43.5 | 43.2 | 12.9 |
| Errors in the newest 2% of time | 0.38 | 0.26 | 0.28 |
| Word search in the newest 2% of time | 0.23 | 0.19 | 0.18 |
| Ten newest documents | 1.00 | 0.59 | 0.58 |
| Count where status is 500 or 503 | 0.34 | 0.29 | 0.28 |
| Per-service counts, newest 2% of time | 0.26 | 0.20 | 0.28 |
| Per-service counts over everything | 0.60 | 0.51 | 0.67 |
| Latency stats for one service | 2.52 | 1.04 | 1.01 |
| Mixed load, 12 clients, queries/s | 308 | 326 | 987 |

"Default counts" means hit totals are exact up to 10,000 and "at least
10,000" beyond, which is what Elasticsearch does unless asked otherwise and
what RuskDB now does over HTTP. "Exact counts" sends
`"track_total_hits": true`, as every earlier table in this document did.

What changed:

1. **Splits on local disk, memory-mapped.** A read is a memory access: no
   cache lookup, no copy across block boundaries, no hop onto the async
   runtime. The node keeps the file of every split it builds, so nothing
   is downloaded after an upload, and compaction reads its inputs locally.
2. **Term statistics remembered per split.** Scoring a term looked it up
   in every segment's dictionary, finding its postings looked it up again,
   and counting its matches a third time. A split never changes, so the
   first and third answers are kept. One lookup per segment remains.
3. **Counting stops at the limit**, shared across the splits of a request,
   where counting is work of its own (unions of words, prefixes, phrases).
   Counts that are free (everything, one term, a set of values) stay exact.
4. **Phrase top hits skip position checks.** A document's phrase score is
   bounded by the frequency of its rarest word, known before any position
   is decoded. Documents that cannot reach the top k are passed over. With
   an exact count every candidate is still checked, which is why that
   column did not move.
5. **Hits are loaded in one step** when their splits are local, instead of
   one task per document.

Read with care:

- **Single runs, and the splits differ.** Background compaction finished
  at different points, so "before" searched 13 splits and the "after" runs
  6 and 4. Fewer splits means fewer task hand-offs, which favours "after".
  At 5M documents both had 8 splits, and the same queries improved by 1.2
  to 2.4 times (single words 0.27-0.31 to 0.18-0.22 ms; latency stats 0.61
  to 0.25 ms); the phrase and "ten newest" did not move there.
- **Not re-measured against Elasticsearch.** The side-by-side section below
  predates this round and used exact counts in a Docker VM. Elasticsearch
  with its default counts would also be faster than the figures there.
- **Ingest varied more between runs than any change could explain**:
  160,000 to 255,000 documents per second at the 20M step across six runs
  made during this work, against 145,000 in the one baseline run. Compaction now
  takes one core while documents arrive, but these numbers do not prove a
  gain.
- **Cold queries are unchanged**: 250 to 600 ms with simulated S3 latency
  at 20M documents, as before. Requests for the same block are now shared,
  which did not visibly lower the number of GETs in this workload.
- **Queries that are still slow**, timed by hand on the 20M index: a phrase
  of the two commonest words takes 13 ms even without counting, all of it
  intersecting two posting lists of 7.6M documents each; any of the three
  commonest words takes 26 ms; a prefix search (`match_bool_prefix`) on a
  common word and a short prefix takes 16 ms.

## RuskDB and Elasticsearch side by side

**Summary: on warm queries the two are now close. At 20M documents RuskDB is
faster on 8 of 13 queries, level on 1, and slower on 4 (by 1.2 to 2.3
times). Elasticsearch ingests 15-20% faster. Before the work described
below, Elasticsearch was 4 to 20 times faster on broad queries.**

Setup, identical for both: the same Docker Linux VM (12 CPUs, 8 GB), one at
a time, data on a Docker volume, the same load generator in a container, the
same documents and queries, exact hit counts requested. Elasticsearch 9.2.1,
4 GB heap, one shard, no replicas, request cache off. RuskDB with default
settings and a 2 GB block cache, warm. The Elasticsearch numbers are from one
run earlier the same day; the RuskDB run was repeated after the engine work.

This is Elasticsearch's home ground: one node, local disk, everything warm.
It does not test what RuskDB is designed for (data in a bucket, no replicas,
stateless search nodes), nor Elasticsearch on object storage.

### Warm query latency at 20M documents (p50, ms)

| Query | RuskDB before | RuskDB now | Elasticsearch | Now vs Elasticsearch |
|---|---:|---:|---:|---|
| Ten newest documents | 64 | **1.3** | 9.5 | 7.1x faster |
| Per-service counts, newest 2% of time | 6.4 | **0.66** | 1.6 | 2.4x faster |
| Word search in the newest 2% of time | 6.6 | **0.52** | 0.94 | 1.8x faster |
| Count where status is 500 or 503 | 13 | **0.76** | 1.3 | 1.7x faster |
| Per-service counts over everything | 14 | **1.3** | 1.9 | 1.5x faster |
| Latency stats for one service | 36 | **3.8** | 5.5 | 1.4x faster |
| Errors in the newest 2% of time | 7.0 | **0.71** | 1.0 | 1.4x faster |
| Three words, any | 7.3 | **3.3** | 4.2 | 1.3x faster |
| Phrase of the two commonest words | 300 | 66 | 66 | level |
| Two words, both required | 5.5 | 2.9 | **2.4** | 1.2x slower |
| One rare word, top 10 | 1.0 | 2.1 | **1.2** | 1.8x slower |
| One very common word, top 10 | 27 | 2.5 | **1.2** | 2.2x slower |
| One mid-frequency word, top 10 | 1.4 | 2.0 | **0.87** | 2.3x slower |

The three time-window rows are indicative only: the runs ended with
different time spans, so their windows held different numbers of documents.

At 1M documents RuskDB is faster on 12 of 13 queries (1.6 to 5 times). At 5M
it is faster on 7 and level on 5. The phrase query is the exception at both
sizes (1.5 and 2 times slower).

### Mixed-load throughput (12 clients, queries per second)

| Documents | RuskDB before | RuskDB now | Elasticsearch |
|---:|---:|---:|---:|
| 1M | 2,498 | 2,621 | 2,616 |
| 5M | 554 | 670 | 784 |
| 20M | 127 | 194 | 180 |

### Ingest

| Documents | RuskDB docs/s | Elasticsearch docs/s | RuskDB index MiB | Elasticsearch index MiB |
|---:|---:|---:|---:|---:|
| 1M | 143,558 | 161,033 | 148 | 159 |
| 5M | 206,305 | 262,733 | 730 | 576 |
| 20M | 171,392 | 204,844 | 2,894 | 3,515 |

Elasticsearch is ahead. RuskDB's first version was level with it (197k,
231k, 237k); the new compaction runs merges two at a time and competes with
ingest for cores. The acknowledgements also mean different things: RuskDB's
means durable and searchable, Elasticsearch's means durable and searchable
within about a second.

### What closed the gap

1. **Counts from index statistics.** Totals for everything, for one term,
   and for a set of terms on a field known to be single-valued come from the
   manifest and the term dictionaries, without visiting documents. Each
   split records which fields ever held several values.
2. **Top hits collected on their own**, so Tantivy can skip posting blocks
   that cannot reach the current k-th score. The engine picks one pass or
   two per query shape, because counting separately only pays when the
   count is free or the top hits skip most of the work.
3. **Sorts that skip.** Sorting by a number or date visits segments
   best-first and never opens one whose range cannot beat the k-th value.
   "Newest N" over everything reads only the newest split.
4. **Terms aggregations over everything** read the term dictionaries.
5. **Every core on one split.** Compaction keeps segments near 1M documents
   instead of merging to one huge segment, and a split's segments are
   searched in parallel on a shared pool. Segments also keep narrow time
   ranges, so range filters skip most of them.

### Where Elasticsearch is still ahead, and why

As measured in that run. The second round above halved single-term latency
natively and added capped counts; the comparison has not been repeated.

- **Single-term searches at 20M (about 2x).** The likely cause, not yet
  profiled: RuskDB's term dictionary is a block-compressed table chosen for
  cheap range reads from a bucket, every lookup decompresses a block, and a
  query looks a term up several times per segment. Caching term lookups per
  split, or fewer and larger segments, should narrow this.
- **Ingest (15-20%).** Compaction needs to yield to ingest.
- **Phrase queries on small data.**
- Elasticsearch was asked for exact hit counts. With its default (stop
  counting at 10,000) its top-10 queries would be faster still; RuskDB does
  not have approximate counts yet.

## Cold queries with S3-like latency

Caches emptied before every query; about 65 ms per object-store round trip.
Measured natively.

| Query | 1M docs | 5M docs | 20M docs | GETs at 20M |
|---|---:|---:|---:|---:|
| Per-service counts, newest 2% of time | 255 ms | 122 ms | 238 ms | 3 |
| Per-service counts over everything | 201 ms | 175 ms | 202 ms | 21 |
| Count where status is 500 or 503 | 271 ms | 299 ms | 272 ms | 89 |
| Ten newest documents | 356 ms | 289 ms | 352 ms | 13 |
| Errors in the newest 2% of time | 432 ms | 435 ms | 424 ms | 15 |
| One rare word, top 10 | 357 ms | 462 ms | 457 ms | 65 |
| Two words, both required | 374 ms | 461 ms | 471 ms | 99 |
| Three words, any | 371 ms | 475 ms | 437 ms | 133 |
| Phrase of the two commonest words | 450 ms | 514 ms | 549 ms | 133 |

- **Cold latency is flat from 1M to 20M documents**, about 200 to 550 ms. A
  cold query is a fixed number of round trips deep (manifest check, split
  open, terms, postings, documents) however much data there is.
- **This needed a warm-up step.** Tantivy reads term statistics one segment
  at a time, so the first multi-segment version took 1.2 s cold at 20M.
  RuskDB now fetches every term's dictionary entry, postings and norms for
  all segments at once before the query runs.
- **The number of requests grows with data** (65 GETs for a term search at
  20M), because more segments are read. That is cost, not latency: on R2 a
  million GETs cost $0.36.
- For orientation only: turbopuffer publishes a cold p50 of 874 ms and warm
  p50 of 14 ms at 1M documents, and Quickwit about 150 ms for a cold
  search's chain of reads on S3. Different systems, hardware and workloads.

## Real Cloudflare R2, from a laptop

RuskDB on this laptop over a home connection, data in an R2 bucket. This is
the worst placement for the node (far from the bucket, slow uplink), so it
shows that the engine works on R2 and what the network costs, not what a
node deployed near the bucket would do.

**Correctness.** A conformance test (`crates/ruskdb-storage/tests/remote.rs`)
passes: put-if-absent admits exactly one of 16 racing writers, reads see
writes immediately, listings are ordered, multipart upload and ranged reads
round-trip.

**Request latency from here** (p50 / p90):

| Request | Latency |
|---|---:|
| GET, 4 KiB range | 174 / 208 ms |
| GET, 1 MiB range | 201 / 232 ms |
| GET, missing key | 157 / 186 ms |
| PUT, 2 KiB, if-absent | 367 / 400 ms |
| 32 GETs at once | 432 ms in total |

That is about 2.7 times the 65 ms the simulated runs assumed.

**1M documents:**

| | Local disk | R2 from laptop |
|---|---:|---:|
| Ingest, docs/s | 179,894 | 23,664 |
| Acknowledgement latency p50 | 2.9 s | 25 s |
| Warm queries (all 13) | 0.2-16 ms | 0.2-16 ms |
| Warm mixed load, queries/s | 2,897 | 2,997 |
| Cold query p50 | - | 0.36-1.3 s |

- **Warm queries do not touch the bucket**, so they are as fast as on local
  disk.
- **Ingest is limited by upload bandwidth** here (146 MiB of splits at about
  3.5 MiB/s), and a write is acknowledged only after its split is uploaded.
  The write-ahead log and a node placed near the bucket both address this.
- **Cold queries take 0.4 to 1.3 s**, four to nine round trips at 160-200 ms
  each.
- **Smaller cache blocks matter on a real network.** 128 KiB blocks fetched
  3 MiB for a term search against 20 MiB with 1 MiB blocks, with fewer
  requests and similar latency.

## Query latency with data in R2 and the cache preloaded

The server (`ruskdb serve`) on this laptop, 1M documents stored in R2, API
keys on, measured over HTTP. The node downloads every live split into its
block cache in the background and refreshes manifests there too, so no query
waits on the bucket.

| Query | p50 | p99 |
|---|---:|---:|
| Per-service counts over everything | 0.12 ms | 0.27 ms |
| Count where status is 500 or 503 | 0.19 ms | 0.35 ms |
| One word, top 10 (rare / mid / common) | 0.28-0.32 ms | 0.47-0.90 ms |
| Word search in the newest 2% of time | 0.31 ms | 0.38 ms |
| Two words, both required | 0.44 ms | 0.67 ms |
| Three words, any | 0.59 ms | 0.78 ms |
| Ten newest documents | 1.7 ms | 1.9 ms |
| Phrase of the two commonest words | 16 ms | 17 ms |
| Completions for a prefix | 0.26 ms | 0.59 ms |
| Completions plus spelling correction | 2.1-3.5 ms | 2.5-4.0 ms |
| Typo-tolerant word search | 1.3 ms | 1.8 ms |

- 12 of the 13 benchmark queries are under 2 ms at p99; the phrase of the
  two most common words (40,000 matches) is the exception.
- After a restart the node reloaded the 146 MiB index from R2 in about 6 s,
  and the first queries after that made no storage requests.
- Before the preload finishes, and for any index larger than the cache,
  queries are cold and take the 0.4-1.3 s shown above. A disk cache tier is
  the fix for indexes larger than memory.
- The first suggestion on a field after its data changes builds the
  vocabulary (9 ms for 20,000 terms here).
- These are at 1M documents. At 20M, local-disk numbers above show most
  queries at 1-3 ms and the phrase query at 66 ms.

## Hosted on Cloudflare Containers

One node on a `standard-2` instance (1 vCPU, 6 GiB), data in R2, reached
through a Worker; 200,000 documents; client on a laptop.

| | Measured |
|---|---:|
| Container cold start (first request) | 6.7 s |
| Bulk ingest | 6,340 docs/s |
| Single write, acknowledged | 1.8 s |
| Engine time: word search, aggregation, suggestions | 0-1 ms |
| Engine time: typo-tolerant search, corrections | 2-3 ms |
| Engine time: ten newest, phrase | 7-13 ms |
| Storage requests made by those queries | 0 (1 for the phrase) |
| Round trip from the laptop, connection reused | 68-89 ms |

- **Engine time is in the 0-13 ms range on one small core**, with no bucket
  reads on the query path.
- **The round trip is network**: laptop to Cloudflare to the container and
  back. A caller in the same region, or logic moved into the Worker, is what
  would shorten it; the engine is not the bottleneck.
- **Ingest is CPU-bound here** (one vCPU builds the index). A single write
  waits about a second for the commit interval plus the uploads.
- An earlier run stopped at 140,000 documents on an item error that the
  benchmark did not record; the rerun completed. The cause is unknown.

## Scaling behaviour

Native run, warm, 32 ingest clients.

| | 1M docs | 5M docs | 20M docs |
|---|---:|---:|---:|
| Ingest, docs/s | 179,894 | 210,495 | 210,494 |
| Index size / source size | 0.95 | 0.95 | 0.93 |
| Rare-word search p50 | 0.30 ms | 0.46 ms | 0.92 ms |
| Search in newest 2% of time p50 | 0.34 ms | 0.32 ms | 0.36 ms |
| Ten newest documents p50 | 1.6 ms | 0.89 ms | 1.3 ms |
| Common-word search p50 | 0.37 ms | 0.49 ms | 1.0 ms |
| Phrase of two commonest words p50 | 16 ms | 18 ms | 69 ms |
| Mixed load, queries/s | 2,897 | 693 | 198 |

- **Ingest is flat.** Nothing in the write path depends on existing data.
- **Acknowledgement is slow by design today**, about 2.5 to 3.5 s in these
  runs: a bulk request returns once its split is published. The write-ahead
  log (roadmap M6) fixes this.
- **Every query except the phrase stays near or under 1 ms** at 20 times the
  data. In the first version, sorts, counts and common-word searches grew
  linearly (58 ms, 12 ms and 23 ms at 20M).
- **Mixed throughput still falls** as data grows, because the mix includes
  the phrase query, whose cost is proportional to its 800,000 matches.
- **The index is about as large as the source.** `_source` is stored with
  LZ4; zstd and real text should both improve this.

## Design choices, measured

- **Segment size inside a split.** One segment per split made cold queries
  cheap (a chain of reads per segment) but left 8 of 12 cores idle on a
  heavy query. Segments near 1M documents, searched in parallel with
  warm-up, give both: cold latency stayed flat and broad queries got
  several times faster.
- **One segment per fresh split.** Merging a fresh split's segments before
  upload cost about a third of ingest throughput and cut cold requests by a
  factor of four when measured on the first version. Still the default;
  `--multi-segment-splits` reverses it. Worth re-measuring now that
  warm-up exists.
- **Cache block size.** 128 KiB blocks fetched 3.6 times fewer bytes than
  1 MiB blocks for the same number of requests, but lowered warm throughput,
  most likely because reads spanning several blocks are copied each time.
  The default stays at 1 MiB until large reads can be served without copying.

## Bugs the tests and benchmarks found

- Date ranges were truncated to whole seconds and matched extra documents.
  Found by a test that compares search results with a brute-force scan.
- Shutdown deadlocked when a write was still waiting on its commit.
- The merge policy looped forever on a pathological split size.
- Compaction ran out of memory at 20M documents in an 8 GB VM. Splits now
  stream through local files in both directions.
- The split writer fsynced a scratch file, which on macOS cut ingest by a
  third at 20M documents.
- An early benchmark measured queries while compaction was still running.

## What has not been measured

- Elasticsearch against the current build, with exact and with default
  hit counts.
- An index larger than the disk tier, where older splits are read through
  the block cache.
- A node running near the bucket (the R2 test ran from a laptop), and S3.
- Quickwit on the same machine and data, and Elasticsearch searchable
  snapshots (its object-storage mode).
- Datasets larger than memory, where the block cache evicts.
- Ingest and search running at the same time.
- Real text (Rally `http_logs`, Wikipedia).
- More than one node.
- Repeated runs, to put error bars on any of the above.

## Reproducing

```bash
cargo run --release -p ruskdb-bench -- --steps 1000000,5000000,20000000 --clients 32 --label local-scale
```

```bash
cargo run --release -p ruskdb-bench -- --steps 1000000,5000000,20000000 --clients 32 --latency-ms 60 --cold-iters 3 --warm-iters 100 --label s3like-60ms
```

```bash
cargo run --release -p ruskdb-bench -- --url http://localhost:9200 --steps 1000000,5000000,20000000 --clients 32 --label elasticsearch
```

```bash
cargo run --release -p ruskdb-bench -- --steps 20000000 --clients 32 --default-totals --cold-iters 0 --label default-totals
```

Reports for the second round: `base-before` (before), `v3-local-exact`,
`v3-local-default-totals` and `v3-s3like-60ms` (cold queries).

Reports in `bench/reports/`: `docker-ruskdb-v2` and `docker-elasticsearch`
are the side-by-side runs; `docker-ruskdb` is RuskDB before the engine work;
`s3like-60ms-v2` is the current cold and scaling run. The remaining files
are from the first version of the engine.


## Many complex queries on few cores

Product catalogue, 325,436 documents, the full analyzed mapping (61 fields,
90 sub-fields, 24 analyzers), one split. 194 different requests of ten kinds
(text across fields with filters, three facets and highlighting; the same
with typo tolerance; a template with boosts, phrases, part numbers and typos;
stemming and synonyms; prefixes; phrases with slop; filters with a sort;
facets over everything; a range with stats), each returning six fields of
ten hits.

Measured with `loadtest` on the same laptop as the node, which was limited
with `--search-threads` and `TOKIO_WORKER_THREADS`. The load is open: a
request is due at a fixed time and its latency counts from then. The sender's
timer adds up to about 1 ms to every figure.

| Cores | Rate | Response cache | p50 | p95 | p99 | CPU used |
|---:|---:|---|---:|---:|---:|---:|
| 2 | 1,000/s | off | 2.0-2.4 ms | 4.6-5.0 ms | 6.6-7.0 ms | 1.25 cores |
| 4 | 2,000/s | off | 2.1 ms | 4.4 ms | 6.7 ms | 2.6 cores |
| 2 | 1,000/s | on, every request repeats | 1.5 ms | 3.7 ms | 7.1 ms | 0.18 cores |

Most a node can answer, response cache off: 847/s on one core, 1,674/s on
two, 3,142/s on four. At the start of this work it was 384/s on one core.

Not under 5 ms at the median: a range filter matching 283,747 documents with
stats and a facet (about 6.5 ms). At p95 the template with boosts, phrases
and typos is about 7 ms.

Caveats: one machine, client and server together; the cores are a thread
limit, not a separate small machine; the cached row repeats 194 requests, so
it shows the best case; one run of 15 s per row, except the first row, which
is three.
