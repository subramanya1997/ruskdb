//! Aggregations that put documents into buckets.

pub(crate) mod auto;
pub(crate) mod composite;
pub(crate) mod counter;
pub(crate) mod filters;
pub(crate) mod grid;
mod heuristic;
pub(crate) mod histogram;
pub(crate) mod include;
pub(crate) mod matcher;
pub(crate) mod multi;
pub(crate) mod nested;
pub(crate) mod prefix;
pub(crate) mod range;
pub(crate) mod rare;
pub(crate) mod sampler;
pub(crate) mod series;
pub(crate) mod significant;
pub(crate) mod single;
mod source_text;
pub(crate) mod spans;
pub(crate) mod tally;
pub(crate) mod terms;
pub(crate) mod tuple;
pub(crate) mod variable;
