//! Load generator and benchmark report for RuskDB.
//!
//! Ingests synthetic log documents in steps, and at each step measures query
//! latency cold (empty caches) and warm, object-store requests per query, and
//! throughput under concurrency. Everything goes over HTTP with standard
//! Elasticsearch requests, so `--url` can point the same run at Elasticsearch
//! or OpenSearch.

mod queries;
mod stats;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use clap::Parser;
use ruskdb_server::{Node, NodeConfig, api};
use ruskdb_testkit::LogGenerator;
use serde::Serialize;
use serde_json::{Value, json};

use crate::stats::{Summary, summarize};

const INDEX: &str = "bench-logs";

#[derive(Parser, Clone, Serialize)]
#[command(name = "ruskdb-bench", about = "Benchmark RuskDB ingest and search at increasing scale")]
struct Args {
    /// Cumulative document counts to measure at, for example 1000000,5000000.
    #[arg(long, value_delimiter = ',', default_value = "1000000")]
    steps: Vec<u64>,

    /// Documents per bulk request.
    #[arg(long, default_value_t = 20_000)]
    batch_docs: usize,

    /// Concurrent bulk clients.
    #[arg(long, default_value_t = 16)]
    clients: usize,

    /// Distinct words in generated messages.
    #[arg(long, default_value_t = 20_000)]
    vocabulary: usize,

    /// Median delay added to each object-store request, to imitate a remote
    /// bucket. 60 is in line with published S3 figures. In-process node only.
    #[arg(long, default_value_t = 0)]
    latency_ms: u64,

    #[arg(long, default_value_t = 1000)]
    commit_interval_ms: u64,

    /// Block cache size in MiB.
    #[arg(long, default_value_t = 2048)]
    cache_mb: u64,

    /// Local disk cache for splits in MiB; 0 disables it.
    #[arg(long, default_value_t = 16384)]
    disk_cache_mb: u64,

    /// Leave hit counting at the engine's default (stop at 10,000) instead
    /// of asking for exact totals.
    #[arg(long)]
    default_totals: bool,

    /// Cache block size in KiB.
    #[arg(long, default_value_t = 1024)]
    block_kb: u64,

    /// Indexing threads. Defaults to half the cores, at most 8.
    #[arg(long)]
    indexing_threads: Option<usize>,

    #[arg(long)]
    no_compaction: bool,

    /// Upload splits with several segments instead of merging each to one.
    #[arg(long)]
    multi_segment_splits: bool,

    /// Cold runs per query (caches cleared before each).
    #[arg(long, default_value_t = 5)]
    cold_iters: usize,

    /// Warm runs per query.
    #[arg(long, default_value_t = 200)]
    warm_iters: usize,

    /// Seconds of concurrent mixed-query load.
    #[arg(long, default_value_t = 5)]
    throughput_secs: u64,

    #[arg(long, default_value_t = 12)]
    query_clients: usize,

    /// Benchmark an external Elasticsearch-compatible server instead of an
    /// in-process RuskDB node.
    #[arg(long)]
    url: Option<String>,

    /// API key sent to the server at --url.
    #[arg(long, env = "RUSKDB_API_KEY", hide_env_values = true)]
    #[serde(skip)]
    api_key: Option<String>,

    /// Storage for the in-process node, for example
    /// r2://account-id/bucket/prefix (credentials from AWS_* variables).
    /// Defaults to a directory under --work-dir.
    #[arg(long)]
    #[serde(skip)]
    storage: Option<String>,

    /// Where the in-process node keeps its bucket and scratch files.
    #[arg(long, default_value = "bench/work")]
    work_dir: PathBuf,

    #[arg(long, default_value = "bench/reports")]
    report_dir: PathBuf,

    /// Name for this run, used in the report file name.
    #[arg(long, default_value = "run")]
    label: String,
}

#[derive(Serialize)]
struct IngestResult {
    docs: u64,
    source_mb: f64,
    seconds: f64,
    docs_per_sec: f64,
    mb_per_sec: f64,
    bulk_latency: Summary,
}

#[derive(Serialize, Default)]
struct IndexState {
    docs: u64,
    splits_before_merge: u64,
    splits: u64,
    index_mb: f64,
    /// Index bytes per byte of source JSON.
    size_ratio: f64,
    merge_seconds: f64,
}

