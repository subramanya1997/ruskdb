//! `significant_terms` and `significant_text`: values that are more frequent
//! among the documents found than elsewhere.
//!
//! The documents found are counted like those of any aggregation. Then the
//! values that may be shown are known, and a second search counts them, and
//! them only, among the documents to compare with ([`Count`]).

use std::collections::HashMap;
use std::sync::Arc;

use ruskdb_common::{FieldType, Problem, Result};
use ruskdb_script::Asked;
use ruskdb_split::read_error;
use serde_json::Value;
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{DocId, DocSet, SegmentReader, TERMINATED, Term};

use super::counter::Counter;
use super::heuristic::{Counts, Heuristic};
use super::include::{Allowed, Filter, Words};
use super::source_text::{Reading, SourceText};
use super::tally::{Codes, Counted, Tally};
use super::terms::{Sizes, kind_of, parse_hint, unify_whole};
use crate::aggs::answer::{Answer, Answers, Bucket, Finishing};
use crate::aggs::block::{BLOCK, Block, Budget, Collector, Lease, Owners, Subs};
use crate::aggs::column::{Column, Fetched};
use crate::aggs::made::Sight;
use crate::aggs::metric::grow;
use crate::aggs::options::{Options, not_yet, refused};
use crate::aggs::partial::{Group, Keyed, Partial, join_keyed};
use crate::aggs::script::Scripted;
use crate::aggs::source::{Accepts, Binding, Shape, Source, Values};
use crate::aggs::tree::{Agg, Aggregation, Bound, Level, Segment};
use crate::aggs::value::{Held, Key};
use crate::nested::levels::Way;

/// Values a segment tells of for each bucket of the parent: those that most
/// documents have.
const MAX_TOLD: usize = 1 << 14;

/// Values one aggregation looks up elsewhere.
const MAX_LOOKED_UP: usize = 1 << 20;

pub(crate) struct Significant {
    source: Source,
    /// Where the words of a text are from, unless it is a column.
    text: Option<Text>,
    sizes: Sizes,
    filter: Filter,
    heuristic: Heuristic,
    /// What documents to compare with match, if not all are.
    background: Option<Value>,
}

struct Text {
    /// Fields of the source, if not that of the aggregation.
    sources: Option<Vec<String>>,
    /// Whether what several documents have word by word counts once.
    without_copies: bool,
}

impl Significant {
    pub fn parse(name: &str, options: &Options<'_>) -> Result<Self> {
        parse_hint(options)?;
        let source = Source::parse(options)?;
        if source.script.is_some() {
            return Err(not_yet("[script] in [significant_terms]"));
        }
        Self::parse_with(name, options, source, None)
    }

    pub fn parse_text(name: &str, options: &Options<'_>) -> Result<Self> {
        let sources = options.array_or_one("source_fields", Value::is_string)?.map(|names| {
            let names = names.iter().map(|name| name.as_str().map(str::to_owned));
            names.collect::<Option<Vec<_>>>().ok_or_else(|| refused("[source_fields] takes names of fields"))
        });
        let text = Text {
            sources: sources.transpose()?,
            without_copies: options.flag("filter_duplicate_text")?.unwrap_or(false),
        };
        let source = Source::of_field(options.required("field")?);
        Self::parse_with(name, options, source, Some(text))
    }

    fn parse_with(name: &str, options: &Options<'_>, source: Source, text: Option<Text>) -> Result<Self> {
        Ok(Self {
            source,
            text,
            sizes: Sizes::parse(name, options, 3)?,
            filter: Filter::parse(options)?,
            heuristic: Heuristic::parse(options)?,
            background: options.get("background_filter").cloned(),
        })
    }
}

/// Values to count among the documents to compare with.
pub(crate) struct Wanted {
    source: Source,
    is_text: bool,
    pub background: Option<Value>,
    /// In ascending order.
    keys: Vec<Key>,
}

/// What was found out about them.
#[derive(Default)]
pub(crate) struct Known {
    all: u64,
    counts: HashMap<Key, u64>,
}

