//! The order of buckets, and the paths that lead to numbers inside them.

use std::cmp::Ordering;

use ruskdb_common::{Problem, Result};
use serde_json::Value;

use super::answer::{Answer, Answers, Body};
use super::options::{Options, refused, token, unparsable};
use super::tree::{Level, Numbers};
use super::value::Key;
use crate::request::order::members;

/// A path such as `sales>price.max`, taken apart.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Path {
    pub text: String,
    /// Names, each with the bucket picked in it (`sales['tv']>price`).
    pub steps: Vec<(String, Option<String>)>,
    /// Which of the numbers at the end.
    pub property: Option<String>,
}

impl Path {
    pub fn parse(text: &str) -> Result<Self> {
        let bad = || refused(format!("Invalid path element [{text}] in path [{text}]"));
        let mut steps = Vec::new();
        let mut property = None;
        let parts: Vec<&str> = text.split('>').collect();
        for (at, part) in parts.iter().enumerate() {
            let last = at + 1 == parts.len();
            let (name, key) = match part.find('[') {
                Some(0) => return Err(bad()),
                Some(open) => {
                    let (inner, after) = part[open + 1..].rsplit_once(']').ok_or_else(bad)?;
                    match after.strip_prefix('.') {
                        Some(after) if last && !after.is_empty() => property = Some(after.to_owned()),
                        None if after.is_empty() => {}
                        _ => return Err(bad()),
                    }
                    (&part[..open], Some(inner).filter(|key| !key.is_empty()).map(Some).ok_or_else(bad)?)
                }
                None => (*part, None),
            };
            if name.is_empty() {
                return Err(bad());
            }
            let unquoted = key.and_then(|key| key.strip_prefix('\'')?.strip_suffix('\''));
            match (key, unquoted, last) {
                (Some(key), None, true) if property.is_none() => {
                    property = Some(key.to_owned());
                    steps.push((name.to_owned(), None));
                }
                (Some(key), unquoted, _) => {
                    steps.push((name.to_owned(), Some(unquoted.unwrap_or(key).to_owned())));
                }
                (None, _, true) => match name.rfind('.') {
                    Some(dot) if dot > 0 && dot + 1 < name.len() => {
                        property = Some(name[dot + 1..].to_owned());
                        steps.push((name[..dot].to_owned(), None));
                    }
                    Some(_) => return Err(bad()),
                    None => steps.push((name.to_owned(), None)),
                },
                (None, _, false) => steps.push((name.to_owned(), None)),
            }
        }
        Ok(Self { text: text.to_owned(), steps, property })
    }
}

