//! Trying a script out on a document that is in no index.

use std::path::Path;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use ruskdb_common::{Error, IndexMode, Problem, Result};
use ruskdb_dates::DateFormat;
use ruskdb_script::{Asked, Context, Values};
use ruskdb_split::{Built, ScratchDirectory, VectorSpool, ip_text, parse_ip};
use serde_json::{Map, Value, json};
use tantivy::indexer::NoMergePolicy;
use tantivy::query::EnableScoring;
use tantivy::{DocId, DocSet, Index, IndexWriter, ReloadPolicy, Searcher, TERMINATED, TantivyError};

use super::failures::Stop;
use super::{QueryContext, SearchService, join_err};
use crate::query::mishap::Mishap;
use crate::query::scripts::ScoreScript;
use crate::query::{Clauses, Occasion};
use crate::scripts::Ready;

/// A script, and what it is tried out on.
#[derive(Debug)]
pub struct Trial {
    pub script: Asked,
    pub context: Context,
    pub document: Value,
    /// What finds the document and gives it the score a script may ask for.
    pub query: Option<Value>,
}

/// All a script may take, and the document before it.
const LONGEST: Duration = Duration::from_secs(10);
/// The least that a writer works with.
const WRITER_MEMORY: usize = 15 << 20;
/// The only document there is.
const DOC: DocId = 0;

impl SearchService {
    /// What a script makes of a document that this index would have. Large
    /// ones leave files in `scratch` meanwhile.
    pub async fn try_script(&self, index: &str, trial: Trial, scratch: &Path) -> Result<Value> {
        let manifest = self.inner.metastore.manifest(index, self.inner.config.manifest_staleness).await?;
        let ctx = self.context(&manifest).await?;
        let scratch = scratch.to_path_buf();
        let _turn = self.inner.slow_builds.acquire().await.map_err(Error::internal)?;
        tokio::task::spawn_blocking(move || trial.run(&ctx, &scratch)).await.map_err(join_err)?
    }
}

impl Trial {
    fn run(self, ctx: &QueryContext, scratch: &Path) -> Result<Value> {
        let mishap = Mishap::with_deadline(Some(Instant::now() + LONGEST));
        let occasion = Occasion { mishap: mishap.clone(), nearest: Clauses::Unasked, ..Occasion::now() };
        let script = Ready::to_try(self.script, self.context, ctx.builder.fields(), &occasion)?;
        std::fs::create_dir_all(scratch).map_err(Error::internal)?;
        let folder =
            tempfile::Builder::new().prefix("trial-").tempdir_in(scratch).map_err(Error::internal)?;
        let searcher = only(&self.document, ctx, ScratchDirectory::open(folder.path())?)?;
        occasion.splits.add(&searcher);
        let result = match self.context {
            Context::Filter => {
                script.on(searcher.segment_reader(0)).on(DOC, |env| env.run_bool()).map(Value::from)
            }
            Context::Score => {
                let script = ScoreScript::of(script, &occasion.together);
                Some(number(score(&script, self.query.as_ref(), &searcher, ctx, &occasion)?))
            }
            Context::CompositeField => {
                let mut made: Map<String, Value> = Map::new();
                let add = |name: &str, value| {
                    let name = format!("{}.{name}", self.context.name());
                    if let Value::Array(values) = made.entry(name).or_insert_with(|| json!([])) {
                        values.push(value);
                    }
                };
                let ran = script.on(searcher.segment_reader(0)).on(DOC, |env| env.run_composite(add));
                ran.map(|()| made.into())
            }
            context => {
                let mut emitted = Values::default();
                let ran = script.on(searcher.segment_reader(0)).on(DOC, |env| env.run_field(&mut emitted));
                ran.map(|()| shown(context, &emitted))
            }
        };
        mishap.check()?;
        result.ok_or_else(|| {
            Problem::bad("timeout_exception", format!("the script ran for more than {LONGEST:?}")).into()
        })
    }
}