impl Known {
    pub fn new(part: Partial) -> Self {
        let Partial::Keyed(keyed) = part else { return Self::default() };
        let mut counts = HashMap::with_capacity(keyed.buckets.len());
        for (key, group) in keyed.buckets {
            *counts.entry(key.same_in_all()).or_default() += group.count;
        }
        Self { all: keyed.seen, counts }
    }

    fn count(&self, key: &Key) -> u64 {
        let number = matches!(key, Key::Long(_)).then(|| key.clone().same_in_all());
        self.counts.get(number.as_ref().unwrap_or(key)).copied().unwrap_or(0)
    }
}

impl Aggregation for Significant {
    fn has_buckets(&self) -> bool {
        true
    }

    fn bind(&self, binding: &Binding<'_>, agg: &Agg) -> Result<Box<dyn Bound>> {
        if let Some(script) = self.heuristic.script() {
            script.compile(&binding.occasion.scripts)?;
        }
        if let Some(query) = &self.background {
            // Told now if it cannot be understood. It is about documents, also
            // where nested objects are compared.
            binding.root.builder.build_within(query, binding.occasion)?;
        }
        let name = self.source.field.as_deref().unwrap_or_default();
        let field_type = binding.ctx.builder.mapper().field(name).map(|(_, field_type)| field_type);
        let is_constant = binding.ctx.builder.mapper().constant(name).is_some();
        if self.text.is_some() && binding.ctx.builder.level().is_some() {
            return Err(not_yet(format!("[{}] of nested objects", agg.kind)));
        }
        if let Some(text) = &self.text {
            let mapped =
                binding.ctx.builder.mapper().mapped(self.source.field.as_deref().unwrap_or_default());
            if let Some(field) = mapped.filter(|field| field.runtime.is_some()) {
                return Err(refused(format!(
                    "Field [{}] has no analyzer, but SignificantText requires an analyzed field",
                    field.name
                )));
            }
            match field_type {
                None | Some(FieldType::Keyword) if text.sources.is_none() && !is_constant => {}
                Some(FieldType::Text) => {
                    let reading = Reading::new(binding, name, text.sources.as_deref(), text.without_copies)?;
                    return Ok(Box::new(BoundText { reading, filter: self.filter.clone() }));
                }
                _ => {
                    return Err(refused(format!(
                        "Field [{name}] has no analyzer, but SignificantText requires an analyzed field"
                    )));
                }
            }
        }
        let values = self.source.bind(binding, Accepts::Anything, &agg.kind)?;
        if values.held == Held::Double && !values.is_unmapped() {
            return Err(refused(format!(
                "Aggregation [{}] does not support floating point values",
                agg.name
            )));
        }
        self.filter.check(&agg.name, values.held, &values.format)?;
        Ok(Box::new(BoundValues { values, filter: self.filter.clone() }))
    }

    fn merge(&self, mut parts: Vec<Partial>, subs: &Level) -> Result<Partial> {
        unify_whole(&mut parts);
        Ok(Partial::Keyed(Box::new(join_keyed(parts, subs)?)))
    }

    fn scripts(&self) -> Vec<&Asked> {
        self.heuristic.script().map(Scripted::asked).into_iter().collect()
    }

    fn wanted(&self) -> Option<Wanted> {
        Some(Wanted {
            source: self.source.clone(),
            is_text: self.text.is_some(),
            background: self.background.clone(),
            keys: Vec::new(),
        })
    }

    fn want(&self, part: &Partial, wanted: &mut Wanted) -> Result<()> {
        let Partial::Keyed(keyed) = part else { return Ok(()) };
        let enough = keyed.buckets.iter().filter(|(_, group)| group.count >= self.sizes.floor());
        wanted.keys.extend(enough.map(|(key, _)| key.clone()));
        if wanted.keys.len() > MAX_LOOKED_UP {
            wanted.tidy();
        }
        match wanted.keys.len() > MAX_LOOKED_UP {
            true => Err(refused(format!(
                "Aggregations of significant terms can compare up to [{MAX_LOOKED_UP}] terms. A greater \
                 [min_doc_count] leaves out those of few documents"
            ))),
            false => Ok(()),
        }
    }

