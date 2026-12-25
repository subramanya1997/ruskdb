//! Every type of aggregation there is, by name.

use ruskdb_common::{Error, Problem, Result};

use super::bucket::auto::AutoHistogram;
use super::bucket::composite::Composite;
use super::bucket::filters::{Filters, Matrix};
use super::bucket::grid::Grid;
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
use super::metric::geo::Points;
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

/// Kinds of fields, as Elasticsearch names them.
type Types = &'static [&'static str];

const MOMENTS: Types = &["boolean", "date", "numeric"];
const WITH_RANGES: Types = &["boolean", "date", "numeric", "range"];
const VALUES: Types = &["boolean", "date", "ip", "keyword", "numeric"];
const WITH_POINTS: Types = &["boolean", "date", "geopoint", "ip", "keyword", "numeric"];
const EVERYTHING: Types = &["boolean", "date", "geopoint", "ip", "keyword", "numeric", "range"];
/// Of those that are not over the values of one field.
const OTHER: Types = &["other"];

/// What can be asked for, and of which fields.
pub(crate) const KINDS: &[(&str, Types)] = &[
    ("adjacency_matrix", OTHER),
    ("auto_date_histogram", MOMENTS),
    ("avg", MOMENTS),
    ("boxplot", &["numeric"]),
    ("cardinality", WITH_POINTS),
    ("composite", OTHER),
    ("date_histogram", WITH_RANGES),
    ("date_range", MOMENTS),
    ("diversified_sampler", &["boolean", "date", "keyword", "numeric"]),
    ("extended_stats", MOMENTS),
    ("filter", OTHER),
    ("filters", OTHER),
    ("geo_bounds", &["geopoint"]),
    ("geo_centroid", &["geopoint"]),
    ("geo_distance", &["geopoint"]),
    ("geohash_grid", &["geopoint"]),
    ("geotile_grid", &["geopoint"]),
    ("global", OTHER),
    ("histogram", WITH_RANGES),
    ("ip_prefix", &["ip"]),
    ("ip_range", &["ip"]),
    ("matrix_stats", OTHER),
    ("max", MOMENTS),
    ("median_absolute_deviation", &["numeric"]),
    ("min", MOMENTS),
    ("missing", EVERYTHING),
    ("multi_terms", OTHER),
    ("nested", OTHER),
    ("percentile_ranks", MOMENTS),
    ("percentiles", MOMENTS),
    ("random_sampler", OTHER),
    ("range", MOMENTS),
    ("rare_terms", VALUES),
    ("reverse_nested", OTHER),
    ("sampler", OTHER),
    ("scripted_metric", OTHER),
    ("significant_terms", VALUES),
    ("significant_text", OTHER),
    ("stats", MOMENTS),
    ("string_stats", &["keyword"]),
    ("sum", MOMENTS),
    ("terms", VALUES),
    ("time_series", OTHER),
    ("top_hits", OTHER),
    ("top_metrics", OTHER),
    ("value_count", WITH_POINTS),
    ("variable_width_histogram", &["numeric"]),
    ("weighted_avg", &["numeric"]),
];

/// What Elasticsearch has besides those.
const MISSING: &[&str] = &[
    "bucket_correlation",
    "bucket_count_ks_test",
    "categorize_text",
    "change_point",
    "children",
    "frequent_item_sets",
    "inference",
    "moving_percentiles",
    "parent",
    "rate",
    "roaring_bitmap",
    "t_test",
];

/// What Elasticsearch says to those it only has for a fee.
fn unlicensed(feature: &'static str) -> Error {
    let reason = format!("current license is non-compliant for [{feature}]");
    Problem::new(403, "security_exception", reason).with("license.expired.feature", feature).into()
}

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
        "matrix_stats" => leaf(MatrixStats::parse(name, options)?),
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
        "geo_distance" => agg(Ranges::distances(name, options)?),
        "geohash_grid" | "geotile_grid" => agg(Grid::parse(kind, name, options)?),
        "geo_bounds" => leaf(Points::bounds(options)?),
        "geo_centroid" => leaf(Points::centroid(options)?),
        "geohex_grid" => Err(unlicensed("geo-hex-agg")),
        "geo_line" => Err(unlicensed("geo-line-agg")),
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
