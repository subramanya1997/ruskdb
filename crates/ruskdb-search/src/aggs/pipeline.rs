//! Aggregations over the answers of others: over the buckets next to them,
//! or over those of the aggregation they are in.

use std::cmp::Ordering;
use std::collections::{HashMap, VecDeque};

use ruskdb_common::{Problem, Result};
use ruskdb_dates::Interval;
use ruskdb_script::{Context, Env};
use serde_json::{Map, Value};

use super::answer::{Answer, Answers, Body, Bucket, Finishing, Hits};
use super::metric::sketch::Sketch;
use super::metric::stats::Stats;
use super::metric::{by_number, or_null};
use super::options::{Options, refused, token, unparsable};
use super::order::Path;
use super::partial::Partial;
use super::script::Scripted;
use super::source::decimal;
use super::tree::{Agg, Level};
use super::value::{Format, Key, java_double};
use crate::ranking::SortValue;
use crate::request::order::members;

pub(crate) struct Pipeline {
    pub name: String,
    pub meta: Option<Value>,
    pub kind: String,
    pub what: Kind,
}

/// What to do where there is no number.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Gaps {
    Skip,
    /// Skip as well, but take the metrics of buckets without documents.
    Keep,
    Zeros,
}

pub(crate) struct Kind {
    /// What it needs. Just one, except for sorting.
    paths: Vec<Path>,
    gaps: Gaps,
    format: Format,
    does: Does,
}

enum Does {
    Beside(Beside),
    Inside(Inside),
}

/// Computes from buckets next to it.
enum Beside {
    Avg,
    Sum,
    Min,
    Max,
    Stats,
    Extended(f64),
    Percentiles { percents: Vec<f64>, keyed: bool },
}

/// Changes the buckets it is in.
enum Inside {
    /// With the milliseconds the slope is for.
    Derivative(Option<f64>),
    Sum,
    Cardinality,
    Difference(usize),
    Moving {
        window: i64,
        shift: i64,
        script: Scripted,
    },
    /// Computes from the numbers of a bucket, which the script has by these
    /// names.
    Compute(Vec<String>, Scripted),
    /// Keeps the buckets for which it says so.
    Select(Vec<String>, Scripted),
    Normalize(Method),
    /// Whether the greatest come first, for each path.
    Sort {
        descending: Vec<bool>,
        from: usize,
        size: Option<usize>,
    },
}

#[derive(Debug, Clone, Copy)]
enum Method {
    ToOne,
    ToHundred,
    Share,
    Mean,
    Deviations,
    SoftMax,
}

pub(crate) const KINDS: &[&str] = &[
    "avg_bucket",
    "sum_bucket",
    "min_bucket",
    "max_bucket",
    "stats_bucket",
    "extended_stats_bucket",
    "percentiles_bucket",
    "derivative",
    "cumulative_sum",
    "cumulative_cardinality",
    "serial_diff",
    "moving_fn",
    "normalize",
    "bucket_sort",
    "bucket_script",
    "bucket_selector",
];

fn invalid(reason: String) -> ruskdb_common::Error {
    let reason = format!("Validation Failed: 1: {reason};");
    Problem::bad("action_request_validation_exception", reason).into()
}

/// The error for something that is wrong with several options at once.
fn late(kind: &str, reason: String) -> ruskdb_common::Error {
    let cause = Problem::bad("illegal_argument_exception", reason);
    let reason = format!("Failed to build [{kind}] after last required field arrived");
    Problem::bad("x_content_parse_exception", reason).because(cause).into()
}

/// Milliseconds of `1h` or `hour`.
fn milliseconds(unit: &str) -> Result<f64> {
    let fixed = match unit {
        "second" | "1s" => "1s",
        "minute" | "1m" => "1m",
        "hour" | "1h" => "1h",
        "day" | "1d" => "1d",
        "week" | "1w" => "7d",
        "month" | "1M" => "30d",
        "quarter" | "1q" => "90d",
        "year" | "1y" => "365d",
        other => other,
    };
    match Interval::fixed(fixed) {
        Ok(Interval::Fixed(millis)) => Ok(millis as f64),
        _ => Err(refused(format!(
            "failed to parse setting [unit] with value [{unit}] as a time value: unit is missing or unrecognized"
        ))),
    }
}