    fn finish(&self, part: Partial, agg: &Agg, finishing: &Finishing<'_>) -> Result<Answer> {
        let shape = finishing.shape(agg);
        let kind = if kind_of(shape) == "sterms" { "sigsterms" } else { "siglterms" };
        if shape.held.is_none() {
            return Ok(Answer::buckets(kind, Vec::new(), false));
        }
        let keyed = if let Partial::Keyed(keyed) = part { *keyed } else { Keyed::default() };
        let known = finishing.known(agg);
        let (all_found, all_known) = (keyed.seen, known.map_or(0, |known| known.all));
        let mut scores = self.heuristic.scores(finishing)?;
        let score = |(key, group): (Key, Group)| {
            let known = known.map_or(0, |known| known.count(&key));
            let score = scores(Counts { found: group.count, all_found, known, all_known })?;
            Ok((key, group, known, score))
        };
        let enough = keyed.buckets.into_iter().filter(|(_, group)| group.count >= self.sizes.floor());
        let mut list: Vec<(Key, Group, u64, f64)> = enough.map(score).collect::<Result<_>>()?;
        list.retain(|one| one.3 > 0.0);
        // The keys only decide so that the order is always the same.
        list.sort_unstable_by(|a, b| b.3.total_cmp(&a.3).then_with(|| b.0.cmp(&a.0)));
        list.truncate(self.sizes.size);
        finishing.add_buckets(list.len())?;
        let mut buckets = Vec::with_capacity(list.len());
        for (key, group, known, score) in list {
            let subs: Answers = agg.subs.finish(group.subs, finishing)?;
            let flag = shape.held == Some(Held::Boolean) && key == Key::Long(1);
            let mut bucket = Bucket::with_key(key, &shape.format, group.count, subs);
            if shape.held == Some(Held::Boolean) {
                // Not a text here.
                bucket.json.insert("key_as_string".into(), flag.into());
            }
            let score = if score.is_finite() { score.into() } else { "Infinity".into() };
            bucket.json.insert("score".into(), score);
            bucket.json.insert("bg_count".into(), known.into());
            buckets.push(bucket);
        }
        let mut answer = Answer::buckets(kind, buckets, false);
        answer.json.insert("doc_count".into(), all_found.into());
        answer.json.insert("bg_count".into(), all_known.into());
        Ok(answer)
    }
}

/// Documents by bucket of the parent, each once whatever it stands for.
#[derive(Default)]
struct Seen(Vec<u64>);

impl Seen {
    fn add(&mut self, block: &Block<'_>) {
        grow(&mut self.0, block.buckets);
        match block.owners {
            Owners::All(owner) => self.0[owner as usize] += block.docs.len() as u64,
            Owners::Each(owners) => owners.iter().for_each(|owner| self.0[*owner as usize] += 1),
        }
    }

    fn of(&self, owner: u32) -> u64 {
        self.0.get(owner as usize).copied().unwrap_or(0)
    }
}

/// The buckets to tell of. A part for each of the owners.
fn most_frequent(tally: &Tally, owners: &[u32]) -> Vec<Vec<Counted>> {
    let mut wanted = tally.counted(owners);
    for buckets in &mut wanted {
        if buckets.len() > MAX_TOLD {
            buckets.select_nth_unstable_by(MAX_TOLD, |a, b| b.count.cmp(&a.count).then(a.code.cmp(&b.code)));
            buckets.truncate(MAX_TOLD);
        }
    }
    wanted
}

struct BoundValues {
    values: Values,
    filter: Filter,
}

impl Bound for BoundValues {
    fn shape(&self) -> Shape {
        self.values.shape()
    }

    fn collector(&self, segment: &Segment<'_>, mut subs: Subs) -> Result<Box<dyn Collector>> {
        let column = self.values.open(segment)?;
        let allowed = self.filter.allowed(&column, &self.values.format, segment)?;
        if subs.is_heavy() {
            subs.defer(segment.budget);
        }
        let counter = Counter::new(column, allowed, subs, segment.budget);
        let seen = (!self.values.is_unmapped()).then(Seen::default);
        Ok(Box::new(ValueCollector { counter, seen }))
    }
}

struct ValueCollector {
    counter: Counter,
    /// None if the index has no such field, and thus no say.
    seen: Option<Seen>,
}

