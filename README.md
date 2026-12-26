# RuskDB

A search engine with an Elasticsearch-compatible API that keeps all durable
state in an object store (Cloudflare R2, S3, or a local directory). Written
in Rust on top of [Tantivy](https://github.com/quickwit-oss/tantivy).

Nodes are stateless: memory and local disk are caches. An acknowledged write
is already in the bucket and already searchable. With a local directory in
place of a bucket it survives a crash of the node, but not a power cut or a
crash of the operating system: files are not flushed to the disk there.

**Status: early.** The single-node engine works and is tested. Vector
search is exact and has no index for large collections yet; multi-node
operation is designed but not built. See the [roadmap](docs/ROADMAP.md).

## Try it

```bash
cargo run --release -p ruskdb-server -- serve --storage ./data
```

```bash
curl -XPUT localhost:9200/logs -d '{"mappings":{"properties":{"message":{"type":"text"},"level":{"type":"keyword"},"ts":{"type":"date"}}},"settings":{"timestamp_field":"ts"}}'
```

```bash
printf '{"index":{}}\n{"message":"connection refused by upstream","level":"error","ts":"2026-11-30T10:00:00Z"}\n' | curl -XPOST localhost:9200/logs/_bulk --data-binary @-
```

```bash
curl localhost:9200/logs/_search -d '{"query":{"match":{"message":"upstream"}}}'
```

For R2, set `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY` to an R2 API
token and pass `--storage r2://<account-id>/<bucket>/<prefix>`. For S3, use
`--storage s3://<bucket>/<prefix>` with the usual `AWS_*` variables.

## Console, API keys, suggestions

The console is a Next.js app in [console](console): manage indexes, add
documents, search as you type with suggestions and spelling corrections, and
manage API keys. On Cloudflare it is served at `/console/`. A single-file
fallback with the core features is built into the node at
`http://localhost:9200/_ui`.

Set `RUSKDB_ADMIN_KEY` (16 characters or more) to require keys. That value
is the root admin key; create scoped keys (`read`, `write`, `admin`) in the
console or with `POST /_ruskdb/keys`, and send them as
`Authorization: Bearer <key>`. Without it the node is open to anyone who can
reach it.

```bash
curl localhost:9200/logs/_suggest -d '{"field":"message","text":"conection ref"}'
```

returns completions for the last word and a correction for misspelt ones.
`match` accepts `"fuzziness": "AUTO"` for typo tolerance, and
`match_bool_prefix` matches the last word as a prefix.

## What works

- **Indexes**: create, get, delete, open, close, clone, split, shrink and roll over; aliases, index and component templates, data streams, and `index.mode` for time series and logs. Fields are found in documents if the mapping lets them be.
- **Field types**: `text`, `match_only_text`, `search_as_you_type`, `keyword`, all numbers with `scaled_float` and `unsigned_long`, `boolean`, `date`, `date_nanos`, `ip`, ranges, `binary`, `token_count`, `flattened`, `constant_keyword`, `alias`, `nested`, `geo_point`, `geo_shape`, `point`, `shape`, `dense_vector`, `sparse_vector`, `rank_feature`, `rank_features` and `completion`; runtime fields, and fields made by scripts. Not supported yet, and refused: `wildcard`, `version`, `counted_keyword`, `histogram`, `join`, `percolator` and `semantic_text`.
- **Ingest**: `_bulk` and `_doc`, with per-item errors; request bodies may be gzip or zstd (`Content-Encoding`). Send bulk requests from several connections at once: each waits for its commit, so one stream is far slower than the node.
- **Replacing documents**: writing an `_id` that exists replaces the document; `create`, `op_type=create` and `/_create/{id}` refuse it with a 409. Send ids as strings: `_bulk` keeps every digit of an id written as a number, but queries round numbers above 2^64 or with an exponent.
- **Single documents**: `GET` and `HEAD` of `/{index}/_doc/{id}` and `/{index}/_source/{id}`, `_mget`, `DELETE /{index}/_doc/{id}`, and `POST /{index}/_update/{id}` with `doc`, `script`, `upsert`, `doc_as_upsert`, `scripted_upsert`, `detect_noop` and `_source`; `delete` and `update` in `_bulk`. An update never overwrites what another writer changed in between, on this node or another. An `_mget` returns up to 10,000 documents and 128 MiB. A read sees everything acknowledged by any node, which costs one small request to the bucket; `realtime=false` saves it and may miss the last seconds of other nodes. Documents have versions, and a write can be made to depend on them (`if_seq_no`, `version`).
- **Changing many documents**: `_delete_by_query`, `_update_by_query` and `_reindex` with `conflicts`, `max_docs`, `slices`, `requests_per_second` and `script`. They work on the documents as they were at the start, and never overwrite what somebody else changed meanwhile. With `wait_for_completion=false` they run in the background: `_tasks` lists, waits for and cancels them, and `_rethrottle` changes their speed, through any node. Results are kept for 7 days. A task ends with the node that runs it. Not supported, and refused: copying from another cluster.
- **Scripts**: [Painless](https://www.elastic.co/docs/explore-analyze/scripting) and Lucene expressions, inline or stored with `PUT /_scripts/{id}`: in updates (alone, by query or in `_bulk`), `_reindex` and pipelines; in searches as `script` and `script_score` queries, `script_fields`, `_script` sorts, and for the values of aggregations; as runtime fields and as fields with a `script`. `_scripts/painless/_execute` tries one out. The scripts of one request may take 30 seconds together; loops, memory and nesting are limited. Regular expressions know no lookaround and no back references.
- **Ingest pipelines**: `_ingest/pipeline` keeps them, and `pipeline=` on writes, `index.default_pipeline` and `index.final_pipeline` run them, also in `_reindex` and `_update_by_query`. There are 39 processors, among them `grok`, `dissect`, `date`, `json`, `kv`, `csv`, `script`, `foreach`, `user_agent` and `reroute`, with conditions, `on_failure` and templates. `_simulate` tries out a pipeline or a whole write. Not supported, and refused: `attachment`, `enrich`, `geoip`, `ip_location`, `inference`, `redact` and `set_security_user`.
- **Failure stores**: what a data stream cannot take is kept with the reason instead of being lost, if the stream has a failure store by its template, `_data_stream/{name}/_options` or the cluster setting `data_streams.failure_store.enabled`. `{name}::failures` searches it. Its indexes are deleted when they are older than `data_retention`, 30 days unless said otherwise.
- **Lifecycles**: with `data_retention` in the `lifecycle` of its template or in `_data_stream/{name}/_lifecycle`, a data stream goes on with new indexes by itself and deletes those that are older. What goes is announced in the log five minutes before. `/{index}/_lifecycle/explain` says what that comes to. A stream without a lifecycle keeps everything. `--no-lifecycles` turns all this off for a node. Not supported, and refused: `downsampling` of time series.
- **Snapshots**: `PUT /_snapshot/{repository}/{name}` copies indexes, data streams, aliases and templates to a folder (`fs`) or a bucket (`s3`); only what the repository does not have yet is copied. A snapshot is complete or it is not there, also if a node stops in the middle. An operator says where repositories may be, and nowhere is allowed otherwise: `--snapshot-folder` (`RUSKDB_SNAPSHOT_FOLDER`) for a folder and all below it, `--snapshot-bucket` (`RUSKDB_SNAPSHOT_BUCKET`) for a bucket or `bucket/prefix`, both as often as needed or separated by commas. All nodes need the same. Credentials are always those of the node. A repository in the cluster's own bucket does not help if the bucket is lost. So far this is tested with folders and a store in memory, and not with a real bucket. Restoring is not there yet.
- **Import from Elasticsearch**: `scripts/es-import.py` exports indexes and loads them, reducing the mapping to the supported field types.
- **Queries**: `match`, `multi_match` (field boosts as `name^3`; best, most, cross, phrase and prefix types), `combined_fields`, `match_phrase` with `slop`, `match_phrase_prefix`, `term`, `terms` (given, or those of a document), `terms_set`, `bitmap_terms`, `ids`, `range`, `exists`, `prefix`, `wildcard`, `regexp`, `fuzzy`, `bool`, `dis_max`, `constant_score`, `boosting`, `match_bool_prefix`, `intervals`, the `span_` clauses, `more_like_this`, `query_string`, `simple_query_string`, `wrapper`, `function_score` (`weight`, `field_value_factor`, `gauss`, `exp` and `linear` on numbers and dates, `random_score`, `script_score`), `script_score`; `boost`, `fuzziness` and `minimum_should_match` where Elasticsearch has them. Query strings know all of Lucene's syntax and search every field if none is named. Refused in them: `enable_position_increments: false`.
- **Vectors**: `knn` as a clause and beside a query, whose scores are then added; exact, with quantized vectors and rescoring; `sparse_vector` queries.
- **Retrievers**: `standard`, `knn`, `rescorer`, `pinned` and `diversify`, and text and vectors combined by rank (`rrf`) or by normalized scores (`linear`), also within each other. Not supported yet, and refused: `rule`, `random_reranker` and `text_similarity_reranker`.
- **Points and shapes**: `geo_distance`, `geo_bounding_box`, `geo_polygon`, `geo_grid`, `geo_shape` and `shape` queries, sorting by distance and decay functions.
- **Typo tolerance that ranks**: a misspelt word scores like the indexed words it stands for, lower per edit, so exact matches come first.
- **Highlighting**: `highlight` with the highlighters of Elasticsearch: `unified` (the default), `plain` and `fvh`, which needs `term_vector: with_positions_offsets`. Unless asked otherwise, a fragment is whole sentences, about 100 characters of them, and a phrase is marked as one. For whole values with the matches marked, ask for `number_of_fragments: 0`.
- **Nested objects**: `nested` fields, also within each other, with `nested` queries, `inner_hits`, sorting, and the aggregations `nested` and `reverse_nested`. See [the architecture](docs/ARCHITECTURE.md#nested-objects) for how and for what is missing.
- **Text analysis**: analyzers in index settings, in Elasticsearch's shape, with its character filters, tokenizers, token filters, normalizers and built-in analyzers, among them 35 for languages. Not supported, and refused: Thai (which takes a dictionary), `hunspell`, `hyphenation_decompounder`, lists in files (`*_path`), and scripts beyond simple conditions on a token. Fields take `analyzer`, `search_analyzer`, `normalizer` and sub-fields (`fields`).
- **Trying an analyzer**: `GET` or `POST` `/_analyze` and `/{index}/_analyze` show the tokens an analyzer, a field or a definition in the request makes of a text; `explain` shows them after each step.
- **Analyzers that cost little space**: sub-fields that index the same words share one copy, and shingle and edge n-gram filters are answered from words and positions at query time instead of being indexed. A real catalogue mapping with 90 sub-fields and 24 analyzers takes about the space of the same data with no analyzers in the earlier format. `GET /{index}/_disk_usage` shows bytes per field.
- **Synonyms at query time**: `synonym` and `synonym_graph` filters, including multi-word synonyms matched as phrases. Documents are indexed as written, so changing a synonym list needs no reindex. Lists that change are kept as sets (`_synonyms`), which several indexes can use (`synonyms_set`) and which take effect with the next search.
- **Several indexes at once**: `/a,b/_search`, `/prod-*/_search`, `/_search` and `-name` exclusions; hits are ranked together, totals add up and aggregations merge. `_msearch` runs several searches in one request, each with its own response or error.
- **Page after page**: `search_after`, `_search/scroll` and points in time (`_pit`), which show indexes as they were and which any node goes on with. A context stays for a day at most without being used, and for seven days in all.
- **Results**: sorting by any number of keys (relevance, fields, scripts, distance), paging with `from` and `size`, `collapse`, `rescore`, `_source` on, off, or filtered to named fields (`["name", "price.*"]`, `includes`/`excludes`), which keeps responses small, `fields`, `docvalue_fields` and `stored_fields`.
- **Aggregations**: buckets by terms, ranges, histograms, dates, filters, samples and combinations of them (`composite`, `multi_terms`), `significant_terms` and `significant_text`, `time_series`; metrics from `avg` to `percentiles`, `cardinality`, `top_hits`, `top_metrics`, `matrix_stats`, `roaring_bitmap` and `scripted_metric`; over points `geohash_grid`, `geotile_grid`, `geo_distance`, `geo_bounds`, `geo_centroid` and `geo_line`; and pipeline aggregations over the results of others. Those not supported are refused by name, among them `geohex_grid`.
- **Storage**: one object per split, opened in a single request; time-range pruning from the manifest; background compaction.
- **Typing help**: `_suggest` completions and corrections, fuzzy `match`, `match_bool_prefix`. In searches, `suggest` with `term`, `phrase` and `completion`.
- **Looking into queries**: `_explain`, `_validate/query`, `profile`, `_termvectors`, `_field_caps`, and `_rank_eval` to measure how good results are. `_search/template` fills in Mustache templates, inline or stored.
- **Access control**: API keys with read, write and admin roles, stored hashed in the bucket. Deleting and updating documents takes the write role, deleting an index the admin role.
- **No bucket reads on the query path**: the newest splits that fit are kept on local disk and memory-mapped (`--disk-cache-mb`, 8 GiB by default; 0 turns it off), the rest go through a memory cache, and manifests are refreshed in the background.
- **Hit counts as in Elasticsearch**: exact up to 10,000 by default, `"track_total_hits": true` for exact totals.
- **Built for many requests on few cores**: repeated searches are answered from a response cache until an index they searched changes (`--result-cache-mb`); where each term's postings are, what a misspelt word expands to and aggregations over a whole split are remembered; hits are filtered and highlighted without parsing the whole stored document; `--search-threads` bounds the cores searches use, and `--fielddata-mb` the memory for texts with `fielddata`. `cargo run --release -p ruskdb-bench --bin loadtest` sends searches at a fixed rate and reports percentiles.
- **Bounded queries**: nesting of query strings and the size of patterns have limits, so that one small request cannot hold a core for minutes.
- **Operations**: structured logs (`--log-format json`), request ids, slow-query log, per-query I/O accounting; `_cat`, `_stats`, `_cluster` and `_nodes` in the shape of Elasticsearch, and `_internal/desired_nodes`, `_internal/desired_balance` and `_internal/prevalidate_node_removal` for what adds and removes nodes. `--es-compatible-info` makes a node answer as Elasticsearch 9, which its official clients insist on.

## Layout

| Crate | Responsibility |
|---|---|
| `ruskdb-common` | Errors, index config and mappings |
| `ruskdb-analysis` | Analyzers: character filters, tokenizers, token filters, synonyms |
| `ruskdb-storage` | Object store access, block cache, request accounting |
| `ruskdb-metastore` | Manifest versions committed with put-if-absent |
| `ruskdb-split` | Split file format, hotcache, Tantivy directory over object storage |
| `ruskdb-ingest` | Group commit, split building, compaction |
| `ruskdb-search` | Query DSL, split pruning, fan-out, merge |
| `ruskdb-snapshots` | Repositories and the snapshots in them |
| `ruskdb-server` | REST API, logging, the `ruskdb` binary |
| `ruskdb-testkit` | In-memory cluster and log generator for tests and benchmarks |
| `ruskdb-bench` | Load generator and benchmark report |
| `console/` | Web console (Next.js, shadcn/ui), exported as static files |
| `deploy/cloudflare/` | Worker and container configuration |

## Development

```bash
cargo test --workspace
```

```bash
cargo clippy --workspace --all-targets -- -D warnings
```

```bash
cargo run --release -p ruskdb-bench -- --steps 1000000,5000000 --latency-ms 60 --label my-run
```

The benchmark writes a Markdown and JSON report to `bench/reports/`. Pass
`--url http://localhost:9200` to run the same load against Elasticsearch.

For a product catalogue, `scripts/product-bench.py` times filters, facets
and sorts, and `scripts/relevance-eval.py` measures how often a known
product is found from its part number, title words, typos and phrases. Both
run against any engine with the Elasticsearch search API, side by side.

## Hosting

[deploy/cloudflare](deploy/cloudflare) runs a node on Cloudflare Containers
behind a Worker, with data in R2.

## Documents

- [Architecture](docs/ARCHITECTURE.md)
- [Roadmap](docs/ROADMAP.md)
- [Benchmarks](docs/BENCHMARKS.md)
- [What existing systems teach us](docs/PRIOR_ART.md)
