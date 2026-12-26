//! The words of a single document: where they are in it, and how common
//! they are in its index.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, LazyLock};

use futures::{StreamExt, TryStreamExt};
use ruskdb_analysis::Analyzer;
use ruskdb_common::{Error, FieldType, KeptSource, Problem, Result};
use ruskdb_metastore::SplitMeta;
use ruskdb_split::{MappedField, Scalar, read_error};
use serde_json::{Map, Value, json};
use tantivy::collector::Count;
use tantivy::index::SegmentId;
use tantivy::postings::Postings;
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{DocSet, SegmentReader, TERMINATED, Term};

use super::{OpenSplit, QueryContext, SearchService, join_err};
use crate::fetch::Document;
use crate::leaf::{SplitStats, err, for_all};
use crate::response::single;
use crate::together::Split;

/// Postings read to count how often the words of a document occur.
const MOST_POSTINGS: u64 = 100_000_000;

/// Which words to return, by what makes them characteristic.
#[derive(Debug, Clone)]
pub struct WordFilter {
    pub most: usize,
    pub term_freq: (u64, u64),
    pub doc_freq: (u64, u64),
    /// In letters. No upper bound if that is 0.
    pub length: (u64, u64),
}

impl Default for WordFilter {
    fn default() -> Self {
        Self { most: 25, term_freq: (1, u64::MAX), doc_freq: (1, u64::MAX), length: (0, 0) }
    }
}

/// A document whose words are wanted.
pub struct Given<'a> {
    pub source: Option<&'a str>,
    /// The values of fields that are stored by themselves, if the index has
    /// the document.
    pub stored: Option<&'a Map<String, Value>>,
}

/// What is wanted of the words of a document.
#[derive(Debug, Clone)]
pub struct VectorsAsked {
    /// Names of fields, or patterns. Without any it is those whose mapping
    /// says that their words are to be kept by document.
    pub fields: Option<Vec<String>>,
    /// Analyzers to use in place of the ones of the fields.
    pub analyzers: HashMap<String, String>,
    pub offsets: bool,
    pub positions: bool,
    pub field_statistics: bool,
    pub term_statistics: bool,
    pub filter: Option<WordFilter>,
}

impl Default for VectorsAsked {
    fn default() -> Self {
        Self {
            fields: None,
            analyzers: HashMap::new(),
            offsets: true,
            positions: true,
            field_statistics: true,
            term_statistics: false,
            filter: None,
        }
    }
}

/// Where a word is in a document. Offsets count UTF-16 units.
struct Place {
    position: usize,
    start: usize,
    end: usize,
}

type Places = BTreeMap<String, Vec<Place>>;

/// The words of a field in a document.
struct Vector {
    name: String,
    /// The nested objects that have the field, by the number of their level.
    level: Option<usize>,
    field: Field,
    /// Whether the index knows how often a word occurs in a document.
    counted: bool,
    words: Places,
}

#[derive(Debug, Clone, Copy, Default)]
struct Held {
    docs: u64,
    times: u64,
}

fn refused(reason: impl Into<String>) -> Error {
    Problem::bad("illegal_argument_exception", reason).into()
}

/// What a segment has of a field, deleted documents included. It takes going
/// through the dictionary and all documents, and never changes. Documents are
/// counted by their lengths, if the field keeps them.
fn of_segment(split: &Split, segment: &SegmentReader, field: Field, counted: bool) -> Result<OfField> {
    static KNOWN: LazyLock<moka::sync::Cache<(SegmentId, Field), OfField>> =
        LazyLock::new(|| moka::sync::Cache::new(100_000));
    let key = (segment.segment_id(), field);
    if let Some(known) = KNOWN.get(&key) {
        return Ok(known);
    }
    let inverted = segment.inverted_index(field).map_err(err)?;
    let mut terms = inverted.terms().stream().map_err(read_error)?;
    let mut sum_doc_freq = 0;
    while terms.advance() {
        sum_doc_freq += u64::from(terms.value().doc_freq);
    }
    let sum_ttf = if counted { split.tokens_in(segment, field).map_err(err)? } else { sum_doc_freq };
    let mut doc_count = 0;
    if let Some(lengths) = segment.fieldnorms_readers().get_field(field).map_err(read_error)? {
        doc_count = segment.doc_ids_alive().filter(|doc| lengths.fieldnorm_id(*doc) > 0).count() as u64;
    }
    let known = OfField { doc_count, sum_doc_freq, sum_ttf };
    KNOWN.insert(key, known);
    Ok(known)
}