impl Collector for ValueCollector {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        if let Some(seen) = &mut self.seen {
            seen.add(block);
        }
        self.counter.collect(block)
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        let Some(seen) = &self.seen else { return Ok(owners.iter().map(|_| Partial::Nothing).collect()) };
        let wanted = most_frequent(&self.counter.tally, owners);
        let groups = self.counter.groups(wanted)?;
        let part = |(buckets, owner): (Vec<(Key, Group)>, &u32)| {
            Partial::Keyed(Box::new(Keyed { buckets, seen: seen.of(*owner), ..Keyed::default() }))
        };
        Ok(groups.into_iter().zip(owners).map(part).collect())
    }
}

struct BoundText {
    reading: Reading,
    filter: Filter,
}

impl Bound for BoundText {
    fn shape(&self) -> Shape {
        Shape { held: Some(Held::Word), ..Shape::default() }
    }

    fn collector(&self, segment: &Segment<'_>, subs: Subs) -> Result<Box<dyn Collector>> {
        Ok(Box::new(TextCollector {
            source: self.reading.open(segment)?,
            allowed: self.filter.words()?,
            codes: HashMap::new(),
            words: Vec::new(),
            // As many words as there may be.
            tally: Tally::new(u64::from(u32::MAX), subs, segment.budget),
            seen: Seen::default(),
            fetched: Fetched::default(),
            found: Vec::new(),
            lease: Lease::new(segment.budget),
        }))
    }
}

struct TextCollector {
    source: SourceText,
    allowed: Words,
    /// The number of each word, unless it is not to be counted.
    codes: HashMap<Arc<str>, Option<u32>>,
    /// By number.
    words: Vec<Arc<str>>,
    tally: Tally,
    seen: Seen,
    /// The words of a block.
    fetched: Fetched,
    /// The words of a document.
    found: Vec<u32>,
    lease: Lease,
}

impl Collector for TextCollector {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        self.seen.add(block);
        self.fetched.raws.clear();
        self.fetched.at.clear();
        self.fetched.aligned = false;
        for (at, &doc) in (0..).zip(block.docs) {
            self.found.clear();
            let (codes, words, found) = (&mut self.codes, &mut self.words, &mut self.found);
            let (allowed, lease) = (&self.allowed, &mut self.lease);
            self.source.words(doc, &mut |word| {
                let code = match codes.get(word) {
                    Some(code) => *code,
                    None => {
                        // With what the tables take.
                        lease.more(word.len() + 80)?;
                        let word: Arc<str> = word.into();
                        let code = allowed.has(&word).then_some(words.len() as u32);
                        if code.is_some() {
                            words.push(word.clone());
                        }
                        codes.insert(word, code);
                        code
                    }
                };
                found.extend(code);
                Ok(())
            })?;
            self.found.sort_unstable();
            self.found.dedup();
            self.source.found(self.found.len());
            self.fetched.raws.extend(self.found.iter().map(|&code| u64::from(code)));
            self.fetched.at.resize(self.fetched.raws.len(), at);
        }
        self.tally.collect(block, &self.fetched, Codes::All, Some)
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        let part = |(buckets, owner): (Vec<Counted>, &u32)| {
            let with_word = |Counted { code, count, .. }: Counted| {
                (Key::Text((*self.words[code as usize]).into()), Group { count, subs: Vec::new() })
            };
            let mut buckets: Vec<(Key, Group)> = buckets.into_iter().map(with_word).collect();
            buckets.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            Partial::Keyed(Box::new(Keyed { buckets, seen: self.seen.of(*owner), ..Keyed::default() }))
        };
        Ok(most_frequent(&self.tally, owners).into_iter().zip(owners).map(part).collect())
    }

    fn details(&self) -> Vec<(&'static str, Value)> {
        self.source.details()
    }
}

impl Wanted {
    pub fn tidy(&mut self) {
        self.keys.sort_unstable();
        self.keys.dedup();
    }
}

/// Counts the documents that have these values, be it in nested objects.
pub(crate) struct Count(pub Arc<Wanted>);

