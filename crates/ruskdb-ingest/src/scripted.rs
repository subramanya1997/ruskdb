//! Scripts that change documents, and say themselves what becomes of them.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use ruskdb_common::{Error, Problem, Result, StoredScripts, java_text};
use ruskdb_metastore::now_ms;
use ruskdb_script::{Asked, Context, Env, Script, ScriptError};
use serde_json::{Value, json};

/// Longest that the scripts of one request may take together. Whoever else
/// writes to the index waits for them meanwhile.
const MAX_TIME: Duration = Duration::from_secs(30);

/// The script of an update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scripted {
    pub script: Asked,
    /// The scripts of the cluster, for one that is asked for by name.
    pub stored: Arc<StoredScripts>,
    /// Run it also on the document that is inserted if there is none, which
    /// is else written as it is.
    pub on_insert: bool,
}

/// What a script is told about its document.
pub(crate) struct Subject<'a> {
    pub index: &'a str,
    pub id: &'a str,
    pub source: &'a str,
    /// The version and the routing value it has. `None` if there is no such
    /// document yet.
    pub known: Option<(u64, Option<&'a str>)>,
    /// Whether to tell what is left of a document that goes.
    pub returned: bool,
}

/// What a script wants done.
pub(crate) enum Verdict {
    /// Write this.
    Write(String),
    /// What it has made of the document before, if that is wanted.
    Delete(Option<String>),
    Nothing,
}

impl Subject<'_> {
    /// `ctx`, as JSON. Its order is that of Elasticsearch.
    fn ctx(&self) -> String {
        let quoted = |text: Option<&str>| json!(text);
        let (index, id) = (quoted(Some(self.index)), quoted(Some(self.id)));
        let (source, now) = (self.source, now_ms());
        match self.known {
            Some((version, routing)) => format!(
                r#"{{"_source":{source},"_routing":{},"op":"index","_index":{index},"_type":"_doc","_id":{id},"_now":{now},"_version":{version}}}"#,
                quoted(routing)
            ),
            None => {
                format!(r#"{{"_source":{source},"op":"create","_index":{index},"_id":{id},"_now":{now}}}"#)
            }
        }
    }
}

fn failed(why: Problem) -> Error {
    Problem::bad("illegal_argument_exception", "failed to execute script").because(why).into()
}

/// The error of a document that cannot be written down as JSON. The script
/// itself did fine, so only the reason counts.
fn unwritable(error: Box<ScriptError>) -> Error {
    let kind = match error.cause.kind.as_str() {
        "class_cast_exception" => "class_cast_exception",
        "circuit_breaking_exception" => "circuit_breaking_exception",
        _ => "illegal_argument_exception",
    };
    Problem::bad(kind, error.cause.reason.unwrap_or_default()).into()
}

impl Scripted {
    pub(crate) fn run(&self, subject: &Subject<'_>) -> Result<Verdict> {
        let script = self.script.compile(&self.stored, Context::Update).map_err(failed)?;
        let mut env = script.env(&self.script.params);
        env.set_ctx(&subject.ctx()).map_err(|why| failed(why.into()))?;
        env.run().map_err(|why| failed(why.into()))?;
        let operation = env.ctx_member("op").map_err(unwritable)?;
        Ok(match (operation.as_deref(), subject.known) {
            (Some(r#""index""#), Some(_)) | (Some(r#""create""#), None) => {
                Verdict::Write(env.ctx_member("_source").map_err(unwritable)?.unwrap_or_default())
            }
            (Some(r#""delete""#), Some(_)) => Verdict::Delete(match subject.returned {
                true => env.ctx_member("_source").map_err(unwritable)?,
                false => None,
            }),
            // Whatever else it says, as in Elasticsearch.
            _ => Verdict::Nothing,
        })
    }
}

/// For which operation a script rewrites documents it did not choose itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rewrites {
    /// `_update_by_query`: each stays where it is.
    InPlace,
    /// `_reindex`: the script may also say where the copy goes.
    Copies,
}

/// A document that is to be rewritten.
#[derive(Debug, Clone, Copy)]
pub struct Found<'a> {
    pub index: &'a str,
    pub id: &'a str,
    pub source: &'a str,
    /// Below zero if the version is of no concern.
    pub version: i64,
    pub routing: Option<&'a str>,
}

/// Where a document belongs, as `ctx` says after the script. This is where
/// it was found, but for what the script of a copy has changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub index: String,
    pub id: Option<String>,
    pub routing: Option<String>,
    pub version: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rewritten {
    Nothing,
    Delete(Place),
    /// With its new source.
    Write(Place, String),
}

/// A script that is run on one document after the other.
pub struct Rewriter {
    script: Script,
    params: Value,
    cancel: Option<Arc<AtomicBool>>,
}

impl Rewriter {
    pub fn new(asked: &Asked, stored: &StoredScripts, rewrites: Rewrites) -> Result<Self> {
        let context = match rewrites {
            Rewrites::InPlace => Context::UpdateByQuery,
            Rewrites::Copies => Context::Reindex,
        };
        Ok(Self { script: asked.compile(stored, context)?, params: asked.params.clone(), cancel: None })
    }

    /// Makes a run fail soon after the flag is set.
    pub fn cancelled_by(mut self, flag: Arc<AtomicBool>) -> Self {
        self.cancel = Some(flag);
        self
    }

