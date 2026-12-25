//! Turning the documents of a page into hits.

mod columns;
mod document;
mod features;
mod fields;
mod lookups;
mod vectors;

use std::collections::HashMap;
use std::sync::Arc;

use ruskdb_common::{DOC_COUNT, Error, KeptSource, MODE_FIELD, Problem, Result};
use ruskdb_script::Context;
use ruskdb_split::{DocNumbers, SplitNumbers, read_error};
use serde_json::value::RawValue;
use serde_json::{Value, json};
use tantivy::query::{EnableScoring, Explanation, Query, Scorer};
use tantivy::schema::{Schema, Value as _};
use tantivy::{DocAddress, DocId, TantivyDocument};

use crate::describe::with_names;
use crate::highlight::{Highlighter, Place};
use crate::leaf::{SplitStats, err};
use crate::profile::{Clock, Step};
use crate::query::Occasion;
use crate::query::mishap::Mishap;
use crate::query::sought::Holds;
use crate::request::{SearchRequest, SourceFilter, StoredFields};
use crate::rescore::{self, Scoring};
use crate::response::{About, Hit, single};
use crate::scripts::{Ready, only_about};
use crate::service::QueryContext;
use crate::top::Candidate;

use columns::ColumnAsked;
pub(crate) use columns::{Opened, SystemColumns, Values};
pub(crate) use document::{Document, Held, values_at};
pub(crate) use features::no_column;
pub(crate) use fields::stored_values;
use fields::{FieldPlan, StoredPlan};
use lookups::LookupPlan;
pub(crate) use lookups::Sought;
use vectors::VectorPlan;
pub(crate) use vectors::is_long;

/// Fields that may be read from columns, unless the index says otherwise.
const MAX_COLUMNS: u64 = 100;
/// The same for those that scripts make.
const MAX_SCRIPTS: u64 = 32;

/// A field made by a script.
struct Scripted {
    name: String,
    script: Ready,
    ignore_failure: bool,
}

/// What to load of each hit from one index.
pub(crate) struct Fetcher {
    ctx: Arc<QueryContext>,
    index: String,
    with_id: bool,
    with_source: bool,
    filter: Option<SourceFilter>,
    fields: FieldPlan,
    stored: StoredPlan,
    /// Whether to give sources the form of synthetic ones.
    reshapes: bool,
    columns: Vec<ColumnAsked>,
    vectors: VectorPlan,
    lookups: Option<LookupPlan>,
    scripts: Vec<Scripted>,
    version: bool,
    seq_no: bool,
    about: bool,
    explain: Option<Scoring>,
    named: Vec<(String, Box<dyn Query>)>,
    named_scores: bool,
    highlighter: Option<Highlighter>,
    /// The fields to highlight whose values a script makes.
    marked: Vec<ColumnAsked>,
    /// Told what goes wrong with a hit, which fails its index only.
    mishap: Mishap,
    /// Measures the steps, if somebody wants to know.
    pub clock: Option<Clock>,
}