#[derive(Serialize)]
struct QueryResult {
    name: &'static str,
    what: &'static str,
    hits: u64,
    cold: Option<Summary>,
    /// Mean object-store GETs for one cold run.
    cold_gets: Option<f64>,
    cold_kb: Option<f64>,
    warm: Summary,
    splits_searched: Option<u64>,
    splits_pruned: Option<u64>,
}

#[derive(Serialize)]
struct Throughput {
    clients: usize,
    seconds: f64,
    queries: u64,
    qps: f64,
    latency: Summary,
}

#[derive(Serialize)]
struct Step {
    target_docs: u64,
    ingest: IngestResult,
    index: IndexState,
    queries: Vec<QueryResult>,
    throughput: Throughput,
}

#[derive(Serialize)]
struct Report {
    label: String,
    target: String,
    cores: usize,
    args: Args,
    steps: Vec<Step>,
    storage: Option<Value>,
}

struct Client {
    http: reqwest::Client,
    base: String,
    /// True when talking to RuskDB, which has the `/_ruskdb` endpoints.
    ruskdb: bool,
    api_key: Option<String>,
}

impl Client {
    async fn send(&self, method: reqwest::Method, path: &str, body: Option<String>) -> anyhow::Result<Value> {
        let mut request = self
            .http
            .request(method, format!("{}{path}", self.base))
            .header("content-type", "application/json");
        if let Some(key) = &self.api_key {
            request = request.bearer_auth(key);
        }
        if let Some(body) = body {
            request = request.body(body);
        }
        let response = request.send().await.with_context(|| format!("request to {path}"))?;
        let status = response.status();
        let text = response.text().await?;
        if !status.is_success() {
            bail!("{path} returned {status}: {}", text.chars().take(400).collect::<String>());
        }
        Ok(serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    async fn post(&self, path: &str, body: &Value) -> anyhow::Result<Value> {
        self.send(reqwest::Method::POST, path, Some(body.to_string())).await
    }

    async fn get(&self, path: &str) -> anyhow::Result<Value> {
        self.send(reqwest::Method::GET, path, None).await
    }

    async fn search(&self, body: &Value) -> anyhow::Result<Value> {
        self.post(&format!("/{INDEX}/_search"), body).await
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    ruskdb_server::logging::init(ruskdb_server::logging::LogFormat::Text);
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());

    // Either start a node in this process or use the one at --url.
    let mut node = None;
    let (base, target) = match &args.url {
        Some(url) => (url.trim_end_matches('/').to_string(), url.clone()),
        None => {
            let _ = std::fs::remove_dir_all(&args.work_dir);
            let storage_uri = match &args.storage {
                Some(uri) => uri.clone(),
                None => args.work_dir.join("bucket").to_string_lossy().into_owned(),
            };
            let mut config = NodeConfig::new(storage_uri);
            config.ingest.data_dir = args.work_dir.join("scratch");
            config.ingest.commit_interval = Duration::from_millis(args.commit_interval_ms);
            if let Some(threads) = args.indexing_threads {
                config.ingest.writer_threads = threads.max(1);
                config.ingest.writer_memory_bytes = threads.max(1) * (128 << 20);
            }
            if args.no_compaction {
                config.ingest.compaction = None;
            }
            config.ingest.single_segment_splits = !args.multi_segment_splits;
            config.storage.cache_bytes = args.cache_mb << 20;
            config.split_cache_bytes = args.disk_cache_mb << 20;
            config.storage.block_size = args.block_kb << 10;
            config.storage.simulated_latency = Duration::from_millis(args.latency_ms);
            let started = Node::open(config)?;
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let address = listener.local_addr()?;
            let router = api::router(started.clone());
            tokio::spawn(async move { axum::serve(listener, router).await });
            node = Some(started);
            (
                format!("http://{address}"),
                match &args.storage {
                    // The URI holds an account id; report only the scheme.
                    Some(uri) => format!(
                        "in-process ruskdb on {} object storage",
                        uri.split("://").next().unwrap_or("remote")
                    ),
                    None => format!("in-process ruskdb, {} ms simulated latency", args.latency_ms),
                },
            )
        }
    };
    let client =
        Arc::new(Client { http: reqwest::Client::new(), base, ruskdb: false, api_key: args.api_key.clone() });
    let ruskdb = client.get("/").await?["version"]["build_flavor"] == "ruskdb";
    let client = Arc::new(Client {
        http: client.http.clone(),
        base: client.base.clone(),
        ruskdb,
        api_key: args.api_key.clone(),
    });

    create_index(&client).await?;

    let mut steps = Vec::new();
    let mut ingested = 0u64;
    let mut source_bytes = 0u64;
    let seeds = Arc::new(AtomicU64::new(1));
    for &target_docs in &args.steps {
        if target_docs <= ingested {
            bail!("--steps must be increasing");
        }
        tracing::info!(target_docs, "ingesting");
        let ingest = ingest(&client, &args, target_docs - ingested, &seeds).await?;
        ingested = target_docs;
        source_bytes += (ingest.source_mb * 1048576.0) as u64;
        tracing::info!(docs_per_sec = ingest.docs_per_sec, mb_per_sec = ingest.mb_per_sec, "ingest done");

        let index = settle(&client, source_bytes).await?;
        tracing::info!(splits = index.splits, index_mb = index.index_mb, "index settled");

        let (queries, throughput) = run_queries(&client, &args).await?;
        steps.push(Step { target_docs, ingest, index, queries, throughput });
    }

    let storage =
        if client.ruskdb { Some(client.get("/_ruskdb/stats").await?["storage"].clone()) } else { None };
    let report = Report { label: args.label.clone(), target, cores, args: args.clone(), steps, storage };
    write_report(&report)?;
    if let Some(node) = node {
        node.shutdown().await;
    }
    Ok(())
}

async fn create_index(client: &Client) -> anyhow::Result<()> {
    let mut body = json!({
        "mappings": { "properties": {
            "message": { "type": "text" }, "level": { "type": "keyword" }, "service": { "type": "keyword" },
            "status": { "type": "long" }, "latency_ms": { "type": "double" }, "ok": { "type": "boolean" },
            "ts": { "type": "date" },
        } },
    });
    if client.ruskdb {
        body["settings"] = json!({ "timestamp_field": "ts" });
    } else {
        // A fair single-node Elasticsearch baseline: no replicas.
        // The request cache would answer repeated size-0 queries without
        // running them, which measures the cache, not the engine.
        body["settings"] = json!({ "number_of_replicas": 0, "index.requests.cache.enable": false });
        let _ = client.send(reqwest::Method::DELETE, &format!("/{INDEX}"), None).await;
    }
    client.send(reqwest::Method::PUT, &format!("/{INDEX}"), Some(body.to_string())).await?;
    Ok(())
}

/// One bulk body of `docs` documents and the size of its source JSON.
fn bulk_body(generator: &mut LogGenerator, docs: usize) -> (String, usize) {
    let mut body = String::with_capacity(docs * 220);
    let mut source = 0;
    for _ in 0..docs {
        let doc = generator.next_doc();
        source += doc.len();
        body.push_str("{\"index\":{}}\n");
        body.push_str(&doc);
        body.push('\n');
    }
    (body, source)
}

async fn ingest(
    client: &Arc<Client>,
    args: &Args,
    docs: u64,
    seeds: &Arc<AtomicU64>,
) -> anyhow::Result<IngestResult> {
    let remaining = Arc::new(AtomicU64::new(docs));
    let started = Instant::now();
    let mut tasks = Vec::new();
    for _ in 0..args.clients.max(1) {
        let client = client.clone();
        let remaining = remaining.clone();
        let batch = args.batch_docs as u64;
        let vocabulary = args.vocabulary;
        let seed = seeds.fetch_add(1, Relaxed);
        tasks.push(tokio::spawn(async move {
            let generator = LogGenerator::with_vocabulary(seed, vocabulary);
            let mut latencies = Vec::new();
            let mut source_bytes = 0u64;
            // Claims up to one batch of the remaining documents.
            let claim = || {
                let mut current = remaining.load(Relaxed);
                loop {
                    let take = current.min(batch);
                    if take == 0 {
                        return 0;
                    }
                    match remaining.compare_exchange(current, current - take, Relaxed, Relaxed) {
                        Ok(_) => return take,
                        Err(actual) => current = actual,
                    }
                }
            };
            let generate = |mut generator: LogGenerator, take: u64| {
                tokio::task::spawn_blocking(move || {
                    let body = bulk_body(&mut generator, take as usize);
                    (generator, body)
                })
            };
            let first = claim();
            let mut pending = (first > 0).then(|| generate(generator, first));
            while let Some(task) = pending.take() {
                let (generator, (body, source)) = task.await?;
                // Generate the following batch while this one is in flight,
                // so document generation does not throttle the load.
                let take = claim();
                if take > 0 {
                    pending = Some(generate(generator, take));
                }
                let sent = Instant::now();
                let response =
                    client.send(reqwest::Method::POST, &format!("/{INDEX}/_bulk"), Some(body)).await?;
                latencies.push(sent.elapsed());
                if response["errors"] == true {
                    let first = response["items"]
                        .as_array()
                        .and_then(|items| items.iter().find_map(|item| item["index"].get("error")))
                        .cloned()
                        .unwrap_or_default();
                    bail!("bulk request reported item errors, first: {first}");
                }
                source_bytes += source as u64;
            }
            Ok::<_, anyhow::Error>((latencies, source_bytes))
        }));
    }
    let mut latencies = Vec::new();
    let mut source_bytes = 0u64;
    for task in tasks {
        let (l, b) = task.await??;
        latencies.extend(l);
        source_bytes += b;
    }
    let seconds = started.elapsed().as_secs_f64();
    let source_mb = source_bytes as f64 / 1048576.0;
    Ok(IngestResult {
        docs,
        source_mb: round(source_mb),
        seconds: round(seconds),
        docs_per_sec: (docs as f64 / seconds).round(),
        mb_per_sec: round(source_mb / seconds),
        bulk_latency: summarize(&latencies),
    })
}

/// Lets compaction finish, so queries are measured on a settled index.
async fn settle(client: &Client, source_bytes: u64) -> anyhow::Result<IndexState> {
    let mut state = IndexState::default();
    if !client.ruskdb {
        let _ = client.post(&format!("/{INDEX}/_refresh"), &json!({})).await;
        let stats = client.get(&format!("/{INDEX}/_stats")).await?;
        let all = &stats["_all"]["primaries"];
        state.docs = all["docs"]["count"].as_u64().unwrap_or(0);
        state.splits = all["segments"]["count"].as_u64().unwrap_or(0);
        state.splits_before_merge = state.splits;
        state.index_mb = round(all["store"]["size_in_bytes"].as_f64().unwrap_or(0.0) / 1048576.0);
        state.size_ratio = round(state.index_mb * 1048576.0 / source_bytes as f64);
        return Ok(state);
    }
    let stats = client.get(&format!("/{INDEX}/_stats")).await?;
    state.splits_before_merge = stats["splits"]["count"].as_u64().unwrap_or(0);
    let started = Instant::now();
    // Force-merge waits for any background compaction, then runs the merge
    // policy to a fixed point. Repeat until a call finds nothing to do.
    while client.post(&format!("/{INDEX}/_forcemerge"), &json!({})).await?["merges"].as_u64().unwrap_or(0) > 0
    {
    }
    state.merge_seconds = round(started.elapsed().as_secs_f64());
    let stats = client.get(&format!("/{INDEX}/_stats")).await?;
    state.docs = stats["docs"]["count"].as_u64().unwrap_or(0);
    state.splits = stats["splits"]["count"].as_u64().unwrap_or(0);
    state.index_mb = round(stats["store"]["size_in_bytes"].as_f64().unwrap_or(0.0) / 1048576.0);
    state.size_ratio = round(state.index_mb * 1048576.0 / source_bytes as f64);
    Ok(state)
}

async fn timestamp_edge(client: &Client, order: &str) -> anyhow::Result<i64> {
    let response = client.search(&json!({ "size": 1, "sort": [{ "ts": order }], "_source": false })).await?;
    response["hits"]["hits"][0]["sort"][0].as_i64().context("index has no documents")
}

async fn run_queries(client: &Arc<Client>, args: &Args) -> anyhow::Result<(Vec<QueryResult>, Throughput)> {
    let oldest = timestamp_edge(client, "asc").await?;
    let newest = timestamp_edge(client, "desc").await?;
    let suite = queries::suite(args.vocabulary, oldest, newest, !args.default_totals);

    let mut results = Vec::new();
    for query in &suite {
        // Cold: nothing cached, every byte comes from the object store.
        let (mut cold, mut gets, mut bytes) = (Vec::new(), 0.0, 0.0);
        if client.ruskdb {
            for _ in 0..args.cold_iters {
                client.post("/_ruskdb/cache/clear", &json!({ "keep_local_files": true })).await?;
                let started = Instant::now();
                let response = client.search(&query.body).await?;
                cold.push(started.elapsed());
                gets += response["_ruskdb"]["storage"]["gets"].as_f64().unwrap_or(0.0);
                bytes += response["_ruskdb"]["storage"]["get_bytes"].as_f64().unwrap_or(0.0);
            }
            // Put local split copies back in use for the warm runs.
            client.post("/_ruskdb/cache/warm", &json!({})).await?;
        }
        let mut warm = Vec::new();
        let mut last = Value::Null;
        for i in 0..args.warm_iters + 5 {
            let started = Instant::now();
            last = client.search(&query.body).await?;
            if i >= 5 {
                warm.push(started.elapsed());
            }
        }
        let n = args.cold_iters.max(1) as f64;
        let has_cold = client.ruskdb && args.cold_iters > 0;
        let result = QueryResult {
            name: query.name,
            what: query.what,
            hits: last["hits"]["total"]["value"].as_u64().unwrap_or(0),
            cold: has_cold.then(|| summarize(&cold)),
            cold_gets: has_cold.then(|| round(gets / n)),
            cold_kb: has_cold.then(|| round(bytes / n / 1024.0)),
            warm: summarize(&warm),
            splits_searched: last["_ruskdb"]["splits"]["splits_searched"].as_u64(),
            splits_pruned: last["_ruskdb"]["splits"]["splits_pruned"].as_u64(),
        };
        tracing::info!(
            query = result.name,
            hits = result.hits,
            warm_p50_ms = result.warm.p50_ms,
            cold_p50_ms = result.cold.map(|c| c.p50_ms),
            cold_gets = result.cold_gets,
            "query measured"
        );
        results.push(result);
    }

    // The cold runs above emptied the caches before each query, so only the
    // last query's data is cached now. Run the suite once more so the
    // throughput phase measures a warm node, not a refill over the network.
    for query in &suite {
        client.search(&query.body).await?;
    }

    // Closed-loop mixed load: each client runs the suite round-robin.
    let deadline = Instant::now() + Duration::from_secs(args.throughput_secs);
    let bodies: Arc<Vec<Value>> = Arc::new(suite.iter().map(|q| q.body.clone()).collect());
    let started = Instant::now();
    let mut tasks = Vec::new();
    for offset in 0..args.query_clients.max(1) {
        let client = client.clone();
        let bodies = bodies.clone();
        tasks.push(tokio::spawn(async move {
            let mut latencies = Vec::new();
            let mut i = offset;
            while Instant::now() < deadline {
                let sent = Instant::now();
                client.search(&bodies[i % bodies.len()]).await?;
                latencies.push(sent.elapsed());
                i += 1;
            }
            Ok::<_, anyhow::Error>(latencies)
        }));
    }
    let mut latencies = Vec::new();
    for task in tasks {
        latencies.extend(task.await??);
    }
    let seconds = started.elapsed().as_secs_f64();
    let throughput = Throughput {
        clients: args.query_clients,
        seconds: round(seconds),
        queries: latencies.len() as u64,
        qps: (latencies.len() as f64 / seconds).round(),
        latency: summarize(&latencies),
    };
    tracing::info!(qps = throughput.qps, p99_ms = throughput.latency.p99_ms, "throughput measured");
    Ok((results, throughput))
}

fn round(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

fn write_report(report: &Report) -> anyhow::Result<()> {
    use std::fmt::Write;
    std::fs::create_dir_all(&report.args.report_dir)?;
    let stem = report.args.report_dir.join(&report.label);
    std::fs::write(stem.with_extension("json"), serde_json::to_string_pretty(report)?)?;

    let a = &report.args;
    let mut md = String::new();
    writeln!(md, "# Benchmark: {}\n", report.label)?;
    writeln!(md, "- Target: {}", report.target)?;
    writeln!(md, "- Machine: {} cores (load generator and server share them)", report.cores)?;
    writeln!(
        md,
        "- Ingest: {} clients x {} docs per bulk, commit interval {} ms",
        a.clients, a.batch_docs, a.commit_interval_ms
    )?;
    writeln!(
        md,
        "- Cache: {} MiB in {} KiB blocks; local split copies up to {} MiB",
        a.cache_mb, a.block_kb, a.disk_cache_mb
    )?;
    writeln!(
        md,
        "- Hit counts: {}",
        if a.default_totals { "engine default (stop at 10,000)" } else { "exact" }
    )?;
    writeln!(
        md,
        "- Queries: {} cold and {} warm runs each; throughput with {} clients for {} s\n",
        a.cold_iters, a.warm_iters, a.query_clients, a.throughput_secs
    )?;

    writeln!(md, "## Ingest and index size\n")?;
    writeln!(
        md,
        "| Docs (total) | Step docs/s | Step MB/s | Bulk p50 ms | Bulk p99 ms | Splits before merge | Splits | Index MiB | Index / source | Merge s |"
    )?;
    writeln!(md, "|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|")?;
    for step in &report.steps {
        let (i, x) = (&step.ingest, &step.index);
        writeln!(
            md,
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            step.target_docs,
            i.docs_per_sec,
            i.mb_per_sec,
            i.bulk_latency.p50_ms,
            i.bulk_latency.p99_ms,
            x.splits_before_merge,
            x.splits,
            x.index_mb,
            x.size_ratio,
            x.merge_seconds
        )?;
    }

    writeln!(md, "\n## Mixed-query throughput\n")?;
    writeln!(md, "| Docs | Clients | QPS | p50 ms | p95 ms | p99 ms |")?;
    writeln!(md, "|---:|---:|---:|---:|---:|---:|")?;
    for step in &report.steps {
        let t = &step.throughput;
        writeln!(
            md,
            "| {} | {} | {} | {} | {} | {} |",
            step.target_docs, t.clients, t.qps, t.latency.p50_ms, t.latency.p95_ms, t.latency.p99_ms
        )?;
    }

    for step in &report.steps {
        writeln!(md, "\n## Queries at {} docs ({} splits)\n", step.target_docs, step.index.splits)?;
        writeln!(
            md,
            "| Query | Hits | Warm p50 ms | Warm p99 ms | Cold p50 ms | Cold max ms | Cold GETs | Cold KiB | Splits searched / pruned |"
        )?;
        writeln!(md, "|---|---:|---:|---:|---:|---:|---:|---:|---:|")?;
        for q in &step.queries {
            let cell = |v: Option<f64>| v.map_or("-".to_string(), |v| v.to_string());
            writeln!(
                md,
                "| `{}` | {} | {} | {} | {} | {} | {} | {} | {} / {} |",
                q.name,
                q.hits,
                q.warm.p50_ms,
                q.warm.p99_ms,
                cell(q.cold.map(|c| c.p50_ms)),
                cell(q.cold.map(|c| c.max_ms)),
                cell(q.cold_gets),
                cell(q.cold_kb),
                q.splits_searched.map_or("-".into(), |v| v.to_string()),
                q.splits_pruned.map_or("-".into(), |v| v.to_string()),
            )?;
        }
    }

    writeln!(md, "\n## Query definitions\n")?;
    if let Some(step) = report.steps.first() {
        for q in &step.queries {
            writeln!(md, "- `{}`: {}", q.name, q.what)?;
        }
    }
    if let Some(storage) = &report.storage {
        writeln!(md, "\n## Object-store requests over the whole run\n")?;
        writeln!(md, "```json\n{}\n```", serde_json::to_string_pretty(storage)?)?;
    }
    std::fs::write(stem.with_extension("md"), &md)?;
    println!("{md}");
    tracing::info!(report = %stem.with_extension("md").display(), "report written");
    Ok(())
}