/// An aggregation inside of buckets to order them by.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Target {
    /// Places among the aggregations of each level.
    pub steps: Vec<usize>,
    /// `None` for the only number, or the number of documents.
    pub property: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum By {
    Count,
    Key,
    Sub(Target),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Order(pub Vec<(By, bool)>);

/// What buckets are ordered by, as written, and whether the greatest comes
/// first.
pub(crate) type Asked = Vec<(String, bool)>;

pub(crate) fn parse(options: &Options<'_>) -> Result<Option<Asked>> {
    let one = |value: &Value, all: &mut Asked| -> Result<()> {
        let Value::Object(order) = value else {
            return Err(options.failed(
                "order",
                unparsable(format!("Expected [START_OBJECT] but got [{}] in [order]", token(value))),
            ));
        };
        if order.is_empty() {
            return Err(options.failed("order", unparsable("Must specify at least one field for [order]")));
        }
        // The last one counts.
        let mut last = None;
        for (key, direction) in members(order) {
            let direction = direction.as_str().unwrap_or_default().to_lowercase();
            let descending = match direction.as_str() {
                "asc" => false,
                "desc" => true,
                other => {
                    let cause = unparsable(format!("Unknown order direction [{other}]"));
                    return Err(options.failed("order", cause));
                }
            };
            last = Some((key.clone(), descending));
        }
        all.extend(last);
        Ok(())
    };
    let mut all = Vec::new();
    match options.get("order") {
        None => return Ok(None),
        Some(Value::Array(list)) => list.iter().try_for_each(|value| one(value, &mut all))?,
        Some(value) => one(value, &mut all)?,
    }
    Ok(Some(all))
}

impl Order {
    /// Finds what is asked for among the aggregations inside the buckets.
    pub fn resolve(asked: &Asked, subs: &Level) -> Result<Self> {
        let one = |(key, descending): &(String, bool)| {
            let by = match key.as_str() {
                "_count" => By::Count,
                "_key" | "_term" => By::Key,
                path => By::Sub(target(path, subs)?),
            };
            Ok((by, *descending))
        };
        let mut order = asked.iter().map(one).collect::<Result<Vec<_>>>()?;
        // Whatever comes after the key decides nothing.
        if let Some(at) = order.iter().position(|(by, _)| *by == By::Key) {
            order.truncate(at + 1);
        }
        Ok(Self(order))
    }

    pub fn targets(&self) -> impl Iterator<Item = &Target> {
        self.0.iter().filter_map(|(by, _)| if let By::Sub(target) = by { Some(target) } else { None })
    }

    pub fn needs_subs(&self) -> bool {
        self.targets().next().is_some()
    }

    /// Whether the key alone decides.
    pub fn is_by_key(&self) -> bool {
        matches!(self.0.as_slice(), [(By::Key, _), ..])
    }

    /// Whether those with the most documents come first.
    pub fn is_most_first(&self) -> bool {
        matches!(self.0.as_slice(), [(By::Count, true), ..])
    }

    /// Whether the last keys come first where nothing else differs.
    pub fn is_backwards(&self) -> bool {
        matches!(self.0.last(), Some((By::Key, true)))
    }

    /// Whether buckets without documents may come before others that are
    /// left out.
    pub fn favours_empty(&self) -> bool {
        !self.is_most_first() && !self.is_by_key()
    }

    /// Whether those with the most documents come first, and nothing else
    /// matters but the key.
    pub fn is_usual(&self) -> bool {
        matches!(self.0.as_slice(), [(By::Count, true)] | [(By::Count, true), (By::Key, false)])
    }

    /// Orders two buckets, each given as its count, its numbers for the
    /// targets, and how the keys compare. Equal ones go by their key.
    pub fn compare(&self, a: (u64, &[f64]), b: (u64, &[f64]), keys: impl Fn() -> Ordering) -> Ordering {
        let mut target = 0;
        for (by, descending) in &self.0 {
            let ordering = match by {
                By::Count => a.0.cmp(&b.0),
                By::Key => keys(),
                By::Sub(_) => {
                    let (a, b) = (a.1[target], b.1[target]);
                    target += 1;
                    match (a.is_nan(), b.is_nan()) {
                        // Those without a number come last, either way.
                        (true, false) => return Ordering::Greater,
                        (false, true) => return Ordering::Less,
                        _ => a.partial_cmp(&b).unwrap_or(Ordering::Equal),
                    }
                }
            };
            let ordering = if *descending { ordering.reverse() } else { ordering };
            if ordering.is_ne() {
                return ordering;
            }
        }
        keys()
    }
}

/// Follows a path that has to lead through single buckets to a number.
fn target(path: &str, subs: &Level) -> Result<Target> {
    let parsed = Path::parse(path)?;
    let bad = |why: String| refused(format!("Invalid aggregation order path [{path}]. {why}"));
    let mut level = subs;
    let mut steps = Vec::new();
    for (at, (name, _)) in parsed.steps.iter().enumerate() {
        let Some(place) = level.aggs.iter().position(|agg| agg.name == *name) else {
            let reason = format!(
                "Invalid aggregation order path [{path}]. The provided aggregation [{name}] either does not exist, \
                 or is a pipeline aggregation and cannot be used to sort the buckets."
            );
            return Err(Problem::bad("invalid_path", reason).into());
        };
        steps.push(place);
        let agg = &level.aggs[place];
        level = &agg.subs;
        if at + 1 < parsed.steps.len() {
            if !agg.what.is_single_bucket() {
                let next = &parsed.steps[at + 1].0;
                return Err(bad(format!(
                    "Can't sort by a descendant of a multi-bucket aggregation [{next}]"
                )));
            }
            continue;
        }
        let property = parsed.property.clone();
        if agg.what.is_single_bucket() {
            return match property.as_deref() {
                None | Some("_count" | "doc_count") => Ok(Target { steps, property: None }),
                Some(other) => Err(bad(format!(
                    "Unknown value key [{other}] for single-bucket aggregation [{name}]. Either use [doc_count] as \
                     key or drop the key all together."
                ))),
            };
        }
        return match (agg.what.numbers(), property) {
            (Numbers::None, _) => Err(bad(format!("Can't sort by the aggregation [{name}]"))),
            (Numbers::One, None) => Ok(Target { steps, property: None }),
            (Numbers::One, Some(key)) if key == "value" => Ok(Target { steps, property: None }),
            (Numbers::One, Some(key)) => Err(bad(format!(
                "Unknown value key [{key}] for single-value metric aggregation [{name}]. Either use [value] as key \
                 or drop the key all together"
            ))),
            (Numbers::Named(_), None) => Err(bad(
                "When ordering on a multi-value metrics aggregation a metric name must be specified.".into(),
            )),
            (Numbers::Named(names), Some(key)) => match known(&names, &key) {
                Some(property) => Ok(Target { steps, property: Some(property.to_owned()) }),
                None => Err(bad(format!(
                    "Unknown metric name [{key}] on multi-value metrics aggregation [{name}]"
                ))),
            },
        };
    }
    Err(bad("It leads nowhere.".into()))
}

/// The name among these that `key` means. Numbers can be written in
/// several ways.
pub(crate) fn known<'n>(names: &'n [String], key: &str) -> Option<&'n str> {
    let exact = names.iter().find(|name| *name == key);
    let number = |text: &str| text.parse::<f64>().ok();
    let equal = || names.iter().find(|name| number(name).is_some_and(|n| Some(n) == number(key)));
    exact.or_else(equal).map(String::as_str)
}