/// Whether the documents of an index still have a field.
fn is_kept(kept: &KeptSource, path: &str) -> bool {
    match kept {
        KeptSource::Whole | KeptSource::Synthetic => true,
        KeptSource::Nothing => false,
        KeptSource::Part(filter) => {
            let alone = path.rsplit('.').fold(Value::from(0), |inner, name| json!({ name: inner }));
            filter.apply(&alone) == alone
        }
    }
}

/// The words of all values of a field.
fn places(
    ctx: &QueryContext,
    mapped: &MappedField,
    analyzer: Option<&Analyzer>,
    values: &[String],
) -> Places {
    let gap = ctx.value_gap(mapped);
    let mut words = Places::new();
    let (mut next, mut offset) = (0, 0);
    for value in values {
        // Up to where the value has been measured, in bytes and units.
        let mut measured = (0, 0);
        let mut units = |at: usize| {
            if at < measured.0 {
                measured = (0, 0);
            }
            measured.1 += value[measured.0..at].chars().map(char::len_utf16).sum::<usize>();
            measured.0 = at;
            measured.1
        };
        let mut last = None;
        for word in ctx.builder.spans_of_index(mapped, analyzer, value) {
            let place = Place {
                position: next + word.position,
                start: offset + units(word.range.start),
                end: offset + units(word.range.end),
            };
            last = last.max(Some(place.position));
            words.entry(word.text).or_default().push(place);
        }
        offset += units(value.len()) + 1;
        if let Some(last) = last {
            next = last + 1 + gap;
        }
    }
    words
}

/// The fields of documents, or of the nested objects of a level, that have a
/// name.
fn matching<'a>(
    of: &'a Arc<QueryContext>,
    name: &'a str,
) -> impl Iterator<Item = (&'a str, (&'a Arc<QueryContext>, &'a MappedField))> {
    of.builder.mapper().matching(name).map(move |field| (field.name.as_str(), (of, field)))
}

