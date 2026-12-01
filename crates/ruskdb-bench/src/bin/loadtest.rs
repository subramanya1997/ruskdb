//! Sends searches at a fixed rate and reports how long they took.
//!
//!     loadtest --url http://127.0.0.1:9200 --queries queries.ndjson --rate 1000 --seconds 20
//!
//! Each line of the queries file is `{"name": "...", "path": "/index/_search", "body": {...}}`;
//! requests cycle through the lines.
//!
//! The load is open: request `n` is due at `n / rate` seconds whether or not
//! earlier ones have answered, and its latency is counted from when it was
//! due. A server that falls behind therefore shows it as latency, instead
//! of quietly receiving less load, which is what a fixed number of clients
//! each waiting for its answer would do. With `--rate 0` the clients send as
//! fast as answers come back, to find the most the server can do.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

use clap::Parser;

#[derive(Parser)]
struct Args {
    #[arg(long, default_value = "http://127.0.0.1:9200")]
    url: String,
    /// NDJSON file of `{"name", "path", "body"}`.
    #[arg(long)]
    queries: String,
    /// Requests per second to send. 0 sends as fast as answers return.
    #[arg(long, default_value_t = 1000)]
    rate: u64,
    #[arg(long, default_value_t = 20)]
    seconds: u64,
    /// Seconds of load before measuring starts.
    #[arg(long, default_value_t = 3)]
    warmup: u64,
    /// Connections. Enough that a slow answer does not hold up the next request.
    #[arg(long, default_value_t = 64)]
    connections: usize,
    #[arg(long, env = "RUSKDB_API_KEY", hide_env_values = true)]
    key: Option<String>,
}

struct Query {
    name: String,
    path: String,
    body: String,
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    match sorted.len() {
        0 => 0.0,
        n => sorted[((n as f64 * p).ceil() as usize).clamp(1, n) - 1],
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let mut queries = Vec::new();
    for line in std::fs::read_to_string(&args.queries)?.lines().filter(|l| !l.trim().is_empty()) {
        let value: serde_json::Value = serde_json::from_str(line)?;
        queries.push(Query {
            name: value["name"].as_str().unwrap_or("query").to_string(),
            path: value["path"].as_str().ok_or_else(|| anyhow::anyhow!("a query needs a path"))?.to_string(),
            body: value["body"].to_string(),
        });
    }
    anyhow::ensure!(!queries.is_empty(), "no queries in {}", args.queries);
    let queries = Arc::new(queries);
    let client = reqwest::Client::builder().pool_max_idle_per_host(args.connections).build()?;

    let started = Instant::now();
    let measure_from = Duration::from_secs(args.warmup);
    let end = Duration::from_secs(args.warmup + args.seconds);
    let next = Arc::new(AtomicU64::new(0));
    let errors = Arc::new(AtomicUsize::new(0));
    let mut workers = Vec::new();
    for _ in 0..args.connections {
        let (client, queries, next, errors) = (client.clone(), queries.clone(), next.clone(), errors.clone());
        let (url, key, rate) = (args.url.clone(), args.key.clone(), args.rate);
        workers.push(tokio::spawn(async move {
            // (which query, milliseconds) for requests due after warm-up.
            let mut samples: Vec<(usize, f64)> = Vec::new();
            loop {
                let n = next.fetch_add(1, Relaxed);
                let due = match rate {
                    0 => started.elapsed(),
                    rate => Duration::from_secs_f64(n as f64 / rate as f64),
                };
                if due >= end {
                    break;
                }
                if let Some(wait) = due.checked_sub(started.elapsed()) {
                    tokio::time::sleep(wait).await;
                }
                let which = n as usize % queries.len();
                let query = &queries[which];
                let mut request = client
                    .post(format!("{url}{}", query.path))
                    .header("content-type", "application/json")
                    .body(query.body.clone());
                if let Some(key) = &key {
                    request = request.bearer_auth(key);
                }
                let ok = match request.send().await {
                    Ok(response) if response.status().is_success() => response.bytes().await.is_ok(),
                    _ => false,
                };
                let latency = (started.elapsed() - due).as_secs_f64() * 1000.0;
                if !ok {
                    errors.fetch_add(1, Relaxed);
                } else if due >= measure_from {
                    samples.push((which, latency));
                }
            }
            samples
        }));
    }
    let mut samples: Vec<(usize, f64)> = Vec::new();
    for worker in workers {
        samples.extend(worker.await?);
    }

    let achieved = samples.len() as f64 / args.seconds as f64;
    let target = match args.rate {
        0 => "as fast as possible".to_string(),
        rate => format!("{rate}/s"),
    };
    println!(
        "sent {target} for {}s over {} connections: {achieved:.0} measured/s, {} errors",
        args.seconds,
        args.connections,
        errors.load(Relaxed)
    );
    println!("| Query | n | p50 | p95 | p99 | max |");
    println!("|---|---:|---:|---:|---:|---:|");
    let row = |name: &str, mut times: Vec<f64>| {
        times.sort_by(f64::total_cmp);
        println!(
            "| {name} | {} | {:.1} ms | {:.1} ms | {:.1} ms | {:.0} ms |",
            times.len(),
            percentile(&times, 0.50),
            percentile(&times, 0.95),
            percentile(&times, 0.99),
            times.last().copied().unwrap_or(0.0)
        );
    };
    // One row per kind of query; the file has many of each.
    let mut names: Vec<&str> = queries.iter().map(|q| q.name.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    for name in names {
        let of_kind = samples.iter().filter(|(q, _)| queries[*q].name == name);
        row(name, of_kind.map(|(_, ms)| *ms).collect());
    }
    row("all", samples.iter().map(|(_, ms)| *ms).collect());
    Ok(())
}
