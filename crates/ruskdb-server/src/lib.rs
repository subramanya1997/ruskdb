//! The RuskDB node: services wired together behind an Elasticsearch-style
//! REST API. The binary in `main.rs` is a thin wrapper, so tests and
//! benchmarks can run the same node in-process.

mod aliases;
pub mod api;
pub mod auth;
mod cluster;
pub mod logging;
mod manage;
mod node;
pub mod templates;

pub use aliases::{AliasAction, AliasOutcome};
pub use node::{Node, NodeConfig};