impl SearchService {
    /// The words of a document, by field.
    pub async fn vectors(
        &self,
        index: &str,
        given: Given<'_>,
        asked: &VectorsAsked,
        most_words: usize,
    ) -> Result<(Value, usize)> {
        let manifest = self.inner.metastore.manifest(index, self.inner.config.manifest_staleness).await?;
        let ctx = self.context(&manifest).await?;
        let mapper = ctx.builder.mapper();
        let kept = |name: &str| {
            let option = ctx.config.mapping.get(name).and_then(|field| field.text("term_vector"));
            option.is_some_and(|option| option != "no")
        };
        let chosen: BTreeMap<&str, (&Arc<QueryContext>, &MappedField)> = match &asked.fields {
            Some(names) => {
                // Copies that the documents have go before what is in objects.
                let all = ctx.levels.iter().rev().chain([&ctx]);
                let named = |of| names.iter().flat_map(move |name| matching(of, name));
                all.flat_map(named).collect()
            }
            None => {
                // Those of nested objects are never kept.
                let of_objects = ctx.levels.iter().rev().filter(|_| given.stored.is_none());
                let all = of_objects.chain([&ctx]).flat_map(|of| matching(of, "*"));
                all.filter(|(name, _)| given.stored.is_none() || kept(name)).collect()
            }
        };
        let document = Document::new(given.source.unwrap_or("{}"));
        // Fields of the same values are stored one by one.
        let stored = given.stored.into_iter().flatten();
        let by_source: HashMap<&str, &Value> = stored
            .filter_map(|(name, values)| Some((mapper.mapped(name)?.source.as_str(), values)))
            .collect();
        let mut vectors: Vec<Vector> = Vec::new();
        let mut found = 0;
        for (name, (of, mapped)) in chosen {
            if !mapped.indexed || !matches!(mapped.field_type, FieldType::Text | FieldType::Keyword) {
                continue;
            }
            let analyzer = match asked.analyzers.get(name) {
                Some(analyzer) => Some(mapper.analyzer(analyzer)?),
                None => None,
            };
            let values: Vec<&Value> = match given.stored {
                Some(stored) if !is_kept(mapper.kept_source(), &mapped.source) => {
                    let alike = || by_source.get(mapped.source.as_str()).copied().filter(|_| kept(name));
                    match stored.get(name).or_else(alike) {
                        Some(values) => values.as_array().into_iter().flatten().collect(),
                        None if kept(name) => {
                            return Err(refused(format!(
                                "term vectors of [{name}] are not supported yet, as the index keeps its values \
                                 neither in the [_source] nor by themselves: leave it out of [fields]"
                            )));
                        }
                        None => continue,
                    }
                }
                _ => document.values(&mapped.source),
            };
            if analyzer.as_ref().map_or(mapped.leaves_out_words(), Analyzer::leaves_out_words) {
                return Err(refused(format!(
                    "term vectors of [{name}] are not supported yet, as its analyzer makes words that the index does \
                     not hold: leave it out of [fields]"
                )));
            }
            let taken = values.into_iter().filter_map(|value| match mapped.taken(value) {
                Ok(Some(Scalar::Text(text))) => Some(text),
                _ => None,
            });
            let taken: Vec<String> = taken.collect();
            let words = places(of, mapped, analyzer.as_ref(), &taken);
            found += words.values().map(Vec::len).sum::<usize>();
            if found > most_words {
                return Err(refused(format!(
                    "term vectors have at most [{most_words}] words, name fewer [fields]"
                )));
            }
            if words.is_empty() {
                continue;
            }
            let entry = of.builder.mapper().schema().get_field_entry(mapped.field);
            let counted = mapped.field_type == FieldType::Text
                && entry.field_type().get_index_record_option() != Some(IndexRecordOption::Basic);
            let level = of.builder.level();
            vectors.push(Vector { name: name.to_string(), level, field: mapped.field, counted, words });
        }
        drop(document);
        let statistics = Statistics::read(self, &ctx, index, &manifest.splits, asked, &vectors).await?;
        let shown = vectors.into_iter().enumerate().map(|(at, vector)| {
            let name = vector.name.clone();
            (name, vector.show(asked, &statistics.fields[at], &statistics.words[at]))
        });
        Ok((Value::Object(shown.collect::<Map<_, _>>()), found))
    }
}

/// What an index knows of a field. Sums include deleted documents that have
/// not been merged away.
#[derive(Debug, Clone, Copy, Default)]
struct OfField {
    doc_count: u64,
    sum_doc_freq: u64,
    sum_ttf: u64,
}

/// What the index knows of the words of each vector.
#[derive(Default)]
struct Statistics {
    fields: Vec<OfField>,
    words: Vec<HashMap<String, Held>>,
}