    /// Takes as long as the script does, so it is nothing for an async
    /// thread.
    pub fn run(&self, found: &Found<'_>) -> Result<Rewritten> {
        let mut env = self.script.env(&self.params);
        if let Some(flag) = &self.cancel {
            env = env.cancelled_by(flag.clone());
        }
        let Found { index, id, source, version, routing } = *found;
        let (index, id, routing, now) = (json!(index), json!(id), json!(routing), now_ms());
        env.set_ctx(&format!(
            r#"{{"_source":{source},"_routing":{routing},"op":"index","_index":{index},"_id":{id},"_now":{now},"_version":{version}}}"#
        ))?;
        env.run()?;
        Ok(match text(member(&mut env, "op")?).as_deref() {
            Some("index") => {
                let source = env.ctx_member("_source").map_err(unwritable)?.unwrap_or_default();
                Rewritten::Write(place(&mut env)?, source)
            }
            Some("delete") => Rewritten::Delete(place(&mut env)?),
            _ => Rewritten::Nothing,
        })
    }
}

/// A member of `ctx`, or null.
fn member(env: &mut Env, name: &str) -> Result<Value> {
    let written = env.ctx_member(name).map_err(unwritable)?;
    written.map_or(Ok(Value::Null), |json| serde_json::from_str(&json).map_err(Error::internal))
}

fn text(value: Value) -> Option<String> {
    (!value.is_null()).then(|| java_text(&value))
}

fn place(env: &mut Env) -> Result<Place> {
    Ok(Place {
        index: text(member(env, "_index")?).unwrap_or_default(),
        id: text(member(env, "_id")?),
        routing: text(member(env, "_routing")?),
        version: member(env, "_version")?.as_i64(),
    })
}

/// How long the scripts of each caller have taken, in microseconds, by the
/// number of the caller.
pub(crate) struct ScriptTime(HashMap<usize, AtomicU64>);

impl ScriptTime {
    pub fn new(waiters: impl Iterator<Item = usize>) -> Self {
        Self(waiters.map(|waiter| (waiter, AtomicU64::new(0))).collect())
    }

    /// Does something that takes from the time of a caller, if there is any
    /// left.
    pub fn charge<T>(&self, waiter: usize, run: impl FnOnce() -> Result<T>) -> Result<T> {
        let spent = &self.0[&waiter];
        if Duration::from_micros(spent.load(Ordering::Relaxed)) > MAX_TIME {
            return Err(Error::invalid(format!(
                "not updated: the scripts of this request have taken more than {} seconds; send fewer updates at \
                 once",
                MAX_TIME.as_secs()
            )));
        }
        let started = Instant::now();
        let done = run();
        spent.fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
        done
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rewrite(script: &str, rewrites: Rewrites) -> Result<Rewritten> {
        let asked = Asked::read(&json!({ "source": script })).unwrap();
        let found = Found { index: "a", id: "1", source: r#"{"z":1,"b":2}"#, version: 3, routing: None };
        Rewriter::new(&asked, &StoredScripts::default(), rewrites)?.run(&found)
    }

    fn place(index: &str, id: Option<&str>, routing: Option<&str>, version: Option<i64>) -> Place {
        Place { index: index.into(), id: id.map(Into::into), routing: routing.map(Into::into), version }
    }

    #[test]
    fn documents_are_rewritten_where_they_are() {
        let here = place("a", Some("1"), None, Some(3));
        let written = rewrite("ctx._source.b += ctx._version", Rewrites::InPlace).unwrap();
        assert_eq!(written, Rewritten::Write(here.clone(), r#"{"z":1,"b":5}"#.into()));
        assert_eq!(rewrite("ctx.op = 'delete'", Rewrites::InPlace).unwrap(), Rewritten::Delete(here));
        assert_eq!(rewrite("ctx.op = 'noop'", Rewrites::InPlace).unwrap(), Rewritten::Nothing);
        let moved = rewrite("ctx._id = '2'", Rewrites::InPlace).unwrap_err();
        assert!(format!("{moved:?}").contains("_id cannot be updated"), "{moved:?}");
    }

    #[test]
    fn copies_go_where_the_script_says() {
        let script = "ctx._index = 'b'; ctx._id = 7; ctx._routing = 'r'; ctx._version = null";
        let Rewritten::Write(there, _) = rewrite(script, Rewrites::Copies).unwrap() else { panic!() };
        assert_eq!(there, place("b", Some("7"), Some("r"), None));
        let Rewritten::Delete(there) =
            rewrite("ctx._id = null; ctx.op = 'delete'", Rewrites::Copies).unwrap()
        else {
            panic!()
        };
        assert_eq!(there, place("a", None, None, Some(3)));
        assert!(rewrite("ctx._index = null", Rewrites::Copies).is_err());
    }

    #[test]
    fn a_cancelled_script_ends() {
        let asked = Asked::read(&json!({ "source": "long n = 0; while (true) { n++ }" })).unwrap();
        let rewriter = Rewriter::new(&asked, &StoredScripts::default(), Rewrites::InPlace).unwrap();
        let rewriter = rewriter.cancelled_by(Arc::new(AtomicBool::new(true)));
        let found = Found { index: "a", id: "1", source: "{}", version: 1, routing: None };
        let error = rewriter.run(&found).unwrap_err();
        assert!(format!("{error:?}").contains("cancel"), "{error:?}");
    }
}
