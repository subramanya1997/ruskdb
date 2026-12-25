//! The read path: Elasticsearch query DSL parsing, split pruning, concurrent
//! fan-out across splits, and merging of hits and aggregations.

mod aggs;
mod fuzzy;
mod highlight;
mod leaf;
mod limits;
mod phrase;
mod query;
mod request;
mod service;
pub mod suggest;
mod term;
mod words;

pub use highlight::HighlightSpec;
pub use query::{Built, QueryBuilder, changes_with_time};
pub use request::{
    About, Hit, SearchRequest, SearchResponse, SearchStats, SortSpec, SourceFilter, TrackTotal,
};
pub use service::{Scope, SearchConfig, SearchService, SuggestResponse};
