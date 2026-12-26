# RuskDB roadmap

Each milestone ends in something runnable and measured. See
[ARCHITECTURE.md](ARCHITECTURE.md) for the design these refer to.

## M0: Skeleton (done)

- [x] Cargo workspace, crate boundaries, `ruskdb serve` answering `GET /`
- [x] Architecture and roadmap

## M1: Single-node vertical slice (done)

Goal: index documents and search them, with the bucket as the only state.

- [x] `ruskdb-common`: mapping types (text, keyword, long, double, boolean, date), error type
- [x] `ruskdb-storage`: `object_store` wrapper for local filesystem, S3, and R2; range reads
- [x] `ruskdb-metastore`: versioned manifest, put-if-absent commit, retry on conflict
- [x] `ruskdb-split`: bundle format with footer; tantivy `Directory` over range reads
- [x] `ruskdb-ingest`: group commit, build split, upload, publish; ack after publish
- [x] `ruskdb-search`: `match`, `match_phrase`, `term`, `terms`, `ids`, `range`, `exists`, `bool`, `query_string`; top-k merge across splits
- [x] `ruskdb-server`: create/get/delete index, `_bulk`, `_doc`, `_search`, `_count`, `_cat/indices`
- [x] Structured logs: access log with request ids, commit and merge reports, slow-query log, JSON format
- [x] Test suite per crate (155 tests, run with and without local split copies), shared test kit, CI with rustfmt and clippy
- [x] Benchmark harness with Markdown and JSON reports; `--url` runs the same load against Elasticsearch
- [x] Conformance test and benchmark against a real R2 bucket (env-gated)
- [x] Conformance test against a real S3-compatible server in CI (RustFS; the MinIO community project is archived)
- [x] Elasticsearch run on the same machine and data (see [BENCHMARKS.md](BENCHMARKS.md))
- [x] Single-segment splits and pipelined commits (both from benchmark findings, see [BENCHMARKS.md](BENCHMARKS.md))

## M2: Cold-read performance

Goal: a cold query on a large index costs a handful of GETs.

- [x] Hotcache in the split tail; split open in one request
- [x] Block cache, memory tier
- [x] Coalescing of adjacent blocks into one range read
- [x] Split pruning by timestamp range
- [x] Counts of everything answered from the manifest
- [x] Per-query I/O accounting in the response and logs
- [x] Concurrent document fetch for the final hits
- [x] Query warm-up: terms, postings and norms for all segments fetched concurrently (columns and documents are not warmed yet)
- [x] Deduplication of concurrent requests for the same block
- [x] Disk tier with a size bound: whole splits on local disk, memory-mapped, newest first; reused across restarts; splits built on the node are kept without a download
- [ ] Pruning by tag fields and per-field min/max
- [ ] Early termination for time-sorted queries; progressive search over many splits
- [x] Response cache keyed by index versions and request; per-split cache of aggregations over every document
- [x] Postings locations cached per segment for terms inside larger queries (the second lookup of a term skips the dictionary)
- [x] Hit fetch: 16 KB document blocks, and `_source` filtering and highlighting from a shallow split of the document
- [x] A bound on concurrent search work (`--search-threads`), and an open-loop load tester
- [ ] Per-split cache of filter results (bitsets) by clause
- [ ] Per-split result cache for any query, so a new split does not empty the response cache
- [ ] A top-k threshold shared across splits and indexes
- [ ] Aggregations over a large filtered set (a broad range with stats is still about 7 ms on 325k documents)
- [x] Capped hit counts (`track_total_hits`, 10,000 by default as in Elasticsearch), so top-k queries can skip instead of counting every match
- [x] Zero-copy reads for splits on the disk tier; cached blocks read without a hop onto the async runtime
- [ ] Zero-copy reads for ranges spanning several blocks of the memory cache

### Closing the gap with Elasticsearch on warm queries

From the side-by-side benchmark. The first round took broad queries from 4-20x behind to level or ahead:

