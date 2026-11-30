//! The `ruskdb` binary: REST API plus the indexer, searcher and compactor roles.

use std::net::SocketAddr;

use axum::{Json, Router, routing::get};
use clap::{Parser, Subcommand};
use serde_json::{Value, json};

#[derive(Parser)]
#[command(name = "ruskdb", version, about = "Search engine on object storage")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run a node serving the REST API.
    Serve {
        /// Address to listen on.
        #[arg(long, env = "RUSKDB_LISTEN", default_value = "127.0.0.1:9200")]
        listen: SocketAddr,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();
    match Cli::parse().command {
        Command::Serve { listen } => serve(listen).await,
    }
}

async fn serve(listen: SocketAddr) -> anyhow::Result<()> {
    let app = Router::new().route("/", get(info));
    let listener = tokio::net::TcpListener::bind(listen).await?;
    tracing::info!(%listen, "ruskdb listening");
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

/// Mirrors the shape of Elasticsearch's root endpoint so clients can probe it.
async fn info() -> Json<Value> {
    Json(json!({
        "name": "ruskdb",
        "version": { "number": env!("CARGO_PKG_VERSION") },
        "tagline": "Search on object storage",
    }))
}
