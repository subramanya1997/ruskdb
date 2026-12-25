//! Turning the documents of a page into hits.

mod columns;
mod document;
mod fields;

use std::sync::Arc;

use ruskdb_common::{Error, Problem, Result};
use ruskdb_split::read_error;
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};
use tantivy::query::{EnableScoring, Explanation, Query};
use tantivy::schema::Value as _;
use tantivy::{DocSet, TantivyDocument};

use crate::highlight::Highlighter;
use crate::leaf::{SplitStats, err};
use crate::ranking::Held;
use crate::request::{SearchRequest, SourceFilter, StoredFields};
use crate::rescore::{self, Pass};
use crate::response::{Hit, single};
use crate::service::QueryContext;
use crate::top::Candidate;

use columns::ColumnAsked;
pub(crate) use columns::{Opened, SystemColumns};
pub(crate) use document::Document;
use fields::FieldPlan;

/// Values that are read from columns for one hit at most.
const MAX_COLUMNS: usize = 100;

/// What to load of each hit from one index.
pub(crate) struct Fetcher {
    ctx: Arc<QueryContext>,
    index: String,
    with_id: bool,
    with_source: bool,
    filter: Option<SourceFilter>,
    fields: FieldPlan,
    columns: Vec<ColumnAsked>,
    version: bool,
    seq_no: bool,
    explain: Option<(Box<dyn Query>, Vec<Pass>)>,
    named: Vec<(String, Box<dyn Query>)>,
    named_scores: bool,
    highlighter: Option<Highlighter>,
}

impl Fetcher {
    pub fn new(ctx: &Arc<QueryContext>, index: &str, request: &SearchRequest) -> Result<Self> {
        let mut columns: Vec<ColumnAsked> = Vec::new();
        for asked in &request.docvalue_fields {
            columns.extend(ColumnAsked::resolve(asked, ctx, index)?);
        }
        if columns.len() > MAX_COLUMNS {
            return Err(Problem::bad(
                "illegal_argument_exception",
                format!(
                    "Trying to retrieve too many docvalue_fields. Must be less than or equal to: [{MAX_COLUMNS}] \
                     but was [{}]. This limit can be set by changing the [index.max_docvalue_fields_search] index \
                     level setting.",
                    columns.len()
                ),
            )
            .into());
        }
        let has_versions = ctx.builder.mapper().system_fields().is_some();
        let builder = &ctx.builder;
        let explain = match (request.explain, &request.query) {
            (false, _) => None,
            (true, query) => {
                let query = match query {
                    Some(query) => builder.build(query)?,
                    None => Box::new(tantivy::query::AllQuery),
                };
                Some((query, rescore::passes(&request.rescore, builder)?))
            }
        };
        let mut named = Vec::new();
        for clause in request.query.iter().chain(&request.post_filter) {
            for (name, clause) in crate::named::clauses(clause) {
                named.retain(|(known, _)| *known != name);
                named.push((name, builder.build(&clause)?));
            }
        }
        named.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(Self {
            ctx: ctx.clone(),
            index: index.to_string(),
            with_id: request.stored_fields != Some(StoredFields::None),
            with_source: request.returns_source(),
            filter: request.source_filter.clone(),
            fields: FieldPlan::resolve(&request.fields, ctx)?,
            columns,
            version: request.version && has_versions,
            seq_no: request.seq_no_primary_term && has_versions,
            explain,
            named,
            named_scores: request.named_scores,
            highlighter: match &request.highlight {
                Some(spec) => Some(Highlighter::new(builder, spec, request.query.as_ref())?),
                None => None,
            },
        })
    }