impl Fetcher {
    /// `explain` is what scores are made of, if that is to be told, and
    /// `named` are the clauses to report on.
    pub fn new(
        ctx: &Arc<QueryContext>,
        index: &str,
        request: &SearchRequest,
        explain: Option<Scoring>,
        mut named: Vec<(String, Box<dyn Query>)>,
        occasion: &Occasion,
    ) -> Result<Self> {
        let limit = ctx.number_setting("max_docvalue_fields_search", MAX_COLUMNS);
        let wanted: usize = request.docvalue_fields.iter().map(|asked| ColumnAsked::count(asked, ctx)).sum();
        if wanted as u64 > limit {
            return Err(Problem::bad(
                "illegal_argument_exception",
                format!(
                    "Trying to retrieve too many docvalue_fields. Must be less than or equal to: [{limit}] but was \
                     [{wanted}]. This limit can be set by changing the [index.max_docvalue_fields_search] index \
                     level setting."
                ),
            )
            .into());
        }
        let limit = ctx.number_setting("max_script_fields", MAX_SCRIPTS);
        if request.script_fields.len() as u64 > limit {
            return Err(Error::invalid(format!(
                "Trying to retrieve too many script_fields. Must be less than or equal to: [{limit}] but was [{}]. \
                 This limit can be set by changing the [index.max_script_fields] index level setting.",
                request.script_fields.len()
            )));
        }
        // Where no hit is shown, nobody looks at them.
        let shown = request.script_fields.iter().filter(|_| request.size > 0);
        let scripts = shown.map(|field| {
            let script = Ready::new(field.script.clone(), Context::Field, ctx.builder.fields(), occasion)?;
            Ok(Scripted { name: field.name.clone(), script, ignore_failure: field.ignore_failure })
        });
        let scripts = scripts.collect::<Result<_>>()?;
        let mut columns: Vec<ColumnAsked> = Vec::new();
        for asked in &request.docvalue_fields {
            columns.extend(ColumnAsked::resolve(asked, ctx, index, occasion)?);
        }
        let builder = &ctx.builder;
        let chooses = request.source_filter.as_ref().is_some_and(SourceFilter::chooses);
        if chooses && *builder.mapper().kept_source() == KeptSource::Nothing {
            return Err(Error::invalid(format!(
                "unable to fetch fields from _source field: _source is disabled in the mappings for index [{index}]"
            )));
        }
        let highlighter = match &request.highlight {
            Some(spec) => {
                let query = request.found_by.as_ref().or(request.query.as_ref());
                Some(Highlighter::new(ctx, spec, query, !request.knn.is_empty(), occasion)?)
            }
            None => None,
        };
        let marked = highlighter.iter().flat_map(Highlighter::fields);
        let marked = marked.filter(|field| field.runtime.is_some() || field.script.is_some());
        let marked =
            marked.map(|field| ColumnAsked::made(field, None, ctx, occasion)).collect::<Result<_>>()?;
        // Of clauses with the same name the last one counts.
        named.reverse();
        named.sort_by(|a, b| a.0.cmp(&b.0));
        named.dedup_by(|a, b| a.0 == b.0);
        let count = named.len();
        named.sort_by_key(|(name, _)| place_of_name(name, count));
        let (vectors, filter) = VectorPlan::resolve(request, ctx)?;
        Ok(Self {
            ctx: ctx.clone(),
            index: index.to_string(),
            // Elasticsearch has it at hand once it runs a script.
            with_id: request.stored_fields != Some(StoredFields::None) || !request.script_fields.is_empty(),
            with_source: request.returns_source(),
            filter,
            fields: FieldPlan::resolve(&request.fields, ctx, occasion)?,
            stored: StoredPlan::resolve(request.stored_fields.as_ref(), ctx)?,
            reshapes: request.force_synthetic_source
                && *builder.mapper().kept_source() != KeptSource::Synthetic,
            columns,
            vectors,
            lookups: LookupPlan::resolve(&request.fields, ctx, index, occasion)?,
            scripts,
            version: request.version,
            seq_no: request.seq_no_primary_term,
            about: request.about,
            explain,
            named,
            named_scores: request.named_scores,
            highlighter,
            marked,
            mishap: occasion.mishap.clone(),
            clock: request.profile.then(Clock::default),
        })
    }

    fn timed<T>(&self, step: Step, work: impl FnOnce() -> T) -> T {
        Clock::time(self.clock.as_ref(), step, 1, work)
    }

    pub fn index(&self) -> &str {
        &self.index
    }

    pub fn ctx(&self) -> &QueryContext {
        &self.ctx
    }

    /// Whether versions or sequence numbers are wanted, which are read apart
    /// from everything else.
    pub fn needs_numbers(&self) -> bool {
        self.version
            || self.seq_no
            || self.about
            || self.columns.iter().any(ColumnAsked::is_number)
            || self.fields.system.iter().any(|name| name == "_version")
            || self.lookups.as_ref().is_some_and(LookupPlan::needs_numbers)
    }

    /// Loads one hit. Call from a blocking thread.
    pub fn load(
        &self,
        split: &SplitStats,
        numbers: Option<&SplitNumbers>,
        candidate: &Candidate,
        opened: &mut Opened,
    ) -> Result<Hit> {
        self.timed(Step::Whole, || {
            let mut hit = self.read(split, numbers, candidate, opened)?;
            self.run_scripts(split, candidate, opened, &mut hit);
            if let Some(lookups) = &self.lookups {
                hit.sought = lookups.read(split, numbers, candidate, opened)?;
            }
            Ok(hit)
        })
    }

