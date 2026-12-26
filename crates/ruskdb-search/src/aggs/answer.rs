//! Finished aggregations, before they are written as JSON.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use ruskdb_common::Result;
use ruskdb_script::Env;
use serde_json::{Map, Value, json};

use super::block::{MAX_BUCKETS, check_buckets_of};
use super::bucket::significant::Known;
use super::compare::Comparison;
use super::metric::top::Found;
use super::partial::Partial;
use super::script::Scripted;
use super::source::Shape;
use super::tree::Agg;
use super::value::{Format, Key, number_json};
use super::zeros::Zeros;
use crate::query::Occasion;
use crate::response::single;
use crate::turn::Pace;

/// How answers are written.
pub(crate) struct Style {
    /// Names say what kind of answer they are for, as in `avg#price`.
    pub typed: bool,
    /// Numbers of documents found are plain numbers.
    pub total_as_int: bool,
}

/// The answers to all aggregations at one place.
#[derive(Debug, Clone, Default)]
pub(crate) struct Answers {
    pub list: Vec<Named>,
}

#[derive(Debug, Clone)]
pub(crate) struct Named {
    pub name: String,
    pub meta: Option<Value>,
    pub answer: Answer,
}

#[derive(Debug, Clone)]
pub(crate) struct Answer {
    /// What `typed_keys` calls it.
    pub kind: &'static str,
    /// What it says besides its buckets.
    pub json: Map<String, Value>,
    pub body: Body,
    /// What a sketch was made with, and the sketch, for those that go on
    /// computing with it.
    pub kept: Option<Box<(Partial, u32)>>,
}

#[derive(Debug, Clone)]
pub(crate) enum Body {
    /// The numbers others can refer to, by name.
    Metric(Vec<(String, f64)>),
    /// Documents, in the order they are shown.
    Hits(Box<Hits>),
    /// One bucket.
    Single(Box<Bucket>),
    Buckets {
        list: Vec<Bucket>,
        keyed: bool,
    },
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Hits {
    /// Of the aggregation they are for.
    pub number: usize,
    pub total: u64,
    pub max_score: Option<f32>,
    pub list: Vec<(Found, Option<Arc<Value>>)>,
}

#[derive(Debug, Clone)]
pub(crate) struct Bucket {
    pub key: Key,
    /// Its name, where buckets are listed by that.
    pub name: Option<String>,
    /// What it says besides its count.
    pub json: Map<String, Value>,
    pub count: u64,
    pub subs: Answers,
}

/// What finishing the aggregations of a request takes.
pub(crate) struct Finishing<'a> {
    /// By number of the aggregation.
    pub shapes: &'a [Shape],
    comparison: &'a Comparison,
    pub zeros: Vec<Zeros>,
    /// For scripts.
    pub occasion: &'a Occasion,
    pub pace: RefCell<Pace>,
    /// Those that have run, by where they are asked for.
    pub scripts: RefCell<HashMap<*const Scripted, Rc<RefCell<Env>>>>,
    buckets: Cell<usize>,
    /// Also those that were left out in the end.
    made: Cell<usize>,
    pub most_buckets: usize,
}

/// How many times the buckets of an answer may be made to find out which of
/// them are the first.
const MAX_MADE: usize = 1000;

impl<'a> Finishing<'a> {
    pub fn new(
        shapes: &'a [Shape],
        comparison: &'a Comparison,
        zeros: Vec<Zeros>,
        occasion: &'a Occasion,
        most_buckets: usize,
    ) -> Self {
        let pace = RefCell::new(Pace::new());
        let (scripts, buckets, made) = Default::default();
        Self { shapes, comparison, zeros, occasion, pace, scripts, buckets, made, most_buckets }
    }

    /// What an aggregation wanted to know of other documents.
    pub fn known(&self, agg: &Agg) -> Option<&'a Known> {
        self.comparison.known.get(&agg.number)
    }

    /// A document that an aggregation returns, if it was needed already.
    pub fn loaded(&self, agg: &Agg, found: &Found) -> Option<Arc<Value>> {
        self.comparison.loaded.hits.get(&(agg.number, found.address)).map(|(hit, _)| hit.clone())
    }

    pub fn shape(&self, agg: &Agg) -> &'a Shape {
        &self.shapes[agg.number]
    }

    /// Runs `with`, and tells how many buckets it noted without keeping
    /// count of them.
    pub fn aside<T>(&self, with: impl FnOnce() -> Result<T>) -> Result<(T, usize)> {
        let before = self.buckets.replace(0);
        let result = with();
        let noted = self.buckets.replace(before);
        Ok((result?, noted))
    }

    /// Takes note of buckets that will be in the answer.
    pub fn add_buckets(&self, count: usize) -> Result<()> {
        self.buckets.set(self.buckets.get().saturating_add(count));
        self.made.set(self.made.get().saturating_add(count));
        if self.made.get() > MAX_MADE * MAX_BUCKETS {
            return check_buckets_of(self.made.get(), self.most_buckets);
        }
        check_buckets_of(self.buckets.get(), self.most_buckets)
    }
}

pub(crate) fn object<const N: usize>(entries: [(&str, Value); N]) -> Map<String, Value> {
    entries.into_iter().map(|(key, value)| (key.to_string(), value)).collect()
}

