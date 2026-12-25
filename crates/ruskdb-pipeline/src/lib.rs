//! Ingest pipelines: processors that change documents before they are
//! written.
//!
//! This crate knows nothing of requests, indexes or where pipelines are
//! kept. [`Pipeline::new`] reads one from its configuration, a [`Run`] takes
//! [`Document`]s through it, and [`Pipelines`] finds those that a pipeline
//! calls by name:
//!
//! ```
//! use std::sync::Arc;
//!
//! use ruskdb_common::Problem;
//! use ruskdb_pipeline::{Document, Flow, Pipeline, Pipelines, Run, Value, read, write_map};
//!
//! struct NoOthers;
//!
//! impl Pipelines for NoOthers {
//!     fn find(&self, _id: &str) -> Result<Option<Arc<Pipeline>>, Problem> {
//!         Ok(None)
//!     }
//! }
//!
//! let map = |text| match read(text) {
//!     Ok(Value::Map(map)) => map,
//!     _ => panic!("not an object"),
//! };
//! let config = map(r#"{"processors":[{"grok":{"field":"line","patterns":["%{IP:ip} %{INT:ms:int}"]}}]}"#);
//! let scripts = Default::default();
//! let pipeline = Pipeline::new("times", &config, &scripts)?;
//! let mut document = Document::new("logs", Some("1"), map(r#"{"line":"10.0.0.1 37"}"#))?;
//! let flow = Run::new(&NoOthers, &scripts).pipeline(&pipeline, &mut document)?;
//! assert_eq!(flow, Flow::Next);
//! let mut json = String::new();
//! write_map(document.source(), &mut json);
//! assert_eq!(json, r#"{"line":"10.0.0.1 37","ip":"10.0.0.1","ms":37}"#);
//! # Ok::<(), Problem>(())
//! ```
//!
//! Pipelines and documents come from whoever may call the API. A run is
//! bounded in time, in how deep pipelines call each other and in how large
//! documents grow; expressions run in linear time or for a bounded number of
//! steps.

mod config;
mod document;
mod error;
mod path;
mod pipeline;
mod processors;
mod run;
mod stats;
mod template;
mod value;

pub use document::{Document, METADATA};
pub use error::CIRCULAR;
pub use pipeline::{Condition, MOST_ROOM, Pipeline, Step};
pub use processors::names;
pub use run::{Failed, FailedAt, Flow, MAX_ROOM, MAX_TIME, Pipelines, Run, Seen, Status};
pub use stats::{Counted, Counter, PipelineCounters, Stats, StepName};
pub use value::{Map, Unreadable, Value, escape, read, read_first, write_map, write_members, write_text};
