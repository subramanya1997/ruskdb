//! Turning the documents of a page into hits.

mod columns;
mod document;
mod explained;
mod features;
mod fields;
mod lookups;
mod vectors;

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use ruskdb_common::{DOC_COUNT, Error, KeptSource, MODE_FIELD, Problem, Result};
use ruskdb_script::Context;
use ruskdb_split::{DocMapper, DocNumbers, SplitNumbers, read_error};
use serde_json::value::RawValue;
use serde_json::{Map, Value};
use tantivy::query::{EnableScoring, Query};
use tantivy::schema::Value as _;
use tantivy::{DocAddress, DocId, SegmentReader, TantivyDocument};

use crate::highlight::{Highlighter, Place};
use crate::leaf::{SplitStats, err};
use crate::nested::inner::{Section, Shown, Source, inside, wrapped};
use crate::profile::{Clock, Step};
use crate::query::Occasion;
use crate::query::mishap::Mishap;
use crate::query::sought::Holds;
use crate::query::two_steps::Among;
use crate::request::{SearchRequest, SourceFilter, StoredFields};
use crate::rescore::{self, Scoring};
use crate::response::{About, Hit, UNTOLD, single};
use crate::scripts::{Ready, only_about};
use crate::service::QueryContext;
use crate::together::Together;
use crate::top::Candidate;

use columns::ColumnAsked;
pub(crate) use columns::{Opened, SystemColumns, Values};
pub(crate) use document::{Document, Held, values_at};
use explained::explained;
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

/// Values of a hit that scripts have made, by the names of the fields.
struct Made {
    /// To be highlighted.
    marked: HashMap<String, Vec<Value>>,
    /// To be shown in nested objects.
    placed: HashMap<String, Vec<Value>>,
}

