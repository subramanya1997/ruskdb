//! The RuskDB node: services wired together behind an Elasticsearch-style
//! REST API. The binary in `main.rs` is a thin wrapper, so tests and
//! benchmarks can run the same node in-process.

mod aliases;
pub mod api;
pub mod auth;
mod by_query;
mod cluster;
mod connections;
mod counters;
mod desired;
mod identity;
pub mod logging;
mod machine;
mod manage;
mod node;
mod pipelines;
mod resize;
mod rollover;
mod snapshots;
mod streams;
mod synonyms;
mod tasks;
pub mod templates;
mod units;
mod warnings;

pub use aliases::{AliasAction, AliasOutcome};
pub use desired::tell_when_wanted;
pub use node::{Node, NodeConfig};
pub use streams::keep_to_lifecycles;