impl Aggregation for Count {
    fn bind(&self, binding: &Binding<'_>, agg: &Agg) -> Result<Box<dyn Bound>> {
        let mapper = binding.ctx.builder.mapper();
        let name = self.0.source.field.as_deref().unwrap_or_default();
        let is_indexed = mapper.mapped(name).is_some_and(|field| field.indexed);
        if let Some((field, field_type)) = mapper.field(name) {
            // The index knows how many documents have a word, and which.
            let by_index = match field_type {
                FieldType::Text => self.0.is_text,
                FieldType::Keyword => {
                    is_indexed && self.0.background.is_none() && self.0.source.missing.is_none()
                }
                _ => false,
            };
            if by_index {
                return Ok(Box::new(BoundWords { field, wanted: self.0.clone() }));
            }
        }
        let holding = binding.ctx.builder.holding(name).level().filter(|_| mapper.mapped(name).is_none());
        if let Some(level) = holding {
            let inside = Binding { ctx: &binding.root.levels[level], ..*binding };
            let values = self.0.source.bind(&inside, Accepts::Anything, &agg.kind)?;
            return Ok(Box::new(BoundObjects { level, values, wanted: self.0.clone() }));
        }
        let values = self.0.source.bind(binding, Accepts::Anything, &agg.kind)?;
        Ok(Box::new(BoundCount { values, wanted: self.0.clone() }))
    }

    fn merge(&self, parts: Vec<Partial>, subs: &Level) -> Result<Partial> {
        Ok(Partial::Keyed(Box::new(join_keyed(parts, subs)?)))
    }

    fn finish(&self, _: Partial, agg: &Agg, _: &Finishing<'_>) -> Result<Answer> {
        // Its parts are taken as they are.
        Err(Problem::new(500, "illegal_state_exception", format!("[{}] has no answer", agg.kind)).into())
    }
}

struct BoundCount {
    values: Values,
    wanted: Arc<Wanted>,
}

impl Bound for BoundCount {
    fn collector(&self, segment: &Segment<'_>, subs: Subs) -> Result<Box<dyn Collector>> {
        let column = self.values.open(segment)?;
        let mut raws = crate::aggs::value::NumberSet::default();
        for key in &self.wanted.keys {
            raws.extend(column.raw_of(key)?);
        }
        let counter = Counter::new(column, Allowed::Only(raws), subs, segment.budget);
        let seen = (!self.values.is_unmapped()).then(Seen::default);
        Ok(Box::new(ValueCollector { counter, seen }))
    }
}

/// Where nested objects have the values.
struct BoundObjects {
    level: usize,
    values: Values,
    wanted: Arc<Wanted>,
}

impl Bound for BoundObjects {
    fn collector(&self, segment: &Segment<'_>, _: Subs) -> Result<Box<dyn Collector>> {
        let mut lease = Lease::new(segment.budget);
        lease.hold(segment.reader.max_doc() as usize / 8)?;
        let mut objects = None;
        if let Some(levels) = segment.split.levels()
            && let Some(way) = levels.way(None, self.level, segment.reader.segment_id())?
            && let Some(level) = levels.level(self.level)?
        {
            let (reader, sight) = (level.segment(&way), &Sight::default());
            let segment = Segment { reader, split: &level.stats, ordinal: way.segment, sight, ..*segment };
            objects = Some((self.values.open(&segment)?, way));
        }
        Ok(Box::new(ObjectCounter {
            objects,
            wanted: self.wanted.clone(),
            seen: Marked::new(segment.reader.max_doc()),
            budget: segment.budget.clone(),
            _lease: lease,
        }))
    }
}

/// A bit for each document.
struct Marked {
    bits: Vec<u64>,
    count: u32,
}

impl Marked {
    fn new(docs: u32) -> Self {
        Self { bits: vec![0; docs.div_ceil(64) as usize], count: 0 }
    }

    /// Every document comes once at most.
    fn add(&mut self, docs: &[DocId]) {
        for doc in docs {
            self.bits[(doc / 64) as usize] |= 1 << (doc % 64);
        }
        self.count += docs.len() as u32;
    }

    fn has(&self, doc: DocId) -> bool {
        self.bits[(doc / 64) as usize] >> (doc % 64) & 1 == 1
    }
}

/// Goes through the objects once it is clear which documents matter.
struct ObjectCounter {
    objects: Option<(Column, Way)>,
    wanted: Arc<Wanted>,
    seen: Marked,
    budget: Arc<Budget>,
    _lease: Lease,
}