impl Statistics {
    async fn read(
        service: &SearchService,
        ctx: &Arc<QueryContext>,
        index: &str,
        splits: &[SplitMeta],
        asked: &VectorsAsked,
        vectors: &[Vector],
    ) -> Result<Self> {
        let of_words = asked.term_statistics || asked.filter.is_some();
        let nothing = Self {
            fields: vec![OfField::default(); vectors.len()],
            words: vec![HashMap::new(); vectors.len()],
        };
        if vectors.is_empty() || (!of_words && !asked.field_statistics) {
            return Ok(nothing);
        }
        let opened = AtomicUsize::new(0);
        let mapper = ctx.builder.mapper();
        let open: Vec<_> = splits.iter().map(|split| service.reader(index, split, mapper, &opened)).collect();
        let concurrency = service.inner.config.split_concurrency.max(1);
        let open: Vec<OpenSplit> = futures::stream::iter(open).buffered(concurrency).try_collect().await?;
        // Documents of fields that do not keep their lengths.
        let mut exists = Vec::new();
        for (at, vector) in vectors.iter().enumerate() {
            let builder = &vector.level.map_or(ctx, |level| &ctx.levels[level]).builder;
            if !builder.mapper().schema().get_field_entry(vector.field).has_fieldnorms() {
                let query = json!({ "exists": { "field": vector.name } });
                exists.push((at, vector.level, builder.build(&query)?));
            }
        }
        let wanted: Vec<(Option<usize>, Field, bool, Vec<String>)> = vectors
            .iter()
            .map(|vector| {
                let words = if of_words { vector.words.keys().cloned().collect() } else { Vec::new() };
                (vector.level, vector.field, vector.counted, words)
            })
            .collect();
        let _core = service.inner.cores.turn().await.map_err(Error::internal)?;
        let pool = service.inner.io_pool.clone();
        let count = move || {
            let mut all = nothing;
            for (at, level, exists) in &exists {
                for stats in held_in(&open, *level)? {
                    all.fields[*at].doc_count += stats.run(&**exists, &Count)? as u64;
                }
            }
            let left = AtomicU64::new(MOST_POSTINGS);
            for (at, (level, field, counted, words)) in wanted.iter().enumerate() {
                let splits = held_in(&open, *level)?;
                let segments = splits.iter().flat_map(|stats| {
                    let split: &Split = stats.split();
                    split.searcher.segment_readers().iter().map(move |segment| (split, segment))
                });
                let segments: Vec<(&Split, &SegmentReader)> = segments.collect();
                let each = |(split, segment): &(&Split, &SegmentReader)| {
                    let held = held_words(segment, *field, *counted, words, &left)?;
                    Ok((of_segment(split, segment, *field, *counted)?, held))
                };
                for (part, held) in for_all(&pool, &segments, each)? {
                    let field = &mut all.fields[at];
                    field.doc_count += part.doc_count;
                    field.sum_doc_freq += part.sum_doc_freq;
                    field.sum_ttf += part.sum_ttf;
                    for (word, held) in words.iter().zip(held).filter(|(_, held)| held.docs > 0) {
                        let known = all.words[at].entry(word.clone()).or_default();
                        known.docs += held.docs;
                        known.times += held.times;
                    }
                }
            }
            Ok(all)
        };
        tokio::task::spawn_blocking(count).await.map_err(join_err)?
    }
}

/// What splits have of their documents, or of the nested objects of a level.
fn held_in(splits: &[OpenSplit], level: Option<usize>) -> Result<Vec<Arc<SplitStats>>> {
    let of = |split: &OpenSplit| match level {
        None => Ok(Some(split.stats.clone())),
        Some(level) => {
            let Some(levels) = split.stats.levels() else { return Ok(None) };
            Ok(levels.level(level)?.map(|level| level.stats.clone()))
        }
    };
    splits.iter().filter_map(|split| of(split).transpose()).collect()
}

/// How common words are in a segment.
fn held_words(
    segment: &SegmentReader,
    field: Field,
    counted: bool,
    words: &[String],
    left: &AtomicU64,
) -> Result<Vec<Held>> {
    let inverted = segment.inverted_index(field).map_err(err)?;
    let mut all = Vec::with_capacity(words.len());
    for word in words {
        let info = inverted.get_term_info(&Term::from_field_text(field, word)).map_err(read_error)?;
        let Some(info) = info else {
            all.push(Held::default());
            continue;
        };
        let docs = u64::from(info.doc_freq);
        if !counted {
            all.push(Held { docs, times: docs });
            continue;
        }
        #[allow(deprecated)] // Later versions of Rust call it `try_update`.
        if left.fetch_update(Relaxed, Relaxed, |left| left.checked_sub(docs)).is_err() {
            return Err(refused(
                "the words are too common to count how often they occur, name fewer [fields] or ask without \
                 [term_statistics]",
            ));
        }
        let mut postings =
            inverted.read_postings_from_terminfo(&info, IndexRecordOption::WithFreqs).map_err(read_error)?;
        let mut times = 0;
        while postings.doc() != TERMINATED {
            times += u64::from(postings.term_freq());
            postings.advance();
        }
        all.push(Held { docs, times });
    }
    Ok(all)
}

