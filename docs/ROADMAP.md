# RuskDB roadmap

Each milestone ends in something runnable and measured. See
[ARCHITECTURE.md](ARCHITECTURE.md) for the design these refer to.

## M0: Skeleton (done)

- [x] Cargo workspace, crate boundaries, `ruskdb serve` answering `GET /`
- [x] Architecture and roadmap

## M1: Single-node vertical slice

Goal: index documents and search them, with the bucket as the only state.

- [ ] `ruskdb-common`: mapping types (text, keyword, long, double, boolean, date), error type, config
- [ ] `ruskdb-storage`: `object_store` wrapper for local filesystem, S3, and R2; range reads
- [ ] `ruskdb-metastore`: versioned manifest, put-if-absent commit, retry on conflict
- [ ] `ruskdb-split`: bundle format with footer and room for non-Tantivy files; tantivy `Directory` over range reads
- [ ] `ruskdb-ingest`: group commit, build split, upload, publish; ack after publish
- [ ] `ruskdb-search`: `match`, `term`, `range`, `bool`, `match_all`; top-k merge across splits
- [ ] `ruskdb-server`: create/delete index, `_bulk`, `_doc`, `_search`, `_count`
- [ ] Integration tests against local filesystem and MinIO
- [ ] Benchmark harness: ingest throughput, query latency (cold and warm), requests per query, against Elasticsearch on the same dataset

## M2: Cold-read performance

Goal: a cold query on a large index costs a handful of GETs.

- [ ] Hotcache in the split tail; split open in one request
- [ ] Query warm-up: fetch all needed byte ranges in one concurrent batch
- [ ] Block cache: memory tier, then NVMe tier with size bound
- [ ] Coalescing of adjacent and concurrent range reads
- [ ] Split pruning by timestamp range, tag fields, per-field min/max
- [ ] Early termination for time-sorted queries; counts from the manifest
- [ ] Per-split partial result cache
- [ ] Per-query I/O accounting exposed in the response and metrics

## M3: Compaction and lifecycle

- [ ] Tiered merge policy within time windows
- [ ] Atomic replace of merged splits in the manifest
- [ ] Retention policies; deferred deletion of unreferenced objects
- [ ] Manifest garbage collection and checkpointing

## M4: Text analysis and relevance

Goal: relevance features a search product needs, all changeable without reindexing where possible.

- [ ] `ruskdb-analysis`: analyzers declared in index settings; standard, whitespace, keyword, ngram, edge-ngram tokenizers
- [ ] Filters: lowercase, ASCII folding, stop words, stemming, length
- [ ] `search_analyzer` and multi-fields
- [ ] Synonym sets stored in the bucket, `_synonyms` API, Solr and WordNet formats
- [ ] Query-time synonym expansion, including multi-word synonyms as phrases, scored as one term
- [ ] `fuzzy` and `fuzziness`, `match_phrase` with slop, `match_phrase_prefix`, `multi_match`
- [ ] Highlighting, field boosts, `_analyze`
- [ ] Relevance tests: a judged query set with NDCG tracked in CI

## M5: Vector and hybrid search

Goal: filtered approximate nearest-neighbour search with a cold query in single-digit GETs, and hybrid ranking in one request.

- [ ] `dense_vector` mapping; vectors stored full-precision in the split
- [ ] Brute-force exact search with SIMD (baseline and fallback for small splits)
- [ ] `ruskdb-vector`: k-means training at split build, clustered index files, centroids in the hotcache
- [ ] 1-bit quantization with full-precision rerank
- [ ] Filter bitmap shared with the text query; planner picks brute force for selective filters
- [ ] Retrain and rebuild at compaction
- [ ] `knn` search option; reciprocal rank fusion and weighted linear fusion
- [ ] Rescore hook for external rerankers
- [ ] Benchmarks: recall against latency and GETs per query, on standard ANN datasets, with and without filters

## M6: Updates and deletes

- [ ] Primary-key lookup by `_id`
- [ ] Delete by `_id` and by query through tombstones, applied at merge
- [ ] Update by `_id` as delete plus insert
- [ ] WAL objects: ack after one PUT, index asynchronously; crash recovery by replay

## M7: Elasticsearch compatibility

- [ ] Aggregations: `terms`, `date_histogram`, `histogram`, `range`, metrics, percentiles
- [ ] `sort`, `search_after`, `_source` filtering
- [ ] `query_string`, `exists`, `prefix`, `wildcard`, `function_score`
- [ ] `_msearch`, `_cat/indices`, index templates, dynamic mapping
- [ ] Compatibility test suite driven by the official ES clients

## M8: Distribution

- [ ] Role flags: indexer, searcher, compactor
- [ ] Searcher fan-out with rendezvous hashing for cache affinity
- [ ] Prefetch of newly published splits
- [ ] Indexer ownership through manifest epochs (fencing)
- [ ] Node discovery; autoscaling signals
- [ ] Sharded ingest for indexes too large for one indexer

## Later

- Completion suggester, learned sparse retrieval
- Built-in embedding generation
- Per-tenant isolation, quotas, auth
- Cloudflare Workers front door for R2-local reads
- Observability: OpenTelemetry traces, Prometheus metrics

## Risks to retire early

1. **Tantivy's synchronous `Directory` over async object storage.** Quickwit
   maintains a fork for this. Prove in M1 that blocking reads on a dedicated
   pool plus warm-up are good enough, or plan the fork.
2. **Cold latency on R2 specifically.** Measure time-to-first-byte and range
   read behaviour in M1 before tuning block sizes.
3. **Put-if-absent semantics** on every target store (S3, R2, MinIO, local).
   Covered by a conformance test in M1.
4. **Vector doc ids across merges.** Tantivy renumbers documents when
   segments merge. Prove the rebuild-at-merge approach with a spike before
   committing M5 to it.
5. **Recall under filters.** Clustered indexes lose recall when a filter
   empties the probed clusters. The brute-force crossover point needs
   measuring, not guessing.
