//! Every type of aggregation there is, by name.

use ruskdb_common::Result;

use super::bucket::auto::AutoHistogram;
use super::bucket::composite::Composite;
use super::bucket::filters::{Filters, Matrix};
use super::bucket::histogram::Histogram;
use super::bucket::multi::MultiTerms;
use super::bucket::nested::Nested;
use super::bucket::prefix::Prefixes;
use super::bucket::range::Ranges;
use super::bucket::rare::RareTerms;
use super::bucket::sampler::{RandomSampler, Sampler};
use super::bucket::series::TimeSeries;
use super::bucket::significant::Significant;
use super::bucket::single::Single;
use super::bucket::terms::Terms;
use super::bucket::variable::VariableHistogram;
use super::metric::cardinality::Cardinality;
use super::metric::matrix::MatrixStats;
use super::metric::percentiles::Percentiles;
use super::metric::scripted::ScriptedMetric;
use super::metric::stats::{StatsAgg, Want};
use super::metric::strings::StringStats;
use super::metric::top::{TopHits, TopMetrics};
use super::metric::weighted::WeightedAvg;
use super::options::{Options, not_yet};
use super::pipeline;
use super::tree::{Aggregation, What};

/// What can be asked for.
pub(crate) const KINDS: &[&str] = &[
    "adjacency_matrix",
    "auto_date_histogram",
    "avg",
    "boxplot",
    "cardinality",
    "composite",
    "date_histogram",
    "date_range",
    "diversified_sampler",
    "extended_stats",
    "filter",
    "filters",
    "global",
    "histogram",
    "ip_prefix",
    "ip_range",
    "matrix_stats",
    "max",
    "median_absolute_deviation",
    "min",
    "missing",
    "multi_terms",
    "nested",
    "percentile_ranks",
    "percentiles",
    "random_sampler",
    "range",
    "rare_terms",
    "reverse_nested",
    "sampler",
    "scripted_metric",
    "significant_terms",
    "significant_text",
    "stats",
    "string_stats",
    "sum",
    "terms",
    "time_series",
    "top_hits",
    "top_metrics",
    "value_count",
    "variable_width_histogram",
    "weighted_avg",
];

/// What Elasticsearch has besides those.
const MISSING: &[&str] = &[
    "bucket_correlation",
    "bucket_count_ks_test",
    "categorize_text",
    "change_point",
    "children",
    "frequent_item_sets",
    "geo_bounds",
    "geo_centroid",
    "geo_distance",
    "geo_line",
    "geohash_grid",
    "geohex_grid",
    "geotile_grid",
    "inference",
    "moving_percentiles",
    "parent",
    "rate",
    "roaring_bitmap",
    "t_test",
];

/// Reads the options of an aggregation called `name`. `None` if there is no
/// such `kind`.
pub(crate) fn parse(kind: &str, name: &str, options: &Options<'_>) -> Result<Option<What>> {
    fn leaf(what: impl Aggregation + 'static) -> Result<Option<What>> {
        Ok(Some(What::Leaf(Box::new(what))))
    }
    fn agg(what: impl Aggregation + 'static) -> Result<Option<What>> {
        Ok(Some(What::Agg(Box::new(what))))
    }
    match kind {
        "value_count" => leaf(StatsAgg::parse(Want::Count, name, options)?),
        "min" => leaf(StatsAgg::parse(Want::Min, name, options)?),
        "max" => leaf(StatsAgg::parse(Want::Max, name, options)?),
        "sum" => leaf(StatsAgg::parse(Want::Sum, name, options)?),
        "avg" => leaf(StatsAgg::parse(Want::Avg, name, options)?),
        "stats" => leaf(StatsAgg::parse(Want::Stats, name, options)?),
        "extended_stats" => leaf(StatsAgg::parse(Want::Extended, name, options)?),
        "cardinality" => leaf(Cardinality::parse(name, options)?),
        "percentiles" | "percentile_ranks" | "median_absolute_deviation" | "boxplot" => {
            leaf(Percentiles::parse(kind, name, options)?)
        }
        "weighted_avg" => leaf(WeightedAvg::parse(options)?),
        "matrix_stats" => leaf(MatrixStats::parse(options)?),
        "string_stats" => leaf(StringStats::parse(options)?),
        // What is below it is taken, but there is no answer of it.
        "scripted_metric" => agg(ScriptedMetric::parse(options)?),
        "top_hits" => leaf(TopHits::parse(name, options)?),
        "top_metrics" => leaf(TopMetrics::parse(options)?),
        "filter" => agg(Single::filter(options)),
        "filters" => agg(Filters::parse(name, options)?),
        "adjacency_matrix" => agg(Matrix::parse(name, options)?),
        "global" => agg(Single::global(name, options)?),
        "missing" => agg(Single::missing(options)?),
        "nested" => agg(Nested::down(name, options)?),
        "reverse_nested" => agg(Nested::up(name, options)?),
        "range" => agg(Ranges::numbers(name, options)?),
        "date_range" => agg(Ranges::dates(name, options)?),
        "ip_range" => agg(Ranges::addresses(name, options)?),
        "histogram" => agg(Histogram::numbers(name, options)?),
        "date_histogram" => agg(Histogram::dates(name, options)?),
        "auto_date_histogram" => agg(AutoHistogram::parse(name, options)?),
        "variable_width_histogram" => agg(VariableHistogram::parse(name, options)?),
        "significant_terms" => agg(Significant::parse(name, options)?),
        "significant_text" => leaf(Significant::parse_text(name, options)?),
        "multi_terms" => agg(MultiTerms::parse(name, options)?),
        "composite" => agg(Composite::parse(name, options)?),
        "terms" => agg(Terms::parse(name, options)?),
        "rare_terms" => agg(RareTerms::parse(name, options)?),
        "time_series" => agg(TimeSeries::parse(name, options)?),
        "ip_prefix" => agg(Prefixes::parse(options)?),
        "sampler" => agg(Sampler::parse(name, options, false)?),
        "diversified_sampler" => agg(Sampler::parse(name, options, true)?),
        "random_sampler" => agg(RandomSampler::parse(name, options)?),
        kind if MISSING.contains(&kind) => Err(not_yet(format!("Aggregation type [{kind}]"))),
        kind => Ok(pipeline::parse(kind, name, options)?.map(What::Pipeline)),
    }
}