/// Reads one of these, or `None` if `kind` is something else.
pub(crate) fn parse(kind: &str, name: &str, options: &Options<'_>) -> Result<Option<Kind>> {
    if !KINDS.contains(&kind) {
        return Ok(None);
    }
    // Only some of them take it in capitals.
    let in_capitals = matches!(kind, "bucket_script" | "bucket_sort" | "moving_fn");
    let gaps = options.text("gap_policy")?;
    let gaps = gaps.map(|gaps| if in_capitals { gaps.to_lowercase() } else { gaps.to_owned() });
    let gaps = match gaps.as_deref() {
        None | Some("skip") => Gaps::Skip,
        Some("keep_values") => Gaps::Keep,
        Some("insert_zeros") => Gaps::Zeros,
        Some(other) => {
            let wrong = unparsable(format!(
                "Invalid gap policy: [{other}], accepted values: [insert_zeros, skip, keep_values]"
            ));
            return Err(if in_capitals { options.failed("gap_policy", wrong) } else { wrong });
        }
    };
    if kind == "bucket_sort" {
        return parse_sort(name, options, gaps).map(Some);
    }
    if matches!(kind, "bucket_script" | "bucket_selector") {
        return parse_script(kind, options, gaps).map(Some);
    }
    let path = match options.get("buckets_path") {
        None => {
            let reason = format!("Missing required field [buckets_path] for aggregation [{name}]");
            return Err(unparsable(reason));
        }
        Some(Value::String(path)) => path,
        Some(Value::Array(list)) => match list.as_slice() {
            [Value::String(path)] => path,
            _ => {
                return Err(refused(format!(
                    "buckets_path must contain a single entry for aggregation [{name}]"
                )));
            }
        },
        Some(other) => {
            return Err(unparsable(format!("Unexpected token {} [buckets_path] in [{name}]", token(other))));
        }
    };
    let format = options.text("format")?.map(decimal).transpose()?.unwrap_or(Format::Plain);
    let does = match kind {
        "avg_bucket" => Does::Beside(Beside::Avg),
        "sum_bucket" => Does::Beside(Beside::Sum),
        "min_bucket" => Does::Beside(Beside::Min),
        "max_bucket" => Does::Beside(Beside::Max),
        "stats_bucket" => Does::Beside(Beside::Stats),
        "extended_stats_bucket" => {
            let sigma = options.number("sigma")?.unwrap_or(2.0);
            if sigma < 0.0 || sigma.is_nan() {
                return Err(refused("sigma must be a non-negative double"));
            }
            Does::Beside(Beside::Extended(sigma))
        }
        "percentiles_bucket" => {
            let percents = options.numbers("percents")?;
            let percents = percents.unwrap_or_else(|| vec![1.0, 5.0, 25.0, 50.0, 75.0, 95.0, 99.0]);
            if percents.iter().any(|percent| !(0.0..=100.0).contains(percent)) {
                return Err(refused("percents must only contain non-null doubles from 0.0-100.0 inclusive"));
            }
            let keyed = options.flag("keyed")?.unwrap_or(true);
            Does::Beside(Beside::Percentiles { percents, keyed })
        }
        "derivative" => {
            let unit = options.text("unit")?.map(milliseconds).transpose()?;
            Does::Inside(Inside::Derivative(unit))
        }
        "cumulative_sum" => Does::Inside(Inside::Sum),
        "cumulative_cardinality" => Does::Inside(Inside::Cardinality),
        "serial_diff" => match options.whole("lag")?.unwrap_or(1) {
            lag if (1..=i64::from(i32::MAX)).contains(&lag) => Does::Inside(Inside::Difference(lag as usize)),
            lag => {
                return Err(unparsable(format!(
                    "Lag must be a positive, non-zero integer.  Value supplied was{lag} in [{name}]: [lag]."
                )));
            }
        },
        "moving_fn" => {
            let window = options.whole("window")?.ok_or_else(|| options.lacks("window"))?;
            if window <= 0 {
                return Err(late(kind, "[window] must be a positive, non-zero integer.".into()));
            }
            let script = Scripted::parse(options, Context::MovingFunction)?;
            let shift = options.whole("shift")?.unwrap_or(0);
            Does::Inside(Inside::Moving { window, shift, script })
        }
        "normalize" => Does::Inside(Inside::Normalize(match options.required("method")? {
            "rescale_0_1" => Method::ToOne,
            "rescale_0_100" => Method::ToHundred,
            "percent_of_sum" => Method::Share,
            "mean" => Method::Mean,
            "z-score" => Method::Deviations,
            "softmax" => Method::SoftMax,
            other => return Err(late(kind, format!("invalid method [{other}]"))),
        })),
        _ => return Ok(None),
    };
    Ok(Some(Kind { paths: vec![Path::parse(path)?], gaps, format, does }))
}

/// The numbers a script gets, by the names it has for them.
fn parse_script(kind: &str, options: &Options<'_>, gaps: Gaps) -> Result<Kind> {
    let script = match kind {
        "bucket_script" => Scripted::parse(options, Context::BucketAggregation)?,
        _ => Scripted::parse(options, Context::AggregationSelector)?,
    };
    let wrong = |value: &Value| {
        let reason = format!("[{kind}] buckets_path doesn't support values of type: {}", token(value));
        ruskdb_common::Error::from(Problem::bad("x_content_parse_exception", reason))
    };
    let path = |value: &Value| match value {
        Value::String(path) => Path::parse(path),
        Value::Number(_) | Value::Bool(_) => Path::parse(&value.to_string()),
        other => Err(wrong(other)),
    };
    let (names, paths) = match options.get("buckets_path") {
        None => return Err(options.lacks("buckets_path")),
        Some(one @ Value::String(_)) => (vec!["_value".to_string()], vec![path(one)?]),
        Some(Value::Array(list)) => (
            (0..list.len()).map(|at| format!("_value{at}")).collect(),
            list.iter().map(path).collect::<Result<_>>()?,
        ),
        Some(Value::Object(map)) => {
            (map.keys().cloned().collect(), map.values().map(path).collect::<Result<_>>()?)
        }
        Some(other) => return Err(wrong(other)),
    };
    let (format, does) = match kind {
        "bucket_script" => {
            (options.text("format")?.map(decimal).transpose()?, Inside::Compute(names, script))
        }
        _ => (None, Inside::Select(names, script)),
    };
    Ok(Kind { paths, gaps, format: format.unwrap_or(Format::Plain), does: Does::Inside(does) })
}

