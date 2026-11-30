# What existing systems teach us

A review of systems that already run search or storage engines on object
storage, and what RuskDB takes from each. Figures are from the linked primary
sources unless marked otherwise.

## Summary of design changes

| # | Lesson | Source | Status in RuskDB |
|---|---|---|---|
| 1 | Record the footer position in the manifest so a split opens in exactly one GET | Quickwit | Done |
| 2 | Revalidate the manifest with a GET for the next version, never a LIST per query | R2 pricing, SlateDB | Done |
| 3 | New key per manifest version; never a mutable pointer object | R2 limits | Done |
| 4 | Stop merging splits past a maturity size, to bound write amplification | Quickwit | Done |
| 5 | Keep ingest flowing while a split uploads; bound the backlog | OpenSearch, turbopuffer | Done (bounded in-flight commits) |
| 6 | Serve fresh data from a write-ahead log tail, so splits can be built every 10-60 s, not every second | turbopuffer, Elastic | Planned (M6) |
| 7 | One write-ahead-log object per node per interval, shared by all indexes | WarpStream, Elastic | Planned (M6) |
| 8 | One committer per index; compactors hand results to it | turbopuffer | Planned (M8); today commits are safe but may retry |
| 9 | Fence garbage collection against stalled writers | SlateDB, own analysis | Planned (M3), see below |
| 10 | Manifest as checkpoint plus delta log; metastore behind a trait | SlateDB, Quickwit, Husky | Planned (M3) |
| 11 | Search a first batch of splits, then prune the rest with the top-k threshold | Quickwit | Planned (M2) |
| 12 | Fetch all byte ranges a query needs concurrently before executing | Quickwit | Planned (M2) |
| 13 | Do not rebuild the vector index per split on every merge | turbopuffer | Design changed, see below |

## Quickwit

The closest design to ours: Tantivy, immutable splits on S3, stateless searchers.