    fn read(
        &self,
        split: &SplitStats,
        numbers: Option<&SplitNumbers>,
        candidate: &Candidate,
        opened: &mut Opened,
    ) -> Result<Hit> {
        let mapper = self.ctx.builder.mapper();
        let address = candidate.doc;
        let segment = split.searcher().segment_reader(address.segment_ord);
        let doc = address.doc_id;
        let stored: TantivyDocument =
            self.timed(Step::Stored, || split.searcher().doc(address)).map_err(read_error)?;
        let text = |field| stored.get_first(field).and_then(|v| v.as_str()).map(str::to_owned);
        let mut hit = Hit {
            index: self.index.clone(),
            id: text(mapper.id_field()).unwrap_or_default(),
            hide_id: !self.with_id,
            score: candidate.score,
            ..Hit::default()
        };
        let vector = |name: &str| opened.vector(split.searcher(), segment, name, doc);
        let source = self.vectors.put_back(mapper, &stored, vector)?;
        let made = self.marked.iter().map(|field| {
            let values = self.timed(Step::Highlight, || opened.show(segment, field, doc, None))?;
            Ok((field.name.clone(), values))
        });
        let made = made.collect::<Result<HashMap<_, _>>>()?;
        let mut holds = |query: &Arc<dyn Query>| opened.holds(query, split.searcher(), address);
        let apart = mapper.held_apart(&stored);
        self.read_source(source.as_deref(), apart, made, doc, &mut holds, &mut hit)?;
        for field in &self.fields.computed {
            let values = self.timed(Step::Fields, || opened.show(segment, field, doc, None))?;
            if !values.is_empty() {
                hit.fields.insert(field.name.clone(), values.into());
            }
        }
        // What `fields` shows is not shown again as `docvalue_fields` would,
        // but values that are stored are followed by those.
        let from_source: Vec<String> = match self.columns.is_empty() {
            true => Vec::new(),
            false => hit.fields.keys().filter(|name| !self.only_stored(name)).cloned().collect(),
        };
        if mapper.system_fields().is_some() && self.with_id {
            let system = split.system_columns()?;
            let at = address.segment_ord as usize;
            hit.ignored = system.ignored[at].of(doc)?;
            hit.routing = system.routing[at].of(doc)?.pop();
        }
        let numbers = numbers.map(|numbers| Ok::<_, Error>(numbers.of(segment)?.get(doc))).transpose()?;
        if let Some(DocNumbers { version, seq_no }) = numbers {
            hit.version = self.version.then_some(version);
            hit.seq_no = self.seq_no.then_some(seq_no);
            if self.about {
                let (routing, ignored) = (hit.routing.clone(), hit.ignored.clone());
                hit.about = Some(About { version, seq_no, routing, ignored });
            }
        }
        for name in &self.fields.system {
            let values: Vec<Value> = match name.as_str() {
                "_id" => vec![hit.id.clone().into()],
                DOC_COUNT => {
                    let column = segment.fast_fields().column_opt::<u64>(DOC_COUNT).map_err(read_error)?;
                    column.and_then(|column| column.first(doc)).map(Value::from).into_iter().collect()
                }
                "_index" => vec![self.index.clone().into()],
                MODE_FIELD => vec![mapper.mode().name().into()],
                "_ignored" => hit.ignored.iter().cloned().map(Value::from).collect(),
                "_routing" => hit.routing.iter().cloned().map(Value::from).collect(),
                _ => numbers.iter().map(|numbers| numbers.version.into()).collect(),
            };
            if !values.is_empty() {
                hit.fields.insert(name.clone(), values.into());
            }
        }
        for column in &self.fields.series {
            let values = opened.show(segment, column, doc, None)?;
            hit.fields.insert(column.name.clone(), values.into());
        }
        self.vectors.read(split.searcher(), segment, doc, opened, &mut hit.fields)?;
        if let Some(source) = hit.source.take() {
            hit.source = Some(self.vectors.spell_out(source)?);
        }
        if self.columns.is_empty() {
            return Ok(hit);
        }
        self.timed(Step::Columns, || {
            for column in self.columns.iter().filter(|column| !from_source.contains(&column.name)) {
                let values = opened.show(segment, column, doc, numbers)?;
                if values.is_empty() {
                    continue;
                }
                match hit.fields.get_mut(&column.name) {
                    Some(Value::Array(found)) if self.only_stored(&column.name) => found.extend(values),
                    _ => drop(hit.fields.insert(column.name.clone(), values.into())),
                }
            }
            Ok(hit)
        })
    }

