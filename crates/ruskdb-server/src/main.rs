//! The `ruskdb` binary.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use clap::{Parser, Subcommand};
use ruskdb_server::logging::{self, LogFormat};
use ruskdb_server::{Node, NodeConfig, api};

#[derive(Parser)]
#[command(name = "ruskdb", version, about = "Search engine on object storage")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run a node serving the REST API.
    Serve(ServeArgs),
}

#[derive(clap::Args)]
struct ServeArgs {
    /// Address to listen on.
    #[arg(long, env = "RUSKDB_LISTEN", default_value = "127.0.0.1:9200")]
    listen: SocketAddr,

    /// Where data lives: s3://bucket/prefix, r2://account-id/bucket/prefix,
    /// or a local directory. S3 and R2 credentials come from AWS_* variables.
    #[arg(long, env = "RUSKDB_STORAGE", default_value = "./data")]
    storage: String,

    /// Scratch directory for building splits. Holds nothing durable.
    #[arg(long, env = "RUSKDB_SCRATCH_DIR")]
    scratch_dir: Option<PathBuf>,

    /// Longest a write waits before its split is committed, in milliseconds.
    #[arg(long, default_value_t = 1000)]
    commit_interval_ms: u64,

    /// Memory for the block cache, in MiB.
    #[arg(long, env = "RUSKDB_CACHE_MB", default_value_t = 1024)]
    cache_mb: u64,

    /// Cache block size, in KiB.
    #[arg(long, default_value_t = 1024)]
    block_size_kb: u64,

    /// Indexing threads per active index. Defaults to half the cores, at most 8.
    #[arg(long)]
    indexing_threads: Option<usize>,

    /// Disable background merging of small splits.
    #[arg(long)]
    no_compaction: bool,

    /// Upload splits with several segments instead of merging each to one.
    /// Faster ingest, more object-store requests per cold query.
    #[arg(long)]
    multi_segment_splits: bool,

    /// Add this median delay to every object-store read, to imitate a remote
    /// bucket when benchmarking against local disk. Milliseconds.
    #[arg(long, default_value_t = 0)]
    simulated_latency_ms: u64,

    /// Log searches slower than this at warn level. Milliseconds.
    #[arg(long, default_value_t = 1000)]
    slow_query_ms: u64,

    /// Require API keys. This value is the root admin key; create further
    /// keys in the console at /_ui. Prefer the environment variable, so the
    /// secret stays out of shell history and process listings.
    #[arg(long, env = "RUSKDB_ADMIN_KEY", hide_env_values = true)]
    admin_key: Option<String>,

    /// Local disk for copies of splits, in MiB. Splits held there are read
    /// through memory mapping, which is faster than the block cache and
    /// works for an index larger than memory. 0 disables it.
    #[arg(long, env = "RUSKDB_DISK_CACHE_MB", default_value_t = 8192)]
    disk_cache_mb: u64,

    /// Directory for the disk cache. Defaults to a folder in the scratch
    /// directory.
    #[arg(long, env = "RUSKDB_DISK_CACHE_DIR")]
    disk_cache_dir: Option<PathBuf>,

    /// Do not download splits into the cache ahead of queries.
    #[arg(long)]
    no_preload: bool,

    /// Memory for finished search responses, in MiB. A repeated search is
    /// answered from here until one of its indexes changes. 0 disables it.
    #[arg(long, env = "RUSKDB_RESULT_CACHE_MB", default_value_t = 64)]
    result_cache_mb: u64,

    /// Memory for the words of texts whose mapping asks for `fielddata`, in
    /// MiB. A request that needs more than is left is refused.
    #[arg(long, env = "RUSKDB_FIELDDATA_MB", default_value_t = ruskdb_search::USUAL_FIELDDATA_BYTES >> 20)]
    fielddata_mb: u64,

    /// Cores searches may use: the threads that search a split's segments,
    /// and how many splits are searched at once across all requests.
    /// Defaults to every core.
    #[arg(long, env = "RUSKDB_SEARCH_THREADS")]
    search_threads: Option<usize>,

    /// How often manifests are re-checked in the background, in milliseconds.
    #[arg(long, default_value_t = 2000)]
    refresh_interval_ms: u64,

    /// Leave it to other nodes to delete what data streams need not keep any
    /// longer, and to begin new indexes for it in time.
    #[arg(long, env = "RUSKDB_NO_LIFECYCLES")]
    no_lifecycles: bool,

    /// Folder that repositories for snapshots of the type `fs` may be in, or
    /// below. Has to be there, on a file system that all nodes share. Can be
    /// given several times, or as a list with commas. There can be no such
    /// repository without.
    #[arg(long, env = "RUSKDB_SNAPSHOT_FOLDER", value_name = "FOLDER", value_delimiter = ',')]
    snapshot_folder: Vec<PathBuf>,

    /// Bucket that repositories for snapshots of the type `s3` may be in, as
    /// `name` or `name/prefix`, reached the same way as the storage. The
    /// bucket of the storage itself has to be named, too. Can be given
    /// several times, or as a list with commas. There can be no such
    /// repository without.
    #[arg(long, env = "RUSKDB_SNAPSHOT_BUCKET", value_name = "BUCKET", value_delimiter = ',')]
    snapshot_bucket: Vec<String>,

    /// What the node calls itself. A plan of desired nodes tells nodes apart
    /// by their names, so each needs one of its own there.
    #[arg(long, env = "RUSKDB_NODE_NAME", default_value = "ruskdb")]
    node_name: String,