/// What to load of each hit from one index.
pub(crate) struct Fetcher {
    ctx: Arc<QueryContext>,
    /// The context of the documents, for what loads nested objects, and the
    /// path of these with the steps to it.
    objects: Option<(Arc<QueryContext>, String, Vec<String>)>,
    /// All of the search, for what objects are scored by if no query has
    /// picked them.
    together: Arc<Together>,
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
    /// What to show of the objects in a hit.
    inner: Vec<Section>,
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
        named: Vec<(String, Box<dyn Query>)>,
        shown: Vec<Shown>,
        occasion: &Occasion,
    ) -> Result<Self> {
        Self::make(ctx, None, index, request, explain, named, shown, occasion)
    }

    /// For the nested objects of a level, by its number. `root` is about the
    /// documents they are in.
    #[allow(clippy::too_many_arguments)]
    pub fn of_objects(
        root: &Arc<QueryContext>,
        level: usize,
        index: &str,
        request: &SearchRequest,
        explain: Option<Scoring>,
        named: Vec<(String, Box<dyn Query>)>,
        shown: Vec<Shown>,
        occasion: &Occasion,
    ) -> Result<Self> {
        Self::make(root, Some(level), index, request, explain, named, shown, occasion)
    }

    /// The same for objects that no query has picked, so that no score is to
    /// be explained.
    pub fn of_objects_alone(
        root: &Arc<QueryContext>,
        level: usize,
        index: &str,
        request: &SearchRequest,
        named: Vec<(String, Box<dyn Query>)>,
        occasion: &Occasion,
    ) -> Result<Self> {
        if request.explain {
            return Err(Error::invalid("[explain] of nested objects is not supported yet"));
        }
        Self::make(root, Some(level), index, request, None, named, Vec::new(), occasion)
    }

    #[allow(clippy::too_many_arguments)]
    fn make(
        root: &Arc<QueryContext>,
        level: Option<usize>,
        index: &str,
        request: &SearchRequest,
        explain: Option<Scoring>,
        mut named: Vec<(String, Box<dyn Query>)>,
        shown: Vec<Shown>,
        occasion: &Occasion,
    ) -> Result<Self> {
        let ctx = level.map_or(root, |level| &root.levels[level]);
        let objects = level.map(|level| {
            let levels = root.builder.mapper().levels();
            let (mut steps, mut next) = (Vec::new(), Some(level));
            while let Some(number) = next {
                next = levels[number].above;
                let outer = next.map_or(0, |above| levels[above].path.len() + 1);
                steps.push(levels[number].path[outer..].to_string());
            }
            steps.reverse();
            (root.clone(), levels[level].path.to_string(), steps)
        });
        let inner = shown.into_iter().map(|mut shown| {
            shown.request.named_scores = request.named_scores;
            Section::new(root, index, shown, occasion)
        });
        let inner = inner.collect::<Result<_>>()?;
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
        let fields = FieldPlan::resolve(&request.fields, root, ctx, occasion)?;
        let takes_apart = fields.reads_source() || vectors.is_asked();
        let filter = filter.map(|filter| SourceFilter { across: filter.across || takes_apart, ..filter });
        Ok(Self {
            ctx: ctx.clone(),
            objects,
            together: ctx.builder.among(occasion),
            inner,
            index: index.to_string(),
            // Elasticsearch has it at hand once it runs a script.
            with_id: request.stored_fields != Some(StoredFields::None) || !request.script_fields.is_empty(),
            with_source: request.returns_source(),
            filter,
            fields,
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
            || self.fields.system.iter().any(|(_, name)| name == "_version")
            || self.inner.iter().any(Section::needs_numbers)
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
            if let Some((root, ..)) = &self.objects {
                return self.read_nested(root, split, numbers, candidate, opened);
            }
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
        let source =
            self.source_of(mapper, &stored, split, address, opened, |name| self.takes_vector(name))?;
        let apart = mapper.held_apart(&stored);
        let vector = |name: &str| opened.vector(split.searcher(), segment, name, doc);
        let whole = |source| self.vectors.put_back(mapper, source, apart, vector);
        let source = source.map(whole).transpose()?;
        let made = self.made(segment, doc, opened)?;
        let mut holds = |query: &Arc<dyn Query>| opened.holds(query, split.searcher(), address);
        self.read_source(source.as_deref(), apart, made, doc, &mut holds, &mut hit)?;
        self.show_computed(segment, doc, opened, &mut hit)?;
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
        let numbers = numbers_of(split, numbers, address)?;
        if let Some(DocNumbers { version, seq_no }) = numbers {
            hit.version = self.version.then_some(version);
            let told = if mapper.hides_numbers() { UNTOLD } else { seq_no as i64 };
            hit.seq_no = self.seq_no.then_some(told);
            if self.about {
                let (routing, ignored) = (hit.routing.clone(), hit.ignored.clone());
                hit.about = Some(About { version, seq_no, routing, ignored });
            }
        }
        self.show_system(numbers, &mut hit);
        for (called, _) in self.fields.system.iter().filter(|(_, name)| name == DOC_COUNT) {
            let column = segment.fast_fields().column_opt::<u64>(DOC_COUNT).map_err(read_error)?;
            if let Some(count) = column.and_then(|column| column.first(doc)) {
                hit.fields.insert(called.clone(), vec![count].into());
            }
        }
        for column in &self.fields.series {
            let values = opened.show(segment, column, doc, None)?;
            hit.fields.insert(column.name.clone(), values.into());
        }
        let Hit { fields, ignored_values, .. } = &mut hit;
        self.vectors.read(split.searcher(), segment, doc, opened, fields, ignored_values)?;
        if let Some(source) = hit.source.take() {
            hit.source = Some(self.vectors.spell_out(source)?);
        }
        if !self.columns.is_empty() {
            self.timed(Step::Columns, || {
                self.read_columns(segment, doc, numbers, &from_source, opened, &mut hit)
            })?;
        }
        Ok(hit)
    }

    /// The source of a document. Vectors that nobody wants to see are not
    /// read for it.
    fn source_of<'a>(
        &self,
        mapper: &DocMapper,
        stored: &'a TantivyDocument,
        split: &SplitStats,
        DocAddress { segment_ord, doc_id: doc }: DocAddress,
        opened: &mut Opened,
        wanted: impl Fn(&str) -> bool,
    ) -> Result<Option<Cow<'a, str>>> {
        let segment = split.searcher().segment_reader(segment_ord).segment_id();
        let vectors = || opened.vectors(split.searcher(), segment);
        mapper.source_of(stored, doc, |name| wanted(name) || mapper.is_shared(name), vectors)
    }

    /// Whether what is shown of a hit needs the text of a vector.
    fn takes_vector(&self, name: &str) -> bool {
        let is_shown = self.with_source && self.filter.as_ref().is_none_or(|filter| !filter.drops(name));
        is_shown || self.fields.takes_vector(name)
    }

    /// The same with the objects that are shown in the hit.
    pub fn takes_any(&self, name: &str) -> bool {
        self.takes_vector(name) || self.inner.iter().any(|section| section.takes_vector(name))
    }

    fn made(&self, segment: &SegmentReader, doc: DocId, opened: &mut Opened) -> Result<Made> {
        let mut all = |step, fields: &[ColumnAsked]| {
            let one = |field: &ColumnAsked| {
                let values = self.timed(step, || opened.show(segment, field, doc, None))?;
                Ok((field.name.clone(), values))
            };
            fields.iter().map(one).collect::<Result<_>>()
        };
        Ok(Made {
            marked: all(Step::Highlight, &self.marked)?,
            placed: all(Step::Fields, &self.fields.placed)?,
        })
    }

    /// Fills in what `fields` asks for that is in no source.
    fn show_computed(
        &self,
        segment: &SegmentReader,
        doc: DocId,
        opened: &mut Opened,
        hit: &mut Hit,
    ) -> Result<()> {
        for field in &self.fields.computed {
            let values = self.timed(Step::Fields, || opened.show(segment, field, doc, None))?;
            if !values.is_empty() {
                hit.fields.insert(field.name.clone(), values.into());
            }
        }
        Ok(())
    }

    /// Fills in what `fields` asks for that every document has.
    fn show_system(&self, numbers: Option<DocNumbers>, hit: &mut Hit) {
        hit.fields.extend(self.fields.constants());
        for (called, name) in &self.fields.system {
            let values: Vec<Value> = match name.as_str() {
                "_id" => vec![hit.id.clone().into()],
                // Only documents may have one.
                DOC_COUNT => Vec::new(),
                "_index" => vec![self.index.clone().into()],
                MODE_FIELD => vec![self.ctx.builder.mapper().mode().name().into()],
                "_ignored" => hit.ignored.iter().cloned().map(Value::from).collect(),
                "_routing" => hit.routing.iter().cloned().map(Value::from).collect(),
                _ => numbers.iter().map(|numbers| numbers.version.into()).collect(),
            };
            if !values.is_empty() {
                hit.fields.insert(called.clone(), values.into());
            }
        }
    }

    fn read_columns(
        &self,
        segment: &SegmentReader,
        doc: DocId,
        numbers: Option<DocNumbers>,
        from_source: &[String],
        opened: &mut Opened,
        hit: &mut Hit,
    ) -> Result<()> {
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
        Ok(())
    }

    /// Loads a nested object by its place in its level.
    fn read_nested(
        &self,
        root: &QueryContext,
        split: &SplitStats,
        numbers: Option<&SplitNumbers>,
        candidate: &Candidate,
        opened: &mut Opened,
    ) -> Result<Hit> {
        let missing = || Error::Index("a nested object is in no document".into());
        let number = self.ctx.builder.level().ok_or_else(missing)?;
        let levels = split.levels().ok_or_else(missing)?;
        let level = levels.level(number)?.ok_or_else(missing)?;
        let (segment, way) = levels.home(number, candidate.doc.segment_ord)?.ok_or_else(missing)?;
        let object = candidate.doc.doc_id;
        let around = DocAddress::new(segment, way.parent(object));
        let stored: TantivyDocument =
            self.timed(Step::Stored, || split.searcher().doc(around)).map_err(read_error)?;
        let mapper = root.builder.mapper();
        let source =
            match self.source_of(mapper, &stored, split, around, opened, |name| self.takes_any(name))? {
                Some(raw) => Source::read(&raw, &[&*self.steps()[0]])?,
                None => Source::default(),
            };
        let source = source.with(numbers_of(split, numbers, around)?);
        let mut hit = Hit {
            index: self.index.clone(),
            id: stored.get_first(mapper.id_field()).and_then(|id| id.as_str()).unwrap_or_default().to_owned(),
            nested: self.steps().iter().cloned().zip(way.offsets(object)).collect(),
            hide_id: !self.with_id,
            score: candidate.score,
            ..Hit::default()
        };
        let object = source.at(&hit.nested);
        self.load_object(&level.stats, candidate, &source, object.as_ref(), opened, &mut hit)?;
        Ok(hit)
    }

    /// The paths to the nested objects this loads, each from the one before.
    pub fn steps(&self) -> &[String] {
        self.objects.as_ref().map_or(&[], |(_, _, steps)| steps)
    }

    /// Fills in what is asked for of a nested object, which `split` has as a
    /// document. `object` is what it is in the source, if that is known and
    /// has it.
    pub fn load_object(
        &self,
        split: &SplitStats,
        candidate: &Candidate,
        source: &Source,
        object: Option<&Map<String, Value>>,
        opened: &mut Opened,
        hit: &mut Hit,
    ) -> Result<()> {
        let (doc, segment) =
            (candidate.doc.doc_id, split.searcher().segment_reader(candidate.doc.segment_ord));
        let mapper = self.ctx.builder.mapper();
        let stored: Option<TantivyDocument> = match self.looks_into() && mapper.holds_apart() {
            true => Some(split.searcher().doc(candidate.doc).map_err(read_error)?),
            false => None,
        };
        let apart = stored.as_ref().and_then(|stored| mapper.held_apart(stored));
        if object.is_some() || apart.is_some() {
            let made = self.made(segment, doc, opened)?;
            let mut holds = |query: &Arc<dyn Query>| opened.holds(query, split.searcher(), candidate.doc);
            self.read_object((source, object), apart, made, doc, &mut holds, hit)?;
        }
        if object.is_none() && self.with_source && source.is_known() {
            hit.source = Some(RawValue::from_string("{}".into()).map_err(Error::internal)?);
        }
        // Objects have the version of the document. A sequence number is
        // only shown as the value of a field.
        hit.version = source.numbers.filter(|_| self.version).map(|numbers| numbers.version);
        self.show_computed(segment, doc, opened, hit)?;
        let Hit { fields, ignored_values, .. } = &mut *hit;
        self.vectors.read(split.searcher(), segment, doc, opened, fields, ignored_values)?;
        self.show_system(source.numbers, hit);
        let from_source: Vec<String> =
            hit.fields.keys().filter(|name| !self.only_stored(name)).cloned().collect();
        self.read_columns(segment, doc, source.numbers, &from_source, opened, hit)?;
        self.run_scripts(split, candidate, opened, hit);
        Ok(())
    }

    fn read_object(
        &self,
        (source, object): (&Source, Option<&Map<String, Value>>),
        apart: Option<&str>,
        made: Made,
        doc: DocId,
        holds: &mut Holds<'_>,
        hit: &mut Hit,
    ) -> Result<()> {
        let Some((root, path, _)) = &self.objects else { return Ok(()) };
        // Fields have their full names, in filters as well.
        let raw = object.map(|object| source.text(&wrapped(path, object)));
        let held = Held::new(raw.as_deref(), apart).with(made.marked);
        if let (true, Some(raw)) = (self.with_source, &raw) {
            let shown = match &self.filter {
                None if !self.vectors.spells_out() => inside(path, raw)?,
                filter => {
                    let picked = match filter {
                        Some(filter) => filter.pick(&held.source.fields)?,
                        None => RawValue::from_string(raw.clone()).map_err(Error::internal)?,
                    };
                    inside(path, self.vectors.spell_out(picked)?.get())?
                }
            };
            hit.source = Some(shown);
        }
        if !self.highlight(&held, doc, holds, hit)? {
            return Ok(());
        }
        if self.fields.reads_source() {
            (hit.fields, hit.ignored_values) = self.fields.read(&held, &made.placed, root);
        }
        self.stored.read(&held, &self.ctx, &mut hit.fields);
        Ok(())
    }

    /// Whether more than the source is wanted that is in it, or beside it.
    fn looks_into(&self) -> bool {
        self.highlighter.is_some() || self.fields.reads_source() || !self.stored.is_empty()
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
        self.explain.is_some() || !self.named.is_empty() || !self.inner.is_empty()
    }

    /// Whether hits tell what their scores are made of.
    pub fn explains(&self) -> bool {
        self.explain.is_some()
    }

    /// Whether scores of nested objects in the hits are shown.
    pub fn scores_objects(&self) -> bool {
        self.inner.iter().any(Section::is_scored)
    }

    /// Fills in which clauses hits match and what their scores are made of.
    /// The hits are of one split, in the order it has them: what looks for
    /// them only moves forward, and is set up once for all of them.
    pub fn account(
        &self,
        split: &SplitStats,
        numbers: Option<&SplitNumbers>,
        hits: &mut [(&Candidate, &mut Hit)],
        pool: &rayon::ThreadPool,
    ) -> Result<()> {
        if let Some(number) = self.ctx.builder.level() {
            let Some(levels) = split.levels() else { return Ok(()) };
            let Some(level) = levels.level(number)? else { return Ok(()) };
            return self.account_for(&level.stats.within(&self.together), hits, &[], pool);
        }
        if self.inner.is_empty() {
            return self.account_for(split, hits, &[], pool);
        }
        let mapper = self.ctx.builder.mapper();
        let paths: Vec<&str> = self.inner.iter().map(|section| section.outermost(&self.ctx)).collect();
        let mut opened = Opened::default();
        let source = |(Candidate { doc, .. }, _): &(&Candidate, &mut Hit)| {
            let stored: TantivyDocument = split.searcher().doc(*doc).map_err(read_error)?;
            let wanted = |name: &str| self.inner.iter().any(|section| section.takes_vector(name));
            let source = match self.source_of(mapper, &stored, split, *doc, &mut opened, wanted)? {
                Some(raw) => Source::read(&raw, &paths)?,
                None => Source::default(),
            };
            Ok(source.with(numbers_of(split, numbers, *doc)?))
        };
        let sources: Vec<Source> = hits.iter().map(source).collect::<Result<_>>()?;
        self.account_for(split, hits, &sources, pool)
    }

    /// The same where the `sources` have been read. There is one for each
    /// hit if there is anything to show of what is in them.
    pub fn account_for(
        &self,
        split: &SplitStats,
        hits: &mut [(&Candidate, &mut Hit)],
        sources: &[Source],
        pool: &rayon::ThreadPool,
    ) -> Result<()> {
        for section in &self.inner {
            section.fill(split, hits, sources, pool)?;
        }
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
            let mut open: Option<(u32, Among)> = None;
            for ((candidate, _), matched) in hits.iter().zip(&mut matched) {
                let DocAddress { segment_ord, doc_id: doc } = candidate.doc;
                if open.as_ref().is_none_or(|(ord, _)| *ord != segment_ord) {
                    let segment = split.searcher().segment_reader(segment_ord);
                    open = Some((segment_ord, Among::new(weight.scorer(segment, 1.0).map_err(err)?)));
                }
                let Some((_, among)) = &mut open else { continue };
                if among.has(doc) {
                    matched.push((name.clone(), single(among.score())));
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

    /// Returns whether to go on with the hit.
    fn highlight(&self, held: &Held<'_>, doc: DocId, holds: &mut Holds<'_>, hit: &mut Hit) -> Result<bool> {
        let Some(highlighter) = &self.highlighter else { return Ok(true) };
        let place = Place { index: &self.index, doc };
        match self.timed(Step::Highlight, || highlighter.highlight(&self.ctx, held, place, holds)) {
            Err(Error::Problem(problem)) => {
                self.mishap.set(*problem);
                return Ok(false);
            }
            found => hit.highlight = found?,
        }
        Ok(true)
    }

    /// Fills in everything that comes from the source, or from the values
    /// that are held `apart` from it or `made` for highlighting.
    fn read_source(
        &self,
        raw: Option<&str>,
        apart: Option<&str>,
        made: Made,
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
        if !self.looks_into() && filter.is_none() {
            return Ok(());
        }
        let held = self.timed(Step::Source, || Held::new(raw, apart).with(made.marked));
        if !self.highlight(&held, doc, holds, hit)? {
            return Ok(());
        }
        if self.fields.reads_source() {
            (hit.fields, hit.ignored_values) =
                self.timed(Step::Fields, || self.fields.read(&held, &made.placed, &self.ctx));
        }
        self.stored.read(&held, &self.ctx, &mut hit.fields);
        if let (Some(filter), Some(_)) = (filter, raw) {
            hit.source = Some(self.timed(Step::Filter, || filter.pick(&held.source.fields))?);
        }
        Ok(())
    }
}

fn numbers_of(
    split: &SplitStats,
    numbers: Option<&SplitNumbers>,
    DocAddress { segment_ord, doc_id }: DocAddress,
) -> Result<Option<DocNumbers>> {
    let Some(numbers) = numbers else { return Ok(None) };
    Ok(Some(numbers.of(split.searcher().segment_reader(segment_ord))?.get(doc_id)))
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
        let doc = candidate.doc.doc_id;
        let first = explained(&weight.explain(segment, doc).map_err(err)?, segment.schema(), doc)?;
        hit.explanation = Some(rescore::explain(passes, first, split, candidate)?);
    }
    Ok(())
}