    /// Fields of scripts give way to others of the same name.
    fn run_scripts(&self, split: &SplitStats, candidate: &Candidate, opened: &mut Opened, hit: &mut Hit) {
        let DocAddress { segment_ord, doc_id: doc } = candidate.doc;
        let segment = split.searcher().segment_reader(segment_ord);
        for Scripted { name, script, ignore_failure } in &self.scripts {
            let run = opened.run(script, segment);
            let values = match ignore_failure {
                true => run.on(doc, |env| Ok(env.run_values().unwrap_or_default())),
                false => run.on(doc, |env| env.run_values()),
            };
            // Where something went wrong the hit is not shown.
            let Some(values) = values.filter(|values| !values.is_empty()) else { continue };
            hit.fields.entry(name.clone()).or_insert_with(|| values.into());
        }
    }

    /// Whether the values of a field are shown for being stored.
    fn only_stored(&self, name: &str) -> bool {
        self.stored.shows(name) && !self.fields.shows(name)
    }

    /// Whether hits tell how they came about, see [`account`](Self::account).
    pub fn accounts(&self) -> bool {
        self.explain.is_some() || !self.named.is_empty()
    }

    /// Fills in which clauses hits match and what their scores are made of.
    /// The hits are of one split, in the order it has them: what looks for
    /// them only moves forward, and is set up once for all of them.
    pub fn account(&self, split: &SplitStats, hits: &mut [(&Candidate, &mut Hit)]) -> Result<()> {
        let (clock, times) = (self.clock.as_ref(), hits.len());
        let segments = split.searcher().segment_readers();
        let docs: Vec<_> = hits
            .iter()
            .map(|(Candidate { doc, .. }, _)| (segments[doc.segment_ord as usize].segment_id(), doc.doc_id))
            .collect();
        only_about(docs.into_iter(), || {
            Clock::time(clock, Step::Whole, times, || {
                if !self.named.is_empty() {
                    Clock::time(clock, Step::Named, times, || self.name_clauses(split, hits))?;
                }
                match &self.explain {
                    Some(scoring) => {
                        Clock::time(clock, Step::Explain, times, || explain(scoring, split, hits))
                    }
                    None => Ok(()),
                }
            })
        })
    }

    fn name_clauses(&self, split: &SplitStats, hits: &mut [(&Candidate, &mut Hit)]) -> Result<()> {
        let scoring = EnableScoring::enabled_from_statistics_provider(split, split.searcher());
        let mut matched: Vec<Vec<(String, Value)>> = vec![Vec::new(); hits.len()];
        for (name, query) in &self.named {
            let weight = query.weight(scoring).map_err(err)?;
            let mut open: Option<(u32, Box<dyn Scorer>)> = None;
            for ((candidate, _), matched) in hits.iter().zip(&mut matched) {
                let DocAddress { segment_ord, doc_id: doc } = candidate.doc;
                if open.as_ref().is_none_or(|(ord, _)| *ord != segment_ord) {
                    let segment = split.searcher().segment_reader(segment_ord);
                    open = Some((segment_ord, weight.scorer(segment, 1.0).map_err(err)?));
                }
                let Some((_, scorer)) = &mut open else { continue };
                if scorer.doc() == doc || (scorer.doc() < doc && scorer.seek(doc) == doc) {
                    matched.push((name.clone(), single(scorer.score())));
                }
            }
        }
        for ((_, hit), matched) in hits.iter_mut().zip(matched).filter(|(_, matched)| !matched.is_empty()) {
            hit.matched_queries = Some(match self.named_scores {
                true => Value::Object(matched.into_iter().collect()),
                false => matched.into_iter().map(|(name, _)| Value::from(name)).collect(),
            });
        }
        Ok(())
    }