    pub fn load(&self, split: &SplitStats, candidate: &Candidate, opened: &mut Opened) -> Result<Hit> {
        let mapper = self.ctx.builder.mapper();
        let address = candidate.doc;
        let segment = split.searcher().segment_reader(address.segment_ord);
        let doc = address.doc_id;
        let stored: TantivyDocument = split.searcher().doc(address).map_err(read_error)?;
        let text = |field| stored.get_first(field).and_then(|v| v.as_str()).map(str::to_owned);
        let mut hit = Hit {
            index: self.index.clone(),
            id: text(mapper.id_field()).unwrap_or_default(),
            hide_id: !self.with_id,
            score: candidate.score,
            ..Hit::default()
        };
        if let Some(raw) = text(mapper.source_field()) {
            self.from_source(raw, &mut hit)?;
        }
        if mapper.system_fields().is_some() && self.with_id {
            let system = split.system_columns()?;
            let at = address.segment_ord as usize;
            if let Some(Some(ignored)) = system.ignored.get(at) {
                hit.ignored = ignored.texts(doc)?;
            }
            if let Some(Some(routing)) = system.routing.get(at) {
                hit.routing = routing.texts(doc)?.pop();
            }
        }
        let mut number = |name: &str| Ok::<_, Error>(opened.get(segment, name, Held::Long)?.long(doc));
        if self.version {
            hit.version = number("_version")?;
        }
        if self.seq_no {
            hit.seq_no = number("_seq_no")?;
            hit.primary_term = number("_primary_term")?;
        }
        for name in &self.fields.system {
            let values: Vec<Value> = match name.as_str() {
                "_id" => vec![hit.id.clone().into()],
                "_index" => vec![self.index.clone().into()],
                "_ignored" => hit.ignored.iter().cloned().map(Value::from).collect(),
                "_routing" => hit.routing.iter().cloned().map(Value::from).collect(),
                name => match mapper.system_fields() {
                    Some(_) => opened.get(segment, name, Held::Long)?.long(doc).map(Value::from),
                    None => None,
                }
                .into_iter()
                .collect(),
            };
            if !values.is_empty() {
                hit.fields.insert(name.clone(), values.into());
            }
        }
        for column in &self.columns {
            let values = opened.show(segment, column, doc)?;
            if !values.is_empty() {
                hit.fields.insert(column.name.clone(), values.into());
            }
        }
        let scoring = EnableScoring::enabled_from_statistics_provider(split, split.searcher());
        if !self.named.is_empty() {
            let mut matched = Map::new();
            for (name, query) in &self.named {
                let weight = query.weight(scoring).map_err(err)?;
                let mut scorer = weight.scorer(segment, 1.0).map_err(err)?;
                if scorer.doc() == doc || (scorer.doc() < doc && scorer.seek(doc) == doc) {
                    matched.insert(name.clone(), single(scorer.score()));
                }
            }
            if !matched.is_empty() {
                hit.matched_queries = Some(match self.named_scores {
                    true => Value::Object(matched),
                    false => matched.into_iter().map(|(name, _)| Value::from(name)).collect(),
                });
            }
        }
        if let Some((query, passes)) = &self.explain {
            let weight = query.weight(scoring).map_err(err)?;
            let first = explained(&weight.explain(segment, doc).map_err(err)?)?;
            hit.explanation = Some(rescore::explain(passes, first, split, segment, doc)?);
        }
        Ok(hit)
    }

    /// Fills in everything that comes from the source.
    fn from_source(&self, raw: String, hit: &mut Hit) -> Result<()> {
        let whole = self.with_source && self.filter.is_none();
        if self.highlighter.is_none() && !self.fields.reads_source() && (whole || !self.with_source) {
            if whole {
                hit.source = Some(RawValue::from_string(raw).map_err(Error::internal)?);
            }
            return Ok(());
        }
        let document = Document::new(&raw);
        if let Some(highlighter) = &self.highlighter {
            hit.highlight = highlighter.highlight(&self.ctx.builder, &document)?;
        }
        if self.fields.reads_source() {
            (hit.fields, hit.ignored_values) = self.fields.read(&document, &self.ctx);
        }
        if let (true, Some(filter)) = (self.with_source, &self.filter) {
            hit.source = Some(filter.pick(&document.fields)?);
        }
        drop(document);
        if whole {
            hit.source = Some(RawValue::from_string(raw).map_err(Error::internal)?);
        }
        Ok(())
    }
}

/// How a score came about, in Elasticsearch's shape.
pub(crate) fn explained(explanation: &Explanation) -> Result<Value> {
    fn shape(node: &Value) -> Value {
        let mut description = node["description"].as_str().unwrap_or_default().to_string();
        for context in node["context"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            description.push_str(&format!(" [{context}]"));
        }
        let details: Vec<Value> = node["details"].as_array().into_iter().flatten().map(shape).collect();
        json!({ "value": node["value"], "description": description, "details": details })
    }
    // Its parts cannot be reached but by writing it.
    let text = serde_json::to_string(explanation).map_err(Error::internal)?;
    Ok(shape(&serde_json::from_str(&text).map_err(Error::internal)?))
}