/// An index with nothing but this document.
fn only(document: &Value, ctx: &QueryContext, files: ScratchDirectory) -> Result<Searcher> {
    let mapper = ctx.builder.mapper();
    // Measurements get their ids from what they are.
    let id = if mapper.mode() == IndexMode::TimeSeries { "" } else { "_id" };
    let Built { mut doc, vectors, .. } = mapper.build(id, &document.to_string(), document)?;
    mapper.set_place(&mut doc, 0);
    let mut spool = VectorSpool::new(files.clone());
    spool.add(0, vectors)?;
    let write = || -> tantivy::Result<Index> {
        let builder = Index::builder().schema(mapper.schema().clone()).settings(mapper.index_settings());
        let mut index = builder.open_or_create(files)?;
        index.set_tokenizers(mapper.tokenizers().clone());
        let mut writer: IndexWriter = index.writer_with_num_threads(1, WRITER_MEMORY)?;
        writer.set_merge_policy(Box::new(NoMergePolicy));
        writer.add_document(doc)?;
        writer.commit()?;
        Ok(index)
    };
    let index = write().map_err(failed)?;
    spool.close()?.give(&index, mapper.given_vectors())?;
    let reader = index.reader_builder().reload_policy(ReloadPolicy::Manual).try_into().map_err(failed)?;
    Ok(reader.searcher())
}

fn failed(error: TantivyError) -> Error {
    Error::Index(error.to_string())
}

/// The score of the document, whose own is zero if no query gives it one.
fn score(
    script: &ScoreScript,
    query: Option<&Value>,
    searcher: &Searcher,
    ctx: &QueryContext,
    occasion: &Occasion,
) -> Result<f64> {
    let segment = searcher.segment_reader(0);
    let Some(query) = query else { return Ok(script.on(segment).map_err(failed)?.score(DOC, 0.0)) };
    let built = ctx.builder.build_on(query, occasion).map_err(|error| match Stop::of_query(error) {
        Stop::Request(error) => error,
        Stop::Index(problem) => problem.into(),
    })?;
    // There is only the document itself here.
    if !built.nested.is_empty() {
        return Err(Error::invalid("[nested] queries are not supported yet where a script is tried out"));
    }
    let scoring = EnableScoring::enabled_from_searcher(searcher);
    let script = script.about(&*built.query, scoring).map_err(failed)?;
    let mut scorer =
        built.query.weight(scoring).and_then(|weight| weight.scorer(segment, 1.0)).map_err(failed)?;
    if scorer.doc() == TERMINATED {
        occasion.mishap.check()?;
        return Err(Error::invalid("The provided query did not match the sample document"));
    }
    let score = scorer.score();
    Ok(script.on(segment).map_err(failed)?.score(DOC, score))
}

/// JSON has no word for some of them.
fn number(number: f64) -> Value {
    match number {
        number if number.is_nan() => "NaN".into(),
        f64::INFINITY => "Infinity".into(),
        f64::NEG_INFINITY => "-Infinity".into(),
        number => number.into(),
    }
}

/// What the script of a runtime field has given out, in its order.
fn shown(context: Context, emitted: &Values) -> Value {
    static DATES: LazyLock<DateFormat> = LazyLock::new(|| {
        DateFormat::parse_pattern("strict_date_optional_time||epoch_millis")
            .expect("this is the usual format")
    });
    let date =
        |millis: &i64| DATES.format(i128::from(*millis) * 1_000_000, None).map_or(Value::Null, Value::from);
    match context {
        Context::BooleanField => emitted.longs().iter().map(|flag| *flag != 0).collect(),
        Context::LongField => emitted.longs().to_vec().into(),
        Context::DateField => emitted.longs().iter().map(date).collect(),
        Context::DoubleField => emitted.doubles().iter().copied().map(number).collect(),
        Context::GeoPointField => {
            let point = |(lat, lon): &(f64, f64)| json!({ "type": "Point", "coordinates": [lon, lat] });
            emitted.points().iter().map(point).collect()
        }
        Context::IpField => emitted.strings().filter_map(|ip| parse_ip(&ip)).map(ip_text).collect(),
        _ => emitted.strings().map(Value::from).collect(),
    }
}