impl Answer {
    /// The only number, or the one called `property`.
    pub fn numeric(&self, property: Option<&str>) -> Option<f64> {
        match (&self.body, property) {
            (Body::Metric(numbers), None) => match numbers.as_slice() {
                [(_, only)] => Some(*only),
                _ => None,
            },
            (Body::Metric(numbers), Some(property)) => {
                let found = numbers.iter().find(|(name, _)| name == property);
                let parsed: Option<f64> = property.parse().ok();
                let equal =
                    || numbers.iter().find(|(name, _)| parsed.is_some() && name.parse().ok() == parsed);
                found.or_else(equal).map(|(_, number)| *number)
            }
            (Body::Single(bucket), None | Some("_count" | "doc_count")) => Some(bucket.count as f64),
            _ => None,
        }
    }
}

impl Answers {
    /// The number a target leads to, or no number.
    pub fn at(&self, target: &Target) -> f64 {
        let mut answers = self;
        for (n, step) in target.steps.iter().enumerate() {
            let Some(named) = answers.list.get(*step) else { return f64::NAN };
            if n + 1 == target.steps.len() {
                return named.answer.numeric(target.property.as_deref()).unwrap_or(f64::NAN);
            }
            let Body::Single(bucket) = &named.answer.body else { return f64::NAN };
            answers = &bucket.subs;
        }
        f64::NAN
    }
}

/// Orders finished buckets that are held with their counts and answers.
pub(crate) fn sort_by<T>(
    list: &mut Vec<T>,
    order: &Order,
    count: impl Fn(&T) -> u64,
    subs: impl Fn(&T) -> &Answers,
    key: impl Fn(&T) -> &Key,
) {
    let numbers: Vec<Vec<f64>> =
        list.iter().map(|item| order.targets().map(|target| subs(item).at(target)).collect()).collect();
    let mut places: Vec<usize> = (0..list.len()).collect();
    places.sort_by(|&a, &b| {
        let (ia, ib) = (&list[a], &list[b]);
        order.compare((count(ia), &numbers[a]), (count(ib), &numbers[b]), || key(ia).cmp(key(ib)))
    });
    let mut taken: Vec<Option<T>> = list.drain(..).map(Some).collect();
    list.extend(places.into_iter().filter_map(|place| taken[place].take()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_taken_apart() {
        let path = |text: &str| {
            let path = Path::parse(text).unwrap();
            let steps: Vec<String> = path
                .steps
                .iter()
                .map(|(name, key)| key.as_ref().map_or(name.clone(), |key| format!("{name}={key}")))
                .collect();
            (steps.join("/"), path.property.unwrap_or_default())
        };
        for (text, steps, property) in [
            ("a", "a", ""),
            ("a.max", "a", "max"),
            ("a>b[50.5]", "a/b", "50.5"),
            ("a['x']>b.c", "a=x/b", "c"),
            ("a>b['x']", "a/b=x", ""),
            ("_count", "_count", ""),
        ] {
            assert_eq!(path(text), (steps.to_string(), property.to_string()), "{text}");
        }
        for text in ["", "a>", "a.", "[x]", "a[x"] {
            assert!(Path::parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn what_has_no_number_comes_last_either_way() {
        for descending in [true, false] {
            let order = Order(vec![(By::Sub(Target { steps: vec![0], property: None }), descending)]);
            let equal = || Ordering::Equal;
            assert_eq!(order.compare((1, &[f64::NAN]), (1, &[1.0]), equal), Ordering::Greater);
            assert_eq!(order.compare((1, &[2.0]), (1, &[1.0]), equal).is_lt(), descending);
        }
    }
}