impl Bucket {
    pub fn new(key: Key, count: u64, subs: Answers) -> Self {
        Self { key, name: None, json: Map::new(), count, subs }
    }

    /// One that shows its key, as a number or string and as `format` has it.
    pub fn with_key(key: Key, format: &Format, count: u64, subs: Answers) -> Self {
        let mut json = Map::new();
        json.insert("key".into(), key.to_json());
        if let Some(text) = format.key(&key) {
            json.insert("key_as_string".into(), text.into());
        }
        Self { key, name: None, json, count, subs }
    }

    fn render(self, style: &Style) -> Value {
        let mut out = self.json;
        out.insert("doc_count".into(), self.count.into());
        self.subs.render_into(style, &mut out);
        Value::Object(out)
    }
}

impl Answer {
    /// The answer of an aggregation with a single number, which there is
    /// unless it is infinite or none.
    pub fn number(kind: &'static str, number: f64, format: &Format) -> Self {
        Self::number_if(number.is_finite(), kind, number, format)
    }

    /// The same where something else tells whether there is one.
    pub fn number_if(is_any: bool, kind: &'static str, number: f64, format: &Format) -> Self {
        let mut json = Map::new();
        json.insert("value".into(), if is_any { number_json(number) } else { Value::Null });
        let has_text = is_any && (number.is_finite() || !matches!(format, Format::Date(_)));
        if let Some(text) = format.number(number).filter(|_| has_text) {
            json.insert("value_as_string".into(), text.into());
        }
        Self::metric(kind, json, vec![("value".into(), number)])
    }

    pub fn metric(kind: &'static str, json: Map<String, Value>, numbers: Vec<(String, f64)>) -> Self {
        Self { kind, json, body: Body::Metric(numbers), kept: None }
    }

    /// One more number others can refer to.
    pub fn add_number(&mut self, name: &str, number: f64) {
        if let Body::Metric(numbers) = &mut self.body {
            numbers.push((name.to_string(), number));
        }
    }

    pub fn single(kind: &'static str, count: u64, subs: Answers) -> Self {
        let bucket = Bucket::new(Key::Missing, count, subs);
        Self { kind, json: Map::new(), body: Body::Single(Box::new(bucket)), kept: None }
    }

    pub fn buckets(kind: &'static str, list: Vec<Bucket>, keyed: bool) -> Self {
        Self { kind, json: Map::new(), body: Body::Buckets { list, keyed }, kept: None }
    }

    fn render(self, style: &Style) -> Value {
        let mut out = self.json;
        match self.body {
            Body::Metric(_) => {}
            Body::Hits(hits) => {
                let list =
                    hits.list.into_iter().filter_map(|(_, hit)| hit).map(Arc::unwrap_or_clone).collect();
                let total = match style.total_as_int {
                    true => json!(hits.total),
                    false => json!({ "value": hits.total, "relation": "eq" }),
                };
                let hits = object([
                    ("total", total),
                    ("max_score", hits.max_score.map_or(Value::Null, single)),
                    ("hits", Value::Array(list)),
                ]);
                out.insert("hits".into(), Value::Object(hits));
            }
            Body::Single(bucket) => {
                let bucket = Bucket { json: out, ..*bucket };
                return bucket.render(style);
            }
            Body::Buckets { list, keyed: true } => {
                let named = list.into_iter().map(|mut bucket| {
                    let name = bucket.name.take().unwrap_or_default();
                    (name, bucket.render(style))
                });
                out.insert("buckets".into(), Value::Object(named.collect()));
            }
            Body::Buckets { list, keyed: false } => {
                let list = list.into_iter().map(|bucket| bucket.render(style)).collect();
                out.insert("buckets".into(), Value::Array(list));
            }
        }
        Value::Object(out)
    }
}

impl Answers {
    pub fn with_capacity(count: usize) -> Self {
        Self { list: Vec::with_capacity(count) }
    }

    pub fn push(&mut self, name: &str, meta: Option<&Value>, answer: Answer) {
        self.list.push(Named { name: name.to_string(), meta: meta.cloned(), answer });
    }

    pub fn get(&self, name: &str) -> Option<&Answer> {
        self.list.iter().find(|named| named.name == name).map(|named| &named.answer)
    }

    /// The JSON of the response.
    pub fn render(self, style: &Style) -> Value {
        let mut out = Map::new();
        self.render_into(style, &mut out);
        Value::Object(out)
    }

    fn render_into(self, style: &Style, out: &mut Map<String, Value>) {
        for named in self.list {
            let kind = named.answer.kind;
            let mut json = named.answer.render(style);
            if let (Some(meta), Some(json)) = (named.meta, json.as_object_mut()) {
                json.insert("meta".into(), meta);
            }
            let name = if style.typed { format!("{kind}#{}", named.name) } else { named.name };
            out.insert(name, json);
        }
    }

    /// Calls `with` for every list of documents in these answers.
    pub fn each_hits(&mut self, with: &mut dyn FnMut(&mut Hits)) {
        for named in &mut self.list {
            match &mut named.answer.body {
                Body::Metric(_) => {}
                Body::Hits(hits) => with(hits),
                Body::Single(bucket) => bucket.subs.each_hits(with),
                Body::Buckets { list, .. } => {
                    list.iter_mut().for_each(|bucket| bucket.subs.each_hits(with));
                }
            }
        }
    }
}