- **Hotcache.** For a 15 GB, 10M-document split the hotcache is about 10 MB,
  under 0.1% of the split, and its position lives in the metastore.
  ([Quickwit 101](https://quickwit.io/blog/quickwit-101))
  We do the same; our test suite asserts that opening a split costs one request.
- **The cold path has a floor.** A cold search has "a critical chain of 4
  consecutive reads", about 150 ms on S3.
  ([S3 Express speculations](https://quickwit.io/blog/s3-express-speculations))
  Our current cold path is longer than that, because Tantivy's reads are
  synchronous and happen one after another. The fix is a warm-up phase that
  fetches every needed range concurrently.
- **Commit cadence.** Quickwit commits every 60 s and targets 10M documents
  per split. ([Index config](https://quickwit.io/docs/configuration/index-config))
  Committing every second, as our first design proposed, would create tens of
  thousands of splits per index per day.
- **Maturity.** Splits stop being merge candidates past a size or age, which
  bounds how often a document is rewritten. Our merge policy does this.
- **Metastore pain.** The file-backed metastore is single-writer and Postgres
  is recommended for distributed use.
  ([Metastore config](https://quickwit.io/docs/configuration/metastore-config))
- **Fan-out bursts.** A broad query over thousands of splits saturates S3.
  The proposed fix is progressive search: run about 20 splits, then prune.
  ([Issue 6210](https://github.com/quickwit-oss/quickwit/issues/6210))
- **Published scale.** 23 TB of JSON (6.1B documents) indexed to 8.4 TB at
  27 MB/s per indexer; search p90 of 0.5 to 2.6 s on S3.
  ([Benchmark](https://quickwit.io/blog/benchmarking-quickwit-engine-on-an-adversarial-dataset))

## turbopuffer

- **Write-ahead log on object storage.** Writes are group-committed to a log
  object, at most one per second per namespace, with p50 write latency of
  165 ms for 500 kB. Queries scan the unindexed log tail, so reads are
  consistent without waiting for indexing.
  ([Architecture](https://turbopuffer.com/docs/architecture))
- **Latency.** For 1M documents: cold p50 874 ms, warm p50 14 ms. They plan
  on about 100 ms per object-store round trip (S3 GET p50 63 ms, PUT p50 100 ms).
- **Contention on one object.** A queue stored as one file updated by
  compare-and-swap topped out near 1 write per second; they moved to a single
  broker that owns all commits.
  ([Object storage queue](https://turbopuffer.com/blog/object-storage-queue))
  This is why our manifest should have one committer per index.
- **Vector index.** A centroid hierarchy (SPFresh style) with 1-bit
  quantization, under 1% of vectors reranked, and cold round trips bounded by
  tree height. One index per shard, updated incrementally, not one per
  segment. ([ANN v3](https://turbopuffer.com/blog/ann-v3))
- **Filtered vector search.** Attribute indexes know which cluster each
  document is in, so the planner probes the nearest clusters that contain
  matches. ([Native filtering](https://turbopuffer.com/blog/native-filtering))

## Elasticsearch serverless and OpenSearch remote store

- One PUT per refresh per shard made object-store cost exceed hardware cost.
  Elastic now batches commits into one blob per node and lets the indexing
  node serve not-yet-uploaded segments to search nodes.
  ([Refresh costs](https://www.elastic.co/search-labs/blog/elasticsearch-refresh-costs-serverless))
- Searchable snapshots fetch 16 MB regions into a disk cache; uncached p99.9
  latency runs from seconds to minutes.
  ([Benchmark](https://www.elastic.co/search-labs/blog/searchable-snapshots-benchmark))
- OpenSearch throttles indexing when upload lag grows.
  ([Remote store](https://docs.opensearch.org/3.8/tuning-your-cluster/availability-and-recovery/remote-store/index/))

## SlateDB, WarpStream, Lance, Husky

- **SlateDB** uses the same manifest scheme as ours (one object per version,
  20-digit names, put-if-absent) and documents its costs: a LIST on startup
  and commit, and slow read-modify-write once the manifest reaches megabytes.
  It fences writers by claiming log slots with put-if-absent.
  ([Manifest RFC](https://github.com/slatedb/slatedb/blob/main/rfcs/0001-manifest.md))
- **WarpStream** writes one file per agent every 250 ms or 8 MiB, shared by
  all partitions, because a file per partition would cost about $50 a month
  per partition in PUTs.
  ([Write path](https://docs.warpstream.com/warpstream/overview/architecture/write-path))
- **Lance** names manifests so the newest sorts first and one LIST with a
  limit of 1 finds it.
- **Datadog Husky** reports an 80% hit rate on its per-fragment result cache
  and only 0.4% of fragment queries reaching blob storage, with metadata in
  FoundationDB.
  ([Husky query architecture](https://www.datadoghq.com/blog/engineering/husky-query-architecture/))

Every system at high scale ended up with metadata in a database or a
dedicated control plane. Ours stays in the bucket for now, behind an interface
narrow enough to swap.

## Cloudflare R2 and S3

- R2 supports atomic `If-None-Match` and `If-Match` on PutObject.
  ([Conditional operations](https://developers.cloudflare.com/r2/api/s3/conditional-operations/))
- R2 is strongly consistent for reads after writes and for LIST.
  ([Consistency](https://developers.cloudflare.com/r2/reference/consistency/))
- R2 allows 1 write per second to the same key.
  ([Limits](https://developers.cloudflare.com/r2/platform/limits/))
  A new key per manifest version avoids this limit.
- R2 Class A operations (PUT, LIST) cost $4.50 per million; Class B (GET)
  $0.36 per million; egress is free.
  ([Pricing](https://developers.cloudflare.com/r2/pricing/))
  A LIST per query would cost 12.5 times a GET, which is why manifest
  revalidation is a GET.
- S3 conditional writes can return 409 under concurrency and must be retried.
  ([Conditional writes](https://docs.aws.amazon.com/AmazonS3/latest/userguide/conditional-writes.html))
- No trustworthy published figure exists for R2 range-read latency. It has to
  be measured from the deployment region before cold-latency targets are set.

## A correctness hazard to design out

Garbage-collecting old manifest versions can break put-if-absent fencing:

1. A writer reads version N and stalls.
2. Other writers advance to N+5; garbage collection deletes versions up to N+3.
3. The stalled writer wakes and writes N+1. The key is free again, so the
   write succeeds, and the writer acknowledges data no reader will ever see,
   because readers take the highest version.

Manifest garbage collection is not implemented yet, so the hazard is not
live. When it is added (M3) it will delete in ascending order only, and a
writer will confirm after its commit that its base version still exists.

## Changes to the vector design

The first design built a clustered vector index inside every split and
rebuilt it at every merge. Two problems: query cost grows with the number of
splits times the clusters probed, and k-means is retrained again and again.
The revised plan builds vector indexes only for mature splits, brute-forces
the small fresh ones, and adds filter-aware cluster selection. A single
incrementally updated index per shard, as turbopuffer does, is the
longer-term option.

## Benchmarks worth comparing against

| Benchmark | What it measures | Notes |
|---|---|---|
| Rally `http_logs` | 247M documents, 33 GB; indexing and query latency | Non-commercial licence |
| Rally `geonames`, `so`, `nyc_taxis` | Text-heavy and aggregation workloads | |
| search-benchmark-game | Warm single-thread query latency, Tantivy against Lucene | Engine-level only |
| VectorDBBench, ann-benchmarks | Recall against throughput for vector search | For M5 |

No published Elasticsearch figure for documents per second on `http_logs`
could be verified, so comparisons need Elasticsearch run on the same machine
with the same data, which `ruskdb-bench --url` supports.