impl WordFilter {
    /// The words it lets through with their scores: the more often they
    /// occur in the document and the fewer documents have them, the higher.
    fn pick<'a>(
        &self,
        words: &'a Places,
        field: &OfField,
        held: &HashMap<String, Held>,
    ) -> Vec<(&'a str, f32)> {
        let within = |n: u64, (least, most): (u64, u64)| (least..=most).contains(&n);
        let mut best: Vec<(&str, f32)> = Vec::new();
        for (word, places) in words {
            let times = places.len() as u64;
            let Some(Held { docs, .. }) = held.get(word) else { continue };
            let length = word.chars().count() as u64;
            let (shortest, longest) = self.length;
            if !within(times, self.term_freq)
                || !within(*docs, self.doc_freq)
                || !within(length, (shortest, if longest == 0 { u64::MAX } else { longest }))
            {
                continue;
            }
            let rarity = 1.0 + ((field.doc_count + 1) as f64 / (docs + 1) as f64).ln();
            let score = times as f32 * rarity as f32;
            if best.len() < self.most {
                best.push((word, score));
                continue;
            }
            // Of several that are the worst the first one goes.
            let worst = best.iter().enumerate().min_by(|(_, a), (_, b)| a.1.total_cmp(&b.1));
            if let Some((at, _)) = worst.filter(|(_, worst)| worst.1 < score) {
                best.remove(at);
                best.push((word, score));
            }
        }
        best.sort_unstable_by_key(|(word, _)| *word);
        best
    }
}

impl Vector {
    fn show(&self, asked: &VectorsAsked, field: &OfField, held: &HashMap<String, Held>) -> Value {
        let chosen: Vec<(&str, Option<f32>)> = match &asked.filter {
            Some(filter) => {
                let best = filter.pick(&self.words, field, held).into_iter();
                best.map(|(word, score)| (word, Some(score))).collect()
            }
            None => self.words.keys().map(|word| (word.as_str(), None)).collect(),
        };
        let mut terms = Map::new();
        for (word, score) in chosen {
            let places = &self.words[word];
            let mut term = Map::new();
            if let (true, Some(held)) = (asked.term_statistics, held.get(word)) {
                term.insert("doc_freq".into(), json!(held.docs));
                term.insert("ttf".into(), json!(held.times));
            }
            term.insert("term_freq".into(), json!(places.len()));
            if asked.positions || asked.offsets {
                let tokens = places.iter().map(|place| {
                    let mut token = Map::new();
                    if asked.positions {
                        token.insert("position".into(), json!(place.position));
                    }
                    if asked.offsets {
                        token.insert("start_offset".into(), json!(place.start));
                        token.insert("end_offset".into(), json!(place.end));
                    }
                    Value::Object(token)
                });
                term.insert("tokens".into(), tokens.collect());
            }
            if let Some(score) = score {
                term.insert("score".into(), single(score));
            }
            terms.insert(word.to_string(), Value::Object(term));
        }
        let mut shown = Map::new();
        if asked.field_statistics {
            shown.insert(
                "field_statistics".into(),
                json!({
                    "sum_doc_freq": field.sum_doc_freq, "doc_count": field.doc_count, "sum_ttf": field.sum_ttf,
                }),
            );
        }
        shown.insert("terms".into(), Value::Object(terms));
        Value::Object(shown)
    }
}