    /// Fills in everything that comes from the source, or from the values
    /// that are held `apart` from it or `made` for highlighting.
    fn read_source(
        &self,
        raw: Option<&str>,
        apart: Option<&str>,
        made: HashMap<String, Vec<Value>>,
        doc: DocId,
        holds: &mut Holds<'_>,
        hit: &mut Hit,
    ) -> Result<()> {
        let reshaped = match raw.filter(|_| self.reshapes) {
            Some(raw) => {
                let document = serde_json::from_str(raw).map_err(Error::internal)?;
                Some(self.ctx.builder.mapper().synthetic(raw, &document).to_string())
            }
            None => None,
        };
        let raw = reshaped.as_deref().or(raw);
        if let (true, None, Some(raw)) = (self.with_source, &self.filter, raw) {
            hit.source = Some(RawValue::from_string(raw.to_string()).map_err(Error::internal)?);
        }
        let filter = self.filter.as_ref().filter(|_| self.with_source);
        let looks_into = self.highlighter.is_some() || self.fields.reads_source() || !self.stored.is_empty();
        if !looks_into && filter.is_none() {
            return Ok(());
        }
        let held = self.timed(Step::Source, || Held::new(raw, apart).with(made));
        if let Some(highlighter) = &self.highlighter {
            let place = Place { index: &self.index, doc };
            let found = self.timed(Step::Highlight, || highlighter.highlight(&self.ctx, &held, place, holds));
            hit.highlight = match found {
                Err(Error::Problem(problem)) => {
                    self.mishap.set(*problem);
                    return Ok(());
                }
                found => found?,
            };
        }
        if self.fields.reads_source() {
            (hit.fields, hit.ignored_values) =
                self.timed(Step::Fields, || self.fields.read(&held, &self.ctx));
        }
        self.stored.read(&held, &self.ctx, &mut hit.fields);
        if let (Some(filter), Some(_)) = (filter, raw) {
            hit.source = Some(self.timed(Step::Filter, || filter.pick(&held.source.fields))?);
        }
        Ok(())
    }
}

/// Where the reference has a name among `count` others: the order of a hash
/// table of Java, which clients see in the list of the clauses that match.
fn place_of_name(name: &str, count: usize) -> u32 {
    let places = (count * 4).div_ceil(3).next_power_of_two().max(16) as u32;
    let hash = name.encode_utf16().fold(0u32, |hash, unit| hash.wrapping_mul(31).wrapping_add(unit.into()));
    (hash ^ hash >> 16) & (places - 1)
}

/// Fills in what the scores of hits are made of.
fn explain(
    Scoring { query, passes }: &Scoring,
    split: &SplitStats,
    hits: &mut [(&Candidate, &mut Hit)],
) -> Result<()> {
    let scoring = EnableScoring::enabled_from_statistics_provider(split, split.searcher());
    let weight = query.weight(scoring).map_err(err)?;
    for (candidate, hit) in hits {
        let segment = split.searcher().segment_reader(candidate.doc.segment_ord);
        let first =
            explained(&weight.explain(segment, candidate.doc.doc_id).map_err(err)?, segment.schema())?;
        hit.explanation = Some(rescore::explain(passes, first, split, candidate)?);
    }
    Ok(())
}

/// How a score came about, in Elasticsearch's shape.
pub(crate) fn explained(explanation: &Explanation, schema: &Schema) -> Result<Value> {
    fn shape(node: &Value, schema: &Schema) -> Value {
        let mut description = match node["description"].as_str().unwrap_or_default() {
            "AllQuery" => "*:*".to_string(),
            "BooleanClause. sum of ..." => "sum of:".to_string(),
            description => with_names(description, schema),
        };
        for context in node["context"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            let context = with_names(context, schema);
            match context.strip_prefix("Term=") {
                Some(term) => description = format!("weight({term}), product of:"),
                None => description.push_str(&format!(" [{context}]")),
            }
        }
        let details = node["details"].as_array().into_iter().flatten();
        let details: Vec<Value> = details.map(|node| shape(node, schema)).collect();
        json!({ "value": node["value"], "description": description, "details": details })
    }
    // Its parts cannot be reached but by writing it.
    let text = serde_json::to_string(explanation).map_err(Error::internal)?;
    Ok(shape(&serde_json::from_str(&text).map_err(Error::internal)?, schema))
}
