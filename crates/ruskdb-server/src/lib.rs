//! The RuskDB node: services wired together behind an Elasticsearch-style
//! REST API. The binary in `main.rs` is a thin wrapper, so tests and
//! benchmarks can run the same node in-process.

pub mod api;
pub mod auth;
pub mod logging;
mod node;

pub use node::{Node, NodeConfig};