impl Collector for ObjectCounter {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        self.seen.add(block.docs);
        Ok(())
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        let mut buckets = Vec::new();
        if let Some((column, way)) = self.objects.as_ref().filter(|_| !self.wanted.keys.is_empty()) {
            // For each value, how many documents have it, and one more than
            // the last of them: objects are in the order of these.
            let mut counts: HashMap<u64, (u64, DocId)> = HashMap::new();
            for key in &self.wanted.keys {
                counts.extend(column.raw_of(key)?.map(|raw| (raw, (0, 0))));
            }
            let mut fetched = Fetched::default();
            let mut objects = Vec::with_capacity(BLOCK);
            for start in (0..way.num_objects()).step_by(BLOCK) {
                let end = way.num_objects().min(start + BLOCK as u32);
                self.budget.work(BLOCK)?;
                objects.clear();
                objects.extend((start..end).filter(|&object| self.seen.has(way.parent(object))));
                column.fetch(&objects, &mut fetched);
                for (i, raw) in fetched.raws.iter().enumerate() {
                    let Some((count, last)) = counts.get_mut(raw) else { continue };
                    let doc = way.parent(objects[fetched.at(i)]) + 1;
                    *count += u64::from(*last != doc);
                    *last = doc;
                }
            }
            for key in &self.wanted.keys {
                let count =
                    column.raw_of(key)?.and_then(|raw| counts.get(&raw)).map_or(0, |(count, _)| *count);
                if count > 0 {
                    buckets.push((key.clone(), Group { count, subs: Vec::new() }));
                }
            }
        }
        Ok(alone(Keyed { buckets, seen: u64::from(self.seen.count), ..Keyed::default() }, owners))
    }
}

/// A part for the one bucket all documents are in.
fn alone(part: Keyed, owners: &[u32]) -> Vec<Partial> {
    let mut parts = vec![Partial::Nothing; owners.len()];
    if let Some(first) = parts.first_mut() {
        *first = Partial::Keyed(Box::new(part));
    }
    parts
}

struct BoundWords {
    field: Field,
    wanted: Arc<Wanted>,
}

impl Bound for BoundWords {
    fn collector(&self, segment: &Segment<'_>, _: Subs) -> Result<Box<dyn Collector>> {
        let mut lease = Lease::new(segment.budget);
        lease.hold(segment.reader.max_doc() as usize / 8)?;
        Ok(Box::new(WordCounter {
            reader: segment.reader.clone(),
            field: self.field,
            wanted: self.wanted.clone(),
            seen: Marked::new(segment.reader.max_doc()),
            budget: segment.budget.clone(),
            _lease: lease,
        }))
    }
}

/// Looks words up in the index when it is clear which documents matter.
struct WordCounter {
    reader: SegmentReader,
    field: Field,
    wanted: Arc<Wanted>,
    seen: Marked,
    budget: Arc<Budget>,
    _lease: Lease,
}

impl Collector for WordCounter {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        self.seen.add(block.docs);
        Ok(())
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        let inverted = self.reader.inverted_index(self.field).map_err(read_error)?;
        let everything = self.seen.count == self.reader.max_doc();
        let mut buckets = Vec::new();
        for key in &self.wanted.keys {
            let Key::Text(word) = key else { continue };
            let term = Term::from_field_text(self.field, word);
            let Some(info) = inverted.get_term_info(&term).map_err(read_error)? else { continue };
            let count = if everything {
                u64::from(info.doc_freq)
            } else {
                self.budget.work(info.doc_freq as usize)?;
                let postings = inverted.read_postings_from_terminfo(&info, IndexRecordOption::Basic);
                let mut postings = postings.map_err(read_error)?;
                let mut count = 0;
                while postings.doc() != TERMINATED {
                    let doc = postings.doc();
                    count += u64::from(self.seen.has(doc));
                    postings.advance();
                }
                count
            };
            if count > 0 {
                buckets.push((key.clone(), Group { count, subs: Vec::new() }));
            }
        }
        Ok(alone(Keyed { buckets, seen: u64::from(self.seen.count), ..Keyed::default() }, owners))
    }
}