    /// Tell clients that this is Elasticsearch 9: in the version and tagline
    /// at `/` and in the header `X-Elastic-Product`. Its official clients
    /// refuse to work without. The real version is always told as well.
    #[arg(long, env = "RUSKDB_ES_COMPATIBLE_INFO")]
    es_compatible_info: bool,

    #[arg(long, env = "RUSKDB_LOG_FORMAT", value_enum, default_value = "text")]
    log_format: LogFormat,
}

/// How long calculations that nobody waits for may keep the program from
/// ending.
const LAST_WORK: Duration = Duration::from_secs(5);

fn main() -> anyhow::Result<()> {
    let Command::Serve(args) = Cli::parse().command;
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let ended = runtime.block_on(serve(args));
    // What was acknowledged is in the bucket by now.
    runtime.shutdown_timeout(LAST_WORK);
    ended
}

async fn serve(args: ServeArgs) -> anyhow::Result<()> {
    logging::init(args.log_format);

    let mut config = NodeConfig::new(&args.storage);
    config.storage.cache_bytes = args.cache_mb << 20;
    config.storage.block_size = args.block_size_kb << 10;
    config.storage.simulated_latency = Duration::from_millis(args.simulated_latency_ms);
    config.ingest.commit_interval = Duration::from_millis(args.commit_interval_ms);
    if let Some(dir) = args.scratch_dir {
        config.ingest.data_dir = dir;
    }
    if let Some(threads) = args.indexing_threads {
        config.ingest.writer_threads = threads.max(1);
        config.ingest.writer_memory_bytes = threads.max(1) * (128 << 20);
    }
    if args.no_compaction {
        config.ingest.compaction = None;
    }
    config.ingest.single_segment_splits = !args.multi_segment_splits;
    config.slow_query = Duration::from_millis(args.slow_query_ms);
    // Listening on every address says nothing about how to get here.
    config.http_address = (!args.listen.ip().is_unspecified()).then(|| args.listen.to_string());

    if !args.node_name.trim().is_empty() {
        config.name = args.node_name;
    }
    config.es_compatible_info = args.es_compatible_info;
    config.lifecycles = !args.no_lifecycles;
    // A variable that is set to nothing is a list with one empty name.
    let given = |folder: &PathBuf| !folder.as_os_str().is_empty();
    config.snapshot_folders = args.snapshot_folder.into_iter().filter(given).collect();
    config.snapshot_buckets = args.snapshot_bucket.into_iter().filter(|bucket| !bucket.is_empty()).collect();

    config.admin_key = args.admin_key.filter(|key| !key.is_empty());
    if let Some(key) = &config.admin_key
        && key.len() < 16
    {
        anyhow::bail!("the admin key must be at least 16 characters");
    }
    config.search.preload_splits = !args.no_preload;
    if let Some(threads) = args.search_threads {
        config.search.search_threads = threads.max(1);
        config.search.max_concurrent_searches = threads.max(1);
    }
    config.split_cache_bytes = args.disk_cache_mb << 20;
    config.result_cache_bytes = args.result_cache_mb << 20;
    config.split_cache_dir = args.disk_cache_dir;
    ruskdb_search::limit_fielddata(args.fielddata_mb << 20);
    // A background task keeps manifests fresh, so searches need not check
    // the bucket themselves. Writes through this node are seen at once.
    let refresh = Duration::from_millis(args.refresh_interval_ms.max(100));
    config.search.manifest_staleness = refresh * 30;

    let node = Node::open(config)?;
    node.search.spawn_maintenance(refresh);
    // Indexes left in many small splits (by a load that ended just before a
    // restart, or by another node) are tidied once the node has settled.
    let tidy = node.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(20)).await;
        for index in tidy.metastore.list_indexes().await.unwrap_or_default() {
            if let Err(error) = tidy.ingest.consolidate_if_quiet(&index).await {
                tracing::warn!(index, %error, "consolidation failed");
            }
        }
        loop {
            if let Err(error) = tidy.sweep().await {
                tracing::warn!(%error, "removing leftovers of deleted indexes failed");
            }
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
    });
    tokio::spawn(ruskdb_server::tell_when_wanted(node.clone(), refresh));
    if node.config.lifecycles {
        tokio::spawn(ruskdb_server::keep_to_lifecycles(node.clone()));
    }
    if node.auth.is_none() {
        tracing::warn!("running without authentication; set RUSKDB_ADMIN_KEY before exposing this node");
    }
    let listener = tokio::net::TcpListener::bind(args.listen).await?;
    tracing::info!(
        listen = %args.listen,
        storage = %args.storage,
        version = env!("CARGO_PKG_VERSION"),
        "ruskdb listening"
    );
    // Made ready once: a router as such is made ready for each connection, with
    // all of its paths.
    let service = api::router(node.clone()).into_make_service();
    axum::serve(node.connections.of(listener), service)
        .with_graceful_shutdown({
            let node = node.clone();
            async move {
                told_to_stop().await;
                // Requests that wait for a task would hold up everything.
                node.stop_tasks();
            }
        })
        .await?;
    tracing::info!("shutting down, flushing pending writes");
    node.shutdown().await;
    Ok(())
}

/// Returns when somebody at the keyboard, or whatever supervises the process,
/// wants it to end.
async fn told_to_stop() {
    let interrupted = tokio::signal::ctrl_c();
    #[cfg(unix)]
    if let Ok(mut terminated) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        tokio::select! {
            _ = interrupted => {}
            _ = terminated.recv() => {}
        }
        return;
    }
    let _ = interrupted.await;
}
