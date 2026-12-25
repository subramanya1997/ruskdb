//! `multi_terms`: a bucket for each combination of the values of several
//! fields.

use ruskdb_common::{Problem, Result};

use super::counter::Counter;
use super::terms::{Sizes, TermsCollector, error_json, parse_mode, pick};
use super::tuple::{Part, Tuples, key_json, unify_parts};
use crate::aggs::answer::{Answer, Bucket, Finishing, object};
use crate::aggs::block::{Collector, Subs};
use crate::aggs::options::{Options, not_yet, refused};
use crate::aggs::order::{self, Order};
use crate::aggs::partial::{Keyed, Partial, join_keyed};
use crate::aggs::source::{Accepts, Binding, Shape, Source, Values};
use crate::aggs::tree::{Agg, Aggregation, Bound, Level, Segment};
use crate::aggs::value::{Key, java_double};

pub(crate) struct MultiTerms {
    sources: Vec<Source>,
    sizes: Sizes,
    order: order::Asked,
    show_errors: bool,
}

impl MultiTerms {
    pub fn parse(name: &str, options: &Options<'_>) -> Result<Self> {
        parse_mode(options)?;
        let fields = options
            .array_or_one("terms", serde_json::Value::is_object)?
            .ok_or_else(|| options.lacks("terms"))?;
        let too_few = |hint: &str| {
            options.failed(
                "terms",
                refused(format!(
                    "The [terms] parameter in the aggregation [{name}] must be present and have at least 2 fields or \
                     scripts.{hint}"
                )),
            )
        };
        match fields.len() {
            0 => return Err(too_few("")),
            1 => return Err(too_few(" For a single field user terms aggregation.")),
            _ => {}
        }
        let source = |value| -> Result<Source> {
            let options = Options::of("field_config", value)?;
            if options.has("script") {
                return Err(not_yet("[script] in an aggregation"));
            }
            let source = Source::parse_optional(&options)?;
            options.done()?;
            match source.field {
                Some(_) => Ok(source),
                None => Err(refused(
                    "[field] and [script] cannot both be null.  Please specify one or the other.",
                )),
            }
        };
        let sources = fields.iter().map(source).collect::<Result<_>>();
        let sizes = Sizes::parse(name, options, 1)?;
        if sizes.least == 0 {
            let reason = format!("[minDocCount] must be greater than or equal to 1. Found [0] in [{name}]");
            return Err(options.failed("min_doc_count", refused(reason)));
        }
        Ok(Self {
            sources: sources.map_err(|e| options.failed("terms", e))?,
            sizes,
            order: order::parse(options)?.unwrap_or_else(|| vec![("_count".into(), true)]),
            show_errors: options.flag("show_term_doc_count_error")?.unwrap_or(false),
        })
    }
}

impl Aggregation for MultiTerms {
    fn fields(&self) -> usize {
        self.sources.len()
    }

    fn has_buckets(&self) -> bool {
        true
    }

    fn bind(&self, binding: &Binding<'_>, agg: &Agg) -> Result<Box<dyn Bound>> {
        let order = Order::resolve(&self.order, &agg.subs)?;
        let bind = |source: &Source| source.bind(binding, Accepts::Anything, "multi_terms");
        let fields = self.sources.iter().map(bind).collect::<Result<_>>()?;
        Ok(Box::new(BoundMulti { fields, order, sizes: self.sizes }))
    }

    fn merge(&self, mut parts: Vec<Partial>, subs: &Level) -> Result<Partial> {
        unify_parts(&mut parts);
        Ok(Partial::Keyed(Box::new(join_keyed(parts, subs)?)))
    }

    fn finish(&self, part: Partial, agg: &Agg, finishing: &Finishing<'_>) -> Result<Answer> {
        let shape = finishing.shape(agg);
        let order = Order::resolve(&self.order, &agg.subs)?;
        let keyed = if let Partial::Keyed(keyed) = part { *keyed } else { Keyed::default() };
        let bucket = |key: Key, count, subs| {
            let keys = if let Key::Many(keys) = &key { &keys[..] } else { &[] };
            let (mut json, mut text) = (Vec::with_capacity(keys.len()), String::new());
            for (key, field) in keys.iter().zip(&shape.parts) {
                let shown = key_json(key, field.held, &field.format);
                if !json.is_empty() {
                    text.push('|');
                }
                match (&shown, key) {
                    (serde_json::Value::String(shown), _) => text.push_str(shown),
                    (_, Key::Double(number)) => text.push_str(&java_double(number.get())),
                    (shown, _) => text.push_str(&shown.to_string()),
                }
                json.push(shown);
            }
            let mut bucket = Bucket::new(key, count, subs);
            bucket.json = object([("key", json.into()), ("key_as_string", text.into())]);
            bucket
        };
        let (list, other, error) =
            pick(keyed, &self.sizes, &order, agg, finishing, self.show_errors, bucket)?;
        let mut answer = Answer::buckets("multi_terms", list, false);
        answer.json = object([
            ("doc_count_error_upper_bound", error_json(error)),
            ("sum_other_doc_count", other.into()),
        ]);
        Ok(answer)
    }
}

struct BoundMulti {
    fields: Vec<Values>,
    order: Order,
    sizes: Sizes,
}

impl Bound for BoundMulti {
    fn shape(&self) -> Shape {
        Shape::of_parts(self.fields.iter().map(Values::shape).collect())
    }

    fn collector(&self, segment: &Segment<'_>, subs: Subs) -> Result<Box<dyn Collector>> {
        let open = |field: &Values| Ok(Part::values(field.open(segment.reader)?));
        let parts = self.fields.iter().map(open).collect::<Result<_>>()?;
        let tuples = Tuples::new(parts, segment.reader.max_doc(), segment.budget)?;
        let codes = tuples.width;
        TermsCollector::boxed(codes, &self.order, &self.sizes, segment, subs, None, |subs| {
            Counter::of_tuples(tuples, subs, segment.budget)
        })
    }
}

/// The error for text that is none of what an option can be.
pub(crate) fn none_of(what: &str, text: &str, known: &[&str]) -> ruskdb_common::Error {
    let reason = format!("Unknown {what} [{text}], expected one of [{}]", known.join(", "));
    Problem::bad("illegal_argument_exception", reason).into()
}