fn parse_sort(name: &str, options: &Options<'_>, gaps: Gaps) -> Result<Kind> {
    let list = match options.get("sort") {
        None => &[][..],
        Some(Value::Array(list)) => list,
        Some(one) => std::slice::from_ref(one),
    };
    let (mut paths, mut descending) = (Vec::new(), Vec::new());
    for sort in list {
        let one = |order: &Value| match order.as_str() {
            Some("asc") => Ok(false),
            Some("desc") => Ok(true),
            _ => Err(refused(format!("Unknown SortOrder [{order}]"))),
        };
        match sort {
            Value::String(path) => {
                paths.push(Path::parse(path)?);
                // The greatest score, but the least of anything else.
                descending.push(path == "_score");
            }
            Value::Object(sorts) => {
                for (path, order) in members(sorts) {
                    paths.push(Path::parse(path)?);
                    descending.push(match order {
                        Value::Object(inner) => {
                            let inner = Options::new("bucket_sort", inner);
                            let order = inner.get("order").map_or(Ok(false), one)?;
                            inner.done()?;
                            order
                        }
                        order => one(order)?,
                    });
                }
            }
            other => {
                return Err(unparsable(format!(
                    "Unexpected token {} in the [sort] of [{name}]",
                    token(other)
                )));
            }
        }
    }
    let from = options.whole("from")?.unwrap_or(0);
    let from = usize::try_from(from).map_err(|_| {
        options.failed("from", refused(format!("[from] must be a non-negative integer: [{from}]")))
    })?;
    let size = match options.whole("size")? {
        Some(size) if size <= 0 => {
            return Err(
                options.failed("size", refused(format!("[size] must be a positive integer: [{size}]")))
            );
        }
        size => size.map(|size| size as usize),
    };
    Ok(Kind {
        paths,
        gaps,
        format: Format::Plain,
        does: Does::Inside(Inside::Sort { descending, from, size }),
    })
}

impl Path {
    /// Whether it says something about the bucket itself.
    fn is_own(&self) -> bool {
        matches!(self.text.as_str(), "_count" | "_key")
    }
}