- [x] Counts from index statistics: term and term-set counts from document frequencies, without visiting documents
- [x] Terms aggregations over everything from the term dictionary
- [x] Parallel search inside a large split (several segments per mature split, or doc-range partitioning)
- [x] Time ranges skip whole segments (segments keep narrow time ranges; only boundary segments are scanned)
- [x] Sorts by number or date that skip segments and splits using their value ranges
- [ ] Splits sorted by timestamp, so a boundary segment is a binary search instead of a scan
- [x] Term statistics cached per split: a repeated term costs one dictionary lookup per segment, not three
- [x] Cache the remaining lookup (the term's postings location) where tantivy's block skipping does not apply
- [x] Compaction that yields to ingest: one merge at a time while documents arrive, more when idle; inputs read from local copies
- [x] Phrase top hits skip position checks for documents that cannot reach the top k (with capped counts)
- [ ] Phrase queries with exact counts on very common terms (every candidate's positions are still checked)
- [ ] Block-max pruning for intersections of terms
- [x] Docstore compression with zstd (index format 2)

## M3: Compaction and lifecycle

- [x] Tiered merge policy with a maturity cut-off
- [x] Atomic replace of merged splits in the manifest
- [x] Deferred deletion of merged-away split objects after a grace period
- [ ] Merges restricted to time windows
- [x] Retention of data streams
- [x] Snapshots to a folder or another bucket, copying only what is new
- [ ] Restoring snapshots
- [ ] Manifest garbage collection, fenced against stalled writers
- [ ] Manifest as checkpoint plus delta log; metastore behind a trait
- [x] Quiet indexes consolidate beyond the tiers; `_forcemerge` merges everything that is not mature
- [ ] Backpressure on merge backlog

## Done outside the original milestones

- [x] API keys with read, write and admin roles, hashed at rest in the bucket
- [x] Admin console served at `/_ui`
- [x] `_suggest`: completions and spelling corrections from an in-memory vocabulary
- [x] `completion` fields, with weights, contexts and typing errors
- [x] `fielddata` of texts: sorting, aggregations and scripts by their words
- [x] Fuzzy `match` (`fuzziness`) and `match_bool_prefix` for search as you type
- [x] Splits preloaded into the cache and manifests refreshed in the background, so queries make no bucket requests
- [x] Readers of merged-away splits are closed when the manifest changes
- [ ] Disk tier chosen by use (recently queried splits) instead of by recency of data
- [ ] Rate limits and per-key index restrictions
- [x] Hosted deployment on Cloudflare Containers (`deploy/cloudflare`, `Dockerfile`)
- [ ] Find the cause of the unexplained item error seen once during hosted ingest

## M4: Text analysis and relevance

Goal: relevance features a search product needs, all changeable without reindexing where possible.

- [x] `ruskdb-analysis`: analyzers declared in index settings; standard, whitespace, keyword, letter, ngram, edge-ngram and path tokenizers
- [x] Character filters (`mapping`, `pattern_replace`) with offsets kept for highlighting
- [x] Filters: lowercase, ASCII folding, stop words, stemming, length, unique, shingle, ngram, edge-ngram, word delimiter, trim, reverse
- [x] The other tokenizers, filters, character filters, normalizers and built-in analyzers of Elasticsearch 9.6, compared token by token with a real server; definitions that cannot work are refused when an index is created
- [x] `_analyze`, with `explain`, `attributes`, definitions in the request, and the analyzer of a field
- [ ] Refused so far: the `thai` tokenizer and analyzer, `hunspell`, `hyphenation_decompounder`, lists in files, most of what a script can say
- [x] `search_analyzer`, `normalizer` and multi-fields
- [x] Query-time synonym expansion from the analyzer's synonym filter, including multi-word synonyms as phrases
- [x] Tokens at one position (a word and its shingles or prefixes) scored as one word
- [x] A real catalogue's Elasticsearch mapping (61 fields, 90 sub-fields, 24 analyzers) imports unchanged
- [x] Synonym sets stored in the bucket with a `_synonyms` API, so they change without recreating the index
- [x] The English stemmers Elasticsearch has (`light_english`, `minimal_english`, `possessive_english`, `porter2`), word for word the same; an index with a stemmed field built before this has to be loaded again
- [x] Light stemmers and stop words of the other languages (not `dutch_kp`, `kp` and `lovins`, which are refused)
- [x] Sub-fields that index the same words share storage; shingle and edge n-gram filters answered from positions at query time (no extra tokens indexed, so field length is not inflated either)
- [x] Index format 2 for new indexes: documents compressed with zstd, keywords without norms, keyword sub-fields without columns, whole-value text without positions
- [x] `_disk_usage`: bytes per field and kind of data
- [ ] Infix `ngram` filters are still indexed as written
- [ ] Share storage between analyzers that differ only by a filter that changes little (ASCII folding)
- [ ] Index-time synonyms
- [x] `fuzzy` and `fuzziness`, `match_phrase` with slop, `match_phrase_prefix`, `multi_match`, `dis_max`, `constant_score`
- [x] Fuzzy matches scored like the words they expand to, with blended frequencies, cached per segment
- [x] Words within reach of a typo found from memory (a word never looked up before: 18.7 to 2.8 ms for a part number across four fields)
- [x] Highlighting and field boosts (`boost` on clauses, `name^3` in `multi_match`)
- [x] Known-item relevance eval against Elasticsearch on real product data (`scripts/relevance-eval.py`): recall@10 0.83 against 0.84 with the same queries
- [ ] `cross_fields` that blends words across fields (treated as `most_fields` today); `prefix_length` for fuzzy
- [ ] `function_score` / ranking by a numeric field such as sales
- [ ] Relevance tests: a judged query set with NDCG tracked in CI

## M5: Vector and hybrid search

Goal: filtered approximate nearest-neighbour search with a cold query in single-digit GETs, and hybrid ranking in one request.

- [x] `dense_vector` mapping; vectors stored full-precision in the split
- [x] Brute-force exact search with SIMD (baseline and fallback for small splits)
- [ ] `ruskdb-vector`: k-means training on mature splits only, clustered index files, centroids in the hotcache
- [ ] 1-bit quantization with full-precision rerank
- [ ] Filter bitmap shared with the text query; planner picks brute force for selective filters
- [ ] Filter-aware cluster selection (probe the nearest clusters that contain matches)
- [x] `knn` search option and clause, with filters, thresholds and several sections
- [x] Reciprocal rank fusion and weighted linear fusion
- [x] `sparse_vector`, `rank_feature`, `rank_features` and the queries for them, without inference
- [x] Retrievers: `standard`, `knn`, `rrf`, `linear`, `rescorer`, `diversify`, `pinned`
- [ ] Rescore hook for external rerankers
- [ ] Benchmarks: recall against latency and GETs per query, on standard ANN datasets, with and without filters

## M6: Updates and deletes

- [x] Primary-key lookup by `_id` for writes (Bloom filter per split)
- [x] Writing an existing `_id` replaces the document: per-split deletion files, applied at merge
- [x] `create`, `op_type=create`, `/_create/{id}` with 409 on conflict
- [ ] Remove old manifest versions; steady updates of small batches add one each
- [ ] Clear scratch folders left by a killed process at start, splits whose manifest write failed without an answer, and files of a deleted and recreated index whose removal was cut short
- [ ] Open splits are remembered by split id alone, so an index copied by copying its folder reads the original's files until a restart; a checksum for a split's `meta.json`
- [x] `GET /{index}/_doc/{id}`, `/{index}/_source/{id}`, `_mget`
- [x] Delete by `_id`, alone and in `_bulk`
- [x] `_update` with a partial document and upserts, alone and in `_bulk`, safe against concurrent writers
- [x] `_delete_by_query`, `_update_by_query` and `_reindex`, with scripts, slices and throttling
- [x] `_tasks`: list, wait for and cancel what runs in the background, through any node
- [x] Pipelines in `_update_by_query` and `_reindex`
- [ ] `_version`, `_seq_no` and conditional writes
- [ ] WAL objects: one per node per interval shared by all indexes; ack after one PUT; crash recovery by replay
- [ ] Queries read the unindexed WAL tail, so splits can be cut every 10-60 s
- [ ] WAL keys fenced by epoch with put-if-absent

## M7: Elasticsearch compatibility

- [x] Aggregations: `terms`, `date_histogram`, `histogram`, `range`, metrics, percentiles (through Tantivy)
- [x] `sort` on one field, `query_string`, `exists`
- [x] `_source` filtering
- [x] Multi-key `sort`, `search_after`, `_search/scroll`, `_pit`, `slice`, `collapse`, `rescore`
- [x] `suggest` with `term` and `phrase`, `profile`, the highlighters `unified`, `plain` and `fvh`
- [x] `_validate/query`, `_explain`, `_field_caps`, `_termvectors`, `_rank_eval`, search templates
- [x] `prefix`, `wildcard`, `regexp`
- [x] Compressed request bodies (gzip, zstd)
- [x] `_msearch`; search and count across several indexes (lists, `*` patterns, `_all`, exclusions)
- [x] Compressed responses (gzip, zstd)
- [x] Index templates, dynamic mapping, aliases, index expressions
- [x] Index settings that change, blocks, open and close
- [x] `_stats`, `_segments`, `_recovery`, `_cat`, `_cluster`, `_nodes`
- [x] `_health_report`, `_cluster/allocation/explain`, `_resolve/cluster`
- [x] `_rollover`, `_clone`, `_shrink`, `_split`
- [x] `ruskdb-script`: Painless, Lucene expressions and Mustache templates, compared with a real server
- [x] Scripts in `_update`, `_update_by_query`, `_reindex` and `_bulk`, stored scripts
- [x] Scripts in searches: `script` and `script_score` queries, `script_fields`, `_script` sorts, rescoring; `field('name')` also for texts and fields without doc values, `doc['name']` for texts with `fielddata`
- [x] Runtime fields, in mappings and in requests, for queries, sorting, `fields` and aggregations; `dynamic: runtime`; `lookup` fields that show documents of another index
- [x] Fields with a `script`, calculated when a document is indexed
- [x] Trying a script out on a document that is in no index (`_scripts/painless/_execute`), but not as a `geometry_field`
- [x] Scripts in aggregations: for their values (`script`, alone or over a `field`), `scripted_metric`, `bucket_script`, `bucket_selector`
- [ ] Refused so far: scripts in `significant_terms`, and over fields of the types `ip` and `geo_point`
- [x] Ingest pipelines: 39 processors, `default_pipeline` and `final_pipeline`, `reroute`, `_simulate` for pipelines and for whole writes
- [ ] Refused so far: the processors `attachment`, `enrich`, `geoip`, `ip_location`, `inference`, `redact` and `set_security_user`, kinds of devices in `user_agent`, full names of time zones when dates are written
- [x] Data streams, their aliases, settings and mappings, `_rollover`, `_modify`, `_migrate`, `_stats`
- [x] `geo_point` fields
- [x] Geo queries on points: `geo_distance`, `geo_bounding_box`, `geo_polygon`, `geo_grid`; `distance_feature`; sorting by `_geo_distance`
- [x] `geo_shape`, `point` and `shape` fields, `geo_shape` and `shape` queries, on points as well
- [x] Aggregations over points: `geohash_grid`, `geotile_grid`, `geo_distance`, `geo_bounds`, `geo_centroid`
- [ ] Refused so far: aggregations over shapes, `geohex` cells, vector tiles, runtime fields of the type `geo_shape`
- [x] Failure stores of data streams, with `::failures`, `_options` and their retention; streams for logs (`_streams`)
- [x] Lifecycles of data streams: `data_retention`, by stream, template and cluster; rollover by age and size
- [ ] Downsampling of time series
- [x] Run Elasticsearch's own REST test suite (`scripts/es-conformance.py`)
- [x] Get, delete and update by id
- [ ] What stops most of that suite's tests now: field types and mapping options that are not supported (about 1,500 of 4,751), creating an index on the first write to it (350), `_refresh` (230), index templates (180)
- [x] `X-Elastic-Product` header, which the official clients insist on, with `--es-compatible-info`

## M8: Distribution

- [ ] Role flags: indexer, searcher, compactor
- [ ] Searcher fan-out with rendezvous hashing for cache affinity
- [ ] Prefetch of newly published splits
- [ ] Indexer ownership through manifest epochs (fencing); one committer per index
- [ ] Bounded-load hashing with spill to a secondary searcher; gradual ramp-in of new nodes
- [ ] Node discovery; autoscaling signals
- [ ] Sharded ingest for indexes too large for one indexer

## Later

- Learned sparse retrieval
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
4. **Vector doc ids across merges.** Settled: vectors are joined in the order
   in which tantivy joins documents, and a test follows them through updates,
   deletions and merges.
5. **Recall under filters.** Clustered indexes lose recall when a filter
   empties the probed clusters. The brute-force crossover point needs
   measuring, not guessing.