/// Checks the pipeline aggregations of a level, which is inside `parent`.
pub(crate) fn check(level: &Level, parent: Option<&Agg>) -> Result<()> {
    if level.pipelines.is_empty() {
        return Ok(());
    }
    for pipeline in &level.pipelines {
        for path in &pipeline.what.paths {
            check_path(level, path)?;
        }
    }
    ordered(level)?;
    for pipeline in &level.pipelines {
        let (name, kind) = (&pipeline.name, &pipeline.kind);
        match &pipeline.what.does {
            Does::Beside(_) => {
                let path = &pipeline.what.paths[0];
                if !leads_to_buckets(level, path) {
                    return Err(invalid(format!(
                        "Unable to find unqualified multi-bucket aggregation in buckets_path. Path must include a \
                         multi-bucket aggregation for aggregation [{name}] found for buckets path: {}",
                        path.text
                    )));
                }
            }
            Does::Inside(Inside::Sort { descending, from: 0, size: None }) if descending.is_empty() => {
                return Err(invalid(format!(
                    "[{name}] is configured to perform nothing. Please set either of [sort, size, from] to use \
                     bucket_sort"
                )));
            }
            Does::Inside(
                Inside::Sort { .. } | Inside::Normalize(_) | Inside::Compute(..) | Inside::Select(..),
            ) => {
                if parent.is_none() {
                    return Err(invalid(format!(
                        "{kind} aggregation [{name}] must be declared inside of another aggregation"
                    )));
                }
            }
            Does::Inside(_) => {
                if parent.is_none_or(|parent| !parent.what.is_histogram()) {
                    let none = if parent.is_none() { " but doesn't have a parent" } else { "" };
                    return Err(invalid(format!(
                        "{kind} aggregation [{name}] must have a histogram, date_histogram or auto_date_histogram \
                         as parent{none}"
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Whether a path goes through an aggregation of which it takes all buckets.
/// One that ends with a bucket by its key does so as well.
fn leads_to_buckets(level: &Level, path: &Path) -> bool {
    let mut level = level;
    for (at, (name, key)) in path.steps.iter().enumerate() {
        let Some(agg) = level.aggs.iter().find(|agg| agg.name == *name) else { return false };
        if agg.what.has_buckets() && (key.is_none() || at + 1 == path.steps.len()) {
            return true;
        }
        if !agg.what.has_buckets() && !agg.what.is_single_bucket() {
            return false;
        }
        level = &agg.subs;
    }
    false
}

fn check_path(level: &Level, path: &Path) -> Result<()> {
    if path.is_own() {
        return Ok(());
    }
    let (first, rest) = path.steps.split_first().ok_or_else(|| refused("Empty path"))?;
    let Some(mut agg) = level.aggs.iter().find(|agg| agg.name == first.0) else {
        return match level.pipelines.iter().any(|pipeline| pipeline.name == first.0) {
            true => Ok(()),
            false => Err(invalid(format!("No aggregation found for path [{}]", path.text))),
        };
    };
    for (at, (name, _)) in rest.iter().enumerate() {
        let last = at + 1 == rest.len();
        if last && (name == "_count" || name == "_key") {
            return Ok(());
        }
        if let Some(sub) = agg.subs.aggs.iter().find(|sub| sub.name == *name) {
            agg = sub;
        } else if !last || !agg.subs.pipelines.iter().any(|sub| sub.name == *name) {
            return Err(invalid(format!("No aggregation [{name}] found for path [{}]", path.text)));
        }
    }
    Ok(())
}

/// The pipeline aggregations of a level in the order they run in: that of the
/// request, but for those that another one needs, which run just before it.
fn ordered(level: &Level) -> Result<Vec<&Pipeline>> {
    #[derive(Clone, Copy, PartialEq)]
    enum Is {
        New,
        Waiting,
        Placed,
    }
    let all = &level.pipelines;
    let known: HashMap<&str, usize> = all.iter().zip(0..).map(|(one, at)| (one.name.as_str(), at)).collect();
    let mut order = Vec::with_capacity(all.len());
    let mut states = vec![Is::New; all.len()];
    // Those that wait for others, with how many of their paths are seen to.
    let mut waiting: Vec<(usize, usize)> = Vec::new();
    for first in 0..all.len() {
        if states[first] == Is::New {
            states[first] = Is::Waiting;
            waiting.push((first, 0));
        }
        while let Some((at, seen)) = waiting.last_mut() {
            let Some(path) = all[*at].what.paths.get(*seen) else {
                states[*at] = Is::Placed;
                order.push(&all[*at]);
                waiting.pop();
                continue;
            };
            *seen += 1;
            let Some(&needed) = known.get(path.steps[0].0.as_str()).filter(|_| !path.is_own()) else {
                continue;
            };
            match states[needed] {
                Is::Placed => {}
                Is::New => {
                    states[needed] = Is::Waiting;
                    waiting.push((needed, 0));
                }
                Is::Waiting => {
                    let name = &all[needed].name;
                    return Err(invalid(format!(
                        "Cyclical dependency found with pipeline aggregator [{name}]"
                    )));
                }
            }
        }
    }
    Ok(order)
}

/// What Elasticsearch calls an answer in errors.
fn class_name(answer: &Answer) -> String {
    match answer.kind {
        "sterms" => "StringTerms".into(),
        "lterms" => "LongTerms".into(),
        "dterms" => "DoubleTerms".into(),
        "sum" => "Sum".into(),
        kind => {
            let words = kind.split('_').map(|word| {
                let (first, rest) = word.split_at(word.len().min(1));
                first.to_uppercase() + rest
            });
            format!("Internal{}", words.collect::<String>())
        }
    }
}

fn no_number(what: &str, name: &str) -> ruskdb_common::Error {
    refused(format!(
        "buckets_path must reference either a number value or a single value numeric metric aggregation, got: \
         [{what}] at aggregation [{name}]"
    ))
}

/// The aggregation that a bucket belongs to.
#[derive(Clone, Copy)]
struct Of<'a> {
    name: &'a str,
    kind: &'static str,
}

/// The key of a bucket as a number, for a path that ends in `at`.
fn key_number(bucket: &Bucket, of: Of<'_>, at: &str) -> Result<Option<f64>> {
    let class = match (of.kind, &bucket.key) {
        ("date_histogram" | "auto_date_histogram", _) => "ZonedDateTime",
        ("composite", _) => "ArrayMap",
        ("ip_prefix", _) => "BytesRef",
        ("geohash_grid" | "geotile_grid", _) => "GeoPoint",
        (_, Key::Many(_)) => "ArrayList",
        (_, Key::Missing | Key::Text(_) | Key::Address(_)) => "String",
        (_, key) => return Ok(key.number()),
    };
    Err(no_number(class, at))
}

/// The name of a bucket, by which paths and `keys` have it.
fn key_text(bucket: &Bucket) -> String {
    if let Some(name) = &bucket.name {
        return name.clone();
    }
    if let Some(Value::String(text)) = bucket.json.get("key_as_string") {
        return text.clone();
    }
    match &bucket.key {
        Key::Double(number) => java_double(number.get()),
        key => match key.to_json() {
            Value::String(text) => text,
            other => other.to_string(),
        },
    }
}

/// What a path that ends in `property` finds in the last bucket it leads to.
fn inside(bucket: &Bucket, property: Option<&str>, path: &Path, parent: Of<'_>) -> Result<Option<f64>> {
    match property {
        None => Err(no_number("Bucket", parent.name)),
        Some("_count" | "doc_count") => Ok(Some(bucket.count as f64)),
        Some("_key") => key_number(bucket, parent, parent.name),
        // `sales.price` is another way to write `sales>price`.
        Some(name) => {
            let path = Path { property: None, ..path.clone() };
            resolve(bucket, &[(name.to_owned(), None)], &path, parent)
        }
    }
}

/// The number that `property` says of the only document of an aggregation
/// `name`.
fn of_document(hits: &Hits, name: &str, property: &str) -> Result<Option<f64>> {
    if hits.list.len() > 1 {
        return Err(refused(format!(
            "property paths for top_hits [{name}] require configuring it with size to 1"
        )));
    }
    let Some((found, hit)) = hits.list.first() else { return Ok(None) };
    let unknown = || refused(format!("path not supported for [{name}]: [{property}]"));
    let mut words = property.split('.');
    match words.next().unwrap_or_default().to_ascii_lowercase().as_str() {
        "_score" => Ok(Some(found.score.map_or(f64::NAN, f64::from))),
        // With one there is no need to say which.
        "_sort" => match found.sort.as_slice() {
            [SortValue::Text(_)] => Err(no_number("String", name)),
            [only] => Ok(Some(only.number())),
            several => Err(refused(format!(
                "property path for top_hits [{name}] requires a single sort value, got {}",
                several.len()
            ))),
        },
        "_source" => {
            let source = hit.as_ref().and_then(|hit| hit.get("_source"));
            let value = words.next().and_then(|field| source?.get(field)).ok_or_else(unknown)?;
            match value {
                Value::Number(number) => Ok(number.as_f64()),
                Value::String(_) => Err(no_number("String", name)),
                Value::Bool(_) => Err(no_number("Boolean", name)),
                Value::Array(_) => Err(no_number("ArrayList", name)),
                Value::Object(_) => Err(no_number("LinkedHashMap", name)),
                Value::Null => Err(unknown()),
            }
        }
        _ => Err(unknown()),
    }
}

/// The number a path leads to from a bucket of `parent`. `None` if there is
/// nothing there, which is not the same as what is no number.
fn resolve(
    bucket: &Bucket,
    steps: &[(String, Option<String>)],
    path: &Path,
    parent: Of<'_>,
) -> Result<Option<f64>> {
    let property = path.property.as_deref();
    let (mut count, mut subs, mut within) = (bucket.count, &bucket.subs, (bucket, parent));
    if steps.is_empty() {
        return inside(bucket, property, path, parent);
    }
    for (at, (name, key)) in steps.iter().enumerate() {
        let last = at + 1 == steps.len();
        match name.as_str() {
            "_count" if last => return Ok(Some(count as f64)),
            "_key" if last => {
                let (bucket, of) = within;
                return key_number(bucket, of, if at == 0 { "_key" } else { of.name });
            }
            _ => {}
        }
        let Some(answer) = subs.get(name) else { return Ok(None) };
        let of = Of { name, kind: answer.kind };
        let next = match (&answer.body, key) {
            (Body::Metric(numbers), _) if last => {
                return match answer.numeric(property) {
                    Some(number) => Ok(Some(number)),
                    None if answer.kind == "scripted_metric" => Err(no_number(&class_name(answer), name)),
                    None if property.is_none() && numbers.len() > 1 => Err(refused(format!(
                        "buckets_path must reference either a number value or a single value numeric metric \
                         aggregation, but [{name}] contains multiple values. Please specify which to use."
                    ))),
                    None => Err(refused(format!(
                        "path not supported for [{name}]: [{}].",
                        property.unwrap_or_default()
                    ))),
                };
            }
            (Body::Single(_), _) if last && property.is_none() => {
                return Err(no_number(&class_name(answer), name));
            }
            (Body::Single(_), _) if last => {
                return match answer.numeric(property) {
                    None => Err(refused(format!("path not supported for [{name}]: [{}].", path.text))),
                    number => Ok(number),
                };
            }
            (Body::Single(inner), _) => &**inner,
            (Body::Buckets { list, .. }, Some(key)) => {
                let Some(found) = list.iter().find(|bucket| key_text(bucket) == *key) else {
                    return Ok(None);
                };
                if last {
                    return inside(found, property, path, of);
                }
                found
            }
            (Body::Buckets { list, .. }, None) => {
                return match property {
                    Some("_bucket_count") if last => Ok(Some(list.len() as f64)),
                    None if last => Err(no_number(&class_name(answer), name)),
                    _ => Err(no_number("Object[]", name)),
                };
            }
            (Body::Hits(hits), _) if last => {
                let Some(property) = property else { return Err(no_number(&class_name(answer), name)) };
                return of_document(hits, name, property);
            }
            _ => return Err(no_number(&class_name(answer), name)),
        };
        (count, subs, within) = (next.count, &next.subs, (next, of));
    }
    Ok(None)
}

impl Kind {
    pub fn paths(&self) -> &[Path] {
        &self.paths
    }

    pub fn script(&self) -> Option<&Scripted> {
        match &self.does {
            Does::Inside(
                Inside::Moving { script, .. } | Inside::Compute(_, script) | Inside::Select(_, script),
            ) => Some(script),
            _ => None,
        }
    }

    /// What all its paths find for a bucket.
    fn numbers(&self, bucket: &Bucket, parent: Of<'_>) -> Result<Vec<Option<f64>>> {
        self.paths.iter().map(|path| self.number(bucket, &path.steps, path, parent)).collect()
    }

    /// The number for a bucket, with gaps treated as asked.
    fn number(
        &self,
        bucket: &Bucket,
        steps: &[(String, Option<String>)],
        path: &Path,
        parent: Of<'_>,
    ) -> Result<Option<f64>> {
        let Some(number) = resolve(bucket, steps, path, parent)? else { return Ok(None) };
        // A bucket without documents is a gap, whatever its metrics say. Its
        // count is not.
        let is_count = matches!(steps, [(name, _)] if name == "_count");
        let is_gap = !number.is_finite() || (bucket.count == 0 && self.gaps != Gaps::Keep);
        Ok(Some(match self.gaps {
            _ if is_count || !is_gap => number,
            Gaps::Zeros => 0.0,
            Gaps::Skip | Gaps::Keep => f64::NAN,
        }))
    }
}

/// Runs the aggregations of a level that compute from the ones next to
/// them, and adds their answers.
pub(crate) fn run_beside(level: &Level, answers: &mut Answers) -> Result<()> {
    for pipeline in ordered(level)? {
        let Does::Beside(does) = &pipeline.what.does else { continue };
        let path = &pipeline.what.paths[0];
        let mut found = Vec::new();
        gather(pipeline, answers, &path.steps, &mut found)?;
        let answer = summarize(does, &pipeline.what.format, found);
        answers.push(&pipeline.name, pipeline.meta.as_ref(), answer);
    }
    Ok(())
}

/// The numbers of all buckets a path leads through, with the buckets' names.
fn gather(
    pipeline: &Pipeline,
    answers: &Answers,
    steps: &[(String, Option<String>)],
    found: &mut Vec<(String, f64)>,
) -> Result<()> {
    let Some(((name, key), rest)) = steps.split_first() else { return Ok(()) };
    let Some(answer) = answers.get(name) else { return Ok(()) };
    let of = Of { name, kind: answer.kind };
    match &answer.body {
        Body::Single(bucket) => gather(pipeline, &bucket.subs, rest, found),
        Body::Buckets { list, .. } => {
            for bucket in list {
                let text = key_text(bucket);
                if key.as_ref().is_some_and(|key| *key != text) {
                    continue;
                }
                match pipeline.what.number(bucket, rest, &pipeline.what.paths[0], of)? {
                    Some(number) if !number.is_nan() => found.push((text, number)),
                    _ => {}
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn summarize(does: &Beside, format: &Format, found: Vec<(String, f64)>) -> Answer {
    let numbers = || found.iter().map(|(_, number)| *number);
    let extreme = |best: Option<f64>| {
        let keys: Vec<&str> =
            found.iter().filter(|(_, number)| Some(*number) == best).map(|(key, _)| key.as_str()).collect();
        let mut answer = Answer::number("bucket_metric_value", best.unwrap_or(f64::NAN), format);
        answer.json.insert("keys".into(), keys.into());
        answer
    };
    match does {
        Beside::Avg => {
            let sum: f64 = numbers().sum();
            Answer::number("simple_value", sum / found.len() as f64, format)
        }
        Beside::Sum => Answer::number("simple_value", numbers().fold(0.0, |sum, n| sum + n), format),
        Beside::Min => extreme(numbers().reduce(f64::min)),
        Beside::Max => extreme(numbers().reduce(f64::max)),
        Beside::Stats | Beside::Extended(_) => {
            let mut stats = Stats::default();
            numbers().for_each(|number| stats.add(number));
            match does {
                Beside::Extended(sigma) => stats.answer("extended_stats_bucket", Some(*sigma), format),
                _ => stats.answer("stats_bucket", None, format),
            }
        }
        Beside::Percentiles { percents, keyed } => {
            let mut sorted: Vec<f64> = numbers().collect();
            sorted.sort_unstable_by(f64::total_cmp);
            let at = |percent: f64| {
                // The closest there is, halves upwards.
                let place = (percent / 100.0 * (sorted.len() as f64 - 1.0) + 0.5).floor().max(0.0);
                sorted.get(place as usize).copied().unwrap_or(f64::NAN)
            };
            let list: Vec<(f64, f64)> = percents.iter().map(|&percent| (percent, at(percent))).collect();
            let json = Map::from_iter([("values".to_string(), by_number(&list, *keyed, format))]);
            let named = list.iter().map(|(percent, number)| (java_double(*percent), *number));
            Answer::metric("percentiles_bucket", json, named.collect())
        }
    }
}

/// Runs the aggregations of a level that change the buckets they are in.
/// `name` is the name of the aggregation with the buckets.
pub(crate) fn run_inside(
    level: &Level,
    name: &str,
    answer: &mut Answer,
    finishing: &Finishing<'_>,
) -> Result<()> {
    for pipeline in ordered(level)? {
        let Does::Inside(does) = &pipeline.what.does else { continue };
        let class = class_name(answer);
        let of = Of { name, kind: answer.kind };
        let Body::Buckets { list, .. } = &mut answer.body else {
            return Err(refused(format!(
                "Expected a multi bucket aggregation but got [{class}] for aggregation [{}]",
                pipeline.name
            )));
        };
        change(pipeline, does, of, list, finishing)?;
    }
    Ok(())
}

/// Gives a script the numbers of a bucket.
fn put(names: &[String], numbers: &[Option<f64>], env: &mut Env) {
    names.iter().zip(numbers).for_each(|(name, number)| env.set_param(name, *number));
}

fn change(
    pipeline: &Pipeline,
    does: &Inside,
    parent: Of<'_>,
    buckets: &mut Vec<Bucket>,
    finishing: &Finishing<'_>,
) -> Result<()> {
    let what = &pipeline.what;
    match does {
        Inside::Sort { descending, from, size } => {
            return sort(what, parent, buckets, descending, *from, *size);
        }
        Inside::Compute(names, script) => {
            let mut script = script.start(finishing)?;
            for bucket in buckets {
                let numbers = what.numbers(bucket, parent)?;
                let is_gap = numbers.iter().any(|number| number.is_none_or(f64::is_nan));
                if is_gap && what.gaps != Gaps::Zeros {
                    continue;
                }
                if let Some(number) = script.with(|env| put(names, &numbers, env), Env::run_number)? {
                    let answer = Answer::number("simple_value", number, &what.format);
                    bucket.subs.push(&pipeline.name, pipeline.meta.as_ref(), answer);
                }
            }
            return Ok(());
        }
        Inside::Select(names, script) => {
            let mut script = script.start(finishing)?;
            for bucket in std::mem::take(buckets) {
                let numbers = what.numbers(&bucket, parent)?;
                if script.with(|env| put(names, &numbers, env), Env::run_bool)? {
                    buckets.push(bucket);
                }
            }
            return Ok(());
        }
        _ => {}
    }
    let path = &what.paths[0];
    let steps = &path.steps[..];
    if let Inside::Cardinality = does {
        return add_sketches(pipeline, path, buckets);
    }
    let numbers =
        buckets.iter().map(|bucket| what.number(bucket, steps, path, parent)).collect::<Result<Vec<_>>>()?;
    let mut put = |at: usize, answer: Answer| {
        buckets[at].subs.push(&pipeline.name, pipeline.meta.as_ref(), answer);
    };
    let simple = |number: f64| Answer::number("simple_value", number, &what.format);
    match does {
        Inside::Sort { .. } | Inside::Cardinality | Inside::Compute(..) | Inside::Select(..) => {}
        Inside::Derivative(unit) => {
            let keys: Vec<Option<f64>> = buckets.iter().map(|bucket| bucket.key.number()).collect();
            for at in 1..numbers.len() {
                let (Some(before), Some(now)) = (numbers[at - 1], numbers[at]) else { continue };
                let slope = now - before;
                let mut answer = Answer::number("derivative", slope, &what.format);
                if let (Some(unit), Some(from), Some(to)) = (unit, keys[at - 1], keys[at]) {
                    // Units may be larger than the distance.
                    let units = (to - from) / unit;
                    if units > 0.0 {
                        let slope = slope / units;
                        answer.json.insert("normalized_value".into(), or_null(slope));
                        if let Some(text) = what.format.number(slope).filter(|_| slope.is_finite()) {
                            answer.json.insert("normalized_value_as_string".into(), text.into());
                        }
                        answer.add_number("normalized_value", slope);
                    }
                }
                buckets[at].subs.push(&pipeline.name, pipeline.meta.as_ref(), answer);
            }
        }
        Inside::Sum => {
            let mut sum = 0.0;
            for (at, number) in numbers.into_iter().enumerate() {
                sum += number.filter(|number| number.is_finite()).unwrap_or(0.0);
                put(at, simple(sum));
            }
        }
        Inside::Difference(lag) => {
            let mut window: VecDeque<f64> = VecDeque::new();
            for (at, number) in numbers.into_iter().enumerate() {
                let now = number.unwrap_or(f64::NAN);
                window.push_back(now);
                if window.len() > *lag {
                    let before = window.pop_front().unwrap_or(f64::NAN);
                    if !now.is_nan() && !before.is_nan() {
                        put(at, simple(now - before));
                    }
                }
            }
        }
        Inside::Moving { window, shift, script } => {
            let mut script = script.start(finishing)?;
            let known: Vec<f64> = numbers.iter().flatten().copied().filter(|n| !n.is_nan()).collect();
            let clamp = |place: i64| place.clamp(0, known.len() as i64) as usize;
            let mut place = 0i64;
            // Windows may overlap a lot.
            let mut work = 0;
            for (at, number) in numbers.iter().enumerate() {
                if number.is_none_or(f64::is_nan) {
                    continue;
                }
                let end = place.saturating_add(*shift);
                let values = &known[clamp(end.saturating_sub(*window))..clamp(end)];
                work += values.len();
                if work > MAX_WORK {
                    return Err(refused(format!(
                        "[window] of [{}] is too large for this many buckets",
                        pipeline.name
                    )));
                }
                put(at, simple(script.next(|env| env.set_window(values), Env::run_double)?));
                place += 1;
            }
        }
        Inside::Normalize(method) => {
            let known: Vec<f64> = numbers.iter().flatten().copied().filter(|n| !n.is_nan()).collect();
            let normalize = method.over(&known);
            for (at, number) in numbers.into_iter().enumerate() {
                put(at, simple(normalize(number.unwrap_or(f64::NAN))));
            }
        }
    }
    Ok(())
}

/// Values the windows of a moving function may have in total.
const MAX_WORK: usize = 100_000_000;

impl Method {
    fn over(self, values: &[f64]) -> impl Fn(f64) -> f64 {
        let count = values.len() as f64;
        let sum: f64 = values.iter().sum();
        let mean = sum / count;
        let least = values.iter().copied().fold(f64::INFINITY, f64::min);
        let most = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let deviation = (values.iter().map(|value| (value - mean).powi(2)).sum::<f64>() / count).sqrt();
        let powers: f64 = values.iter().map(|value| value.exp()).sum();
        move |value| match self {
            Method::ToOne => (value - least) / (most - least),
            Method::ToHundred => 100.0 * (value - least) / (most - least),
            Method::Share => value / sum,
            Method::Mean => (value - mean) / (most - least),
            Method::Deviations => (value - mean) / deviation,
            Method::SoftMax => value.exp() / powers,
        }
    }
}

fn add_sketches(pipeline: &Pipeline, path: &Path, buckets: &mut [Bucket]) -> Result<()> {
    let mut all: Option<(Sketch, u32)> = None;
    for bucket in buckets {
        let (mut subs, mut found) = (&bucket.subs, None);
        for (at, (name, _)) in path.steps.iter().enumerate() {
            let Some(answer) = subs.get(name) else { break };
            match &answer.body {
                Body::Single(inner) if at + 1 < path.steps.len() => subs = &inner.subs,
                _ if answer.kind == "cardinality" => found = answer.kept.as_deref(),
                _ => {
                    let reason = format!(
                        "buckets_path must reference a cardinality aggregation, got: [{}] at aggregation [{name}]",
                        class_name(answer)
                    );
                    return Err(Problem::bad("invalid_path", reason).into());
                }
            }
        }
        if let Some((Partial::Sketch(sketch), precision)) = found {
            all = Some(match all.take() {
                None => (sketch.clone(), *precision),
                Some((before, precision)) => (before.merge(sketch.clone(), precision), precision),
            });
        }
        let count = all.as_ref().map_or(0, |(sketch, _)| sketch.count());
        let mut json = Map::from_iter([("value".to_string(), count.into())]);
        if let Some(text) = pipeline.what.format.number(count as f64) {
            json.insert("value_as_string".into(), text.into());
        }
        let answer = Answer::metric("simple_long_value", json, vec![("value".into(), count as f64)]);
        bucket.subs.push(&pipeline.name, pipeline.meta.as_ref(), answer);
    }
    Ok(())
}

fn sort(
    what: &Kind,
    parent: Of<'_>,
    buckets: &mut Vec<Bucket>,
    descending: &[bool],
    from: usize,
    size: Option<usize>,
) -> Result<()> {
    let mut with: Vec<(Bucket, Vec<Option<Key>>)> = Vec::with_capacity(buckets.len());
    for bucket in buckets.drain(..) {
        let mut keys = Vec::with_capacity(what.paths.len());
        for path in &what.paths {
            keys.push(match path.text.as_str() {
                "_key" => Some(bucket.key.clone()),
                _ => what
                    .number(&bucket, &path.steps, path, parent)?
                    .filter(|number| !number.is_nan())
                    .map(|number| Key::Double(super::value::Real::new(number))),
            });
        }
        // One that has nothing to sort by is left out, unless gaps are to be
        // filled.
        if keys.is_empty() || what.gaps == Gaps::Zeros || keys.iter().any(Option::is_some) {
            with.push((bucket, keys));
        }
    }
    with.sort_by(|(_, a), (_, b)| {
        for ((a, b), descending) in a.iter().zip(b).zip(descending) {
            let ordering = match (a, b) {
                (Some(a), Some(b)) if *descending => b.cmp(a),
                (Some(a), Some(b)) => a.cmp(b),
                // Those without come last.
                (a, b) => b.is_some().cmp(&a.is_some()),
            };
            if ordering.is_ne() {
                return ordering;
            }
        }
        Ordering::Equal
    });
    let sorted = with.into_iter().map(|(bucket, _)| bucket);
    buckets.extend(sorted.skip(from).take(size.unwrap_or(usize::MAX)));
    Ok(())
}
