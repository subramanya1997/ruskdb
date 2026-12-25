//! Scripts the way requests ask for them: written out, or by the name they
//! are stored under.

use std::fmt;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use moka::sync::Cache;
use ruskdb_common::{Problem, ScriptSource, StoredScripts};
use serde_json::Value as Json;

use crate::context::Context;
use crate::env::{Lang, MAX_SOURCE, Script, compile};
use crate::error::ScriptError;
use crate::json::from_json;
use crate::map::MapKind;
use crate::mustache::{Escape, Template};

/// The language of templates.
pub const TEMPLATES: &str = "mustache";
/// The only option a script can have. It is about templates.
pub const CONTENT_TYPE: &str = "content_type";
/// Its value for a template that is written as JSON rather than as text.
pub const JSON_CONTENT: &str = "application/json;charset=utf-8";

/// Contexts that templates are for. No other script can be run in them.
pub const FOR_TEMPLATES: [&str; 2] = ["template", "ingest_template"];

/// A script as a request asks for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asked {
    pub script: Which,
    /// An object, or null if there are none.
    pub params: Json,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Which {
    Inline(ScriptSource),
    Stored(String),
}

/// What a JSON value starts with, by the name Elasticsearch has for it.
fn token(value: &Json) -> &'static str {
    match value {
        Json::Null => "VALUE_NULL",
        Json::Bool(_) => "VALUE_BOOLEAN",
        Json::Number(_) => "VALUE_NUMBER",
        Json::String(_) => "VALUE_STRING",
        Json::Array(_) => "START_ARRAY",
        Json::Object(_) => "START_OBJECT",
    }
}

fn malformed(reason: String) -> Problem {
    Problem::bad("x_content_parse_exception", reason)
}

fn illegal(reason: impl Into<String>) -> Problem {
    Problem::bad("illegal_argument_exception", reason)
}

fn wrong_type(parser: &str, field: &str, value: &Json) -> Problem {
    malformed(format!("[{parser}] {field} doesn't support values of type: {}", token(value)))
}

/// `{a=b, c=d}`, as Java shows a map.
fn shown<'a>(options: impl IntoIterator<Item = (&'a String, &'a String)>) -> String {
    let options: Vec<String> = options.into_iter().map(|(name, value)| format!("{name}={value}")).collect();
    format!("{{{}}}", options.join(", "))
}

impl Asked {
    /// Reads the `field` of the thing `parser` reads.
    pub fn read_field(parser: &str, field: &str, value: &Json) -> Result<Asked, Problem> {
        if !matches!(value, Json::String(_) | Json::Object(_)) {
            return Err(wrong_type(parser, field, value));
        }
        Self::read(value)
            .map_err(|why| malformed(format!("[{parser}] failed to parse field [{field}]")).because(why))
    }

    /// Reads the source of a script, or an object that says more about it.
    pub fn read(value: &Json) -> Result<Asked, Problem> {
        let members = match value {
            Json::String(source) => {
                let script = ScriptSource { source: source.clone(), ..painless() };
                return Ok(Asked { script: Which::Inline(script), params: Json::Null });
            }
            Json::Object(members) => members,
            other => return Err(wrong_type("script", "source", other)),
        };
        let mut params = Json::Null;
        let (mut source, mut id, mut lang, mut options) = (None, None, None, Vec::new());
        for (name, value) in members {
            match (name.as_str(), value) {
                ("source" | "inline", Json::String(text)) => source = Some(text.clone()),
                ("source" | "inline", Json::Object(_)) => {
                    source = Some(value.to_string());
                    options.push((CONTENT_TYPE.to_string(), JSON_CONTENT.to_string()));
                }
                ("id" | "stored", Json::String(text)) => id = Some(text.clone()),
                ("lang", Json::String(text)) => lang = Some(text.clone()),
                ("params", Json::Object(_)) => params = value.clone(),
                ("options", Json::Object(given)) => {
                    for (name, value) in given {
                        let Json::String(value) = value else {
                            return Err(wrong_type("script", "options", value));
                        };
                        options.push((name.clone(), value.clone()));
                    }
                }
                ("source" | "inline" | "id" | "stored" | "lang" | "params" | "options", _) => {
                    return Err(wrong_type("script", name, value));
                }
                _ => return Err(malformed(format!("[script] unknown field [{name}]"))),
            }
        }
        let script = match (source, id) {
            (Some(_), Some(_)) => {
                let why = illegal("must only use one of [source, id] when specifying a script");
                return Err(malformed("[script] failed to parse field [id]".into()).because(why));
            }
            (None, None) => {
                let reason = "must specify either [source] for an inline script or [id] for a stored script";
                return Err(illegal(reason));
            }
            (None, Some(_)) if lang.is_some() => {
                return Err(illegal("illegally specified <lang> for a stored script"));
            }
            (None, Some(_)) if !options.is_empty() => {
                return Err(illegal("field [options] cannot be specified using a stored script"));
            }
            (None, Some(id)) => Which::Stored(id),
            (Some(source), None) => {
                let options = options.into_iter().collect();
                let script = ScriptSource { lang: lang.unwrap_or(painless().lang), source, options };
                check_options(&script)?;
                Which::Inline(script)
            }
        };
        Ok(Asked { script, params })
    }

    /// Whether compiling it takes the scripts of the cluster.
    pub fn is_stored(&self) -> bool {
        matches!(self.script, Which::Stored(_))
    }

    /// Compiles the script, unless that has been done lately. That may take a
    /// moment, so not on a thread that others wait for.
    pub fn compile(&self, stored: &StoredScripts, context: Context) -> Result<Script, Problem> {
        let (kind, shown_as, script) = match &self.script {
            Which::Inline(script) => ("inline", &script.source, script),
            Which::Stored(id) => ("stored", id, stored.find(id)?),
        };
        let ScriptSource { lang, source, options } = script;
        let failed = |why: String| {
            let reason = format!("Failed to compile {kind} script [{shown_as}] using lang [{lang}]");
            Problem::bad("general_script_exception", reason).because(illegal(why))
        };
        let engine = Lang::named(lang);
        if engine.is_none() && lang != TEMPLATES {
            return Err(illegal(format!("script_lang not supported [{lang}]")));
        }
        if source.len() > MAX_SOURCE {
            return Err(illegal(format!(
                "exceeded max allowed {kind} script size in bytes [{MAX_SOURCE}] with size [{}] for script \
                 [{shown_as}]",
                source.len()
            )));
        }
        match engine.ok_or_else(|| unfit(lang, context.name())) {
            Err(why) => Err(failed(why)),
            Ok(Lang::Expression) if !crate::expression::runs_in(context) => {
                Err(failed(unfit(lang, context.name())))
            }
            Ok(Lang::Painless) if !options.is_empty() => {
                Err(failed(format!("Unrecognized compile-time parameter(s): {}", shown(options))))
            }
            Ok(engine) => compile_once(source, engine, context).map_err(Problem::from),
        }
    }
}

/// As Elasticsearch names a script where it explains what it has done.
impl fmt::Display for Asked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let params = match &self.params {
            Json::Null => "{}".to_string(),
            params => from_json(params, MapKind::Hash).to_text().unwrap_or_default(),
        };
        match &self.script {
            Which::Inline(ScriptSource { lang, source, options }) => {
                let options = shown(options);
                write!(f, "Script{{type=inline, lang='{lang}', idOrCode='{source}', options={options}")?;
            }
            Which::Stored(id) => {
                write!(f, "Script{{type=stored, lang='null', idOrCode='{id}', options=null")?;
            }
        }
        write!(f, ", params={params}}}")
    }
}

fn painless() -> ScriptSource {
    ScriptSource { lang: Lang::Painless.name().into(), ..ScriptSource::default() }
}

/// Says that a language is not for a context.
fn unfit(lang: &str, context: &str) -> String {
    let what = if lang == TEMPLATES { "context" } else { "script context" };
    format!("{lang} engine does not know how to handle {what} [{context}]")
}

/// Fails if a script has options that no script has.
pub fn check_options(script: &ScriptSource) -> Result<(), Problem> {
    match script.options.keys().all(|name| name == CONTENT_TYPE) {
        true => Ok(()),
        false => {
            let others = script.options.iter().filter(|(name, _)| *name != CONTENT_TYPE);
            Err(illegal(format!("illegal compiler options [{}] specified", shown(others))))
        }
    }
}

/// Fails if this script, about to be stored under a name, cannot be meant for
/// the context: because there is none of that name, or for what it says.
pub fn check_stored(id: &str, script: &ScriptSource, context: &str) -> Result<(), Problem> {
    let failed =
        |why: String| illegal(format!("failed to parse/compile stored script [{id}]")).because(illegal(why));
    let ScriptSource { lang, source, .. } = script;
    let for_templates = FOR_TEMPLATES.contains(&context);
    let known = Context::named(context);
    if !for_templates && known.is_none() {
        return Err(failed(format!("Unknown context [{context}]")));
    }
    // Runtime fields have to go on working whatever becomes of a script.
    if context.ends_with("_field") {
        return Err(failed(format!("cannot store a script for context [{context}]")));
    }
    match (Lang::named(lang), known) {
        (None, _) if lang == TEMPLATES && for_templates => {
            Ok(Template::compile(source, Escape::Json).map(drop)?)
        }
        (Some(Lang::Expression), Some(known)) if !crate::expression::runs_in(known) => {
            Err(failed(unfit(lang, context)))
        }
        (Some(engine), Some(known)) => Ok(compile_once(source, engine, known).map(drop)?),
        _ => Err(failed(unfit(lang, context))),
    }
}

/// Room for scripts that have been compiled, counted roughly.
const KEPT_BYTES: u64 = 128 << 20;
/// What a character of source takes once it is compiled, and a script of
/// hardly any.
const BYTES_PER_CHARACTER: usize = 64;
const BYTES_PER_SCRIPT: usize = 2048;

type Compiled = Result<Script, Box<ScriptError>>;

static COMPILATIONS: AtomicU64 = AtomicU64::new(0);
static EVICTIONS: AtomicU64 = AtomicU64::new(0);

/// How many scripts this process has compiled, and how many of them it has
/// forgotten for want of room.
pub fn compilations() -> (u64, u64) {
    // What is forgotten is noted now and then.
    COMPILED.run_pending_tasks();
    (COMPILATIONS.load(Relaxed), EVICTIONS.load(Relaxed))
}

/// What compiling comes to depends on nothing else, so everybody in the
/// process can share it.
static COMPILED: LazyLock<Cache<(Lang, Context, String), Compiled>> = LazyLock::new(|| {
    let weigh = |(_, _, source): &(Lang, Context, String), _: &Compiled| {
        u32::try_from(source.len() * BYTES_PER_CHARACTER + BYTES_PER_SCRIPT).unwrap_or(u32::MAX)
    };
    let forget = |_, _, _| {
        EVICTIONS.fetch_add(1, Relaxed);
    };
    Cache::builder().max_capacity(KEPT_BYTES).weigher(weigh).eviction_listener(forget).build()
});

/// Like [`compile`], but remembers scripts and what was wrong with them.
pub fn compile_once(source: &str, lang: Lang, context: Context) -> Compiled {
    COMPILED.get_with((lang, context, source.to_string()), || {
        COMPILATIONS.fetch_add(1, Relaxed);
        compile(source, lang, context)
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn refused(value: Json) -> String {
        let mut problem = Asked::read(&value).unwrap_err();
        while let Some(cause) = problem.cause {
            problem = *cause;
        }
        problem.reason
    }

    #[test]
    fn scripts_are_named_in_explanations() {
        let shown = |script: Json| Asked::read(&script).unwrap().to_string();
        let params = serde_json::json!({ "a": { "b": [1, 2.5] }, "s": "x, y", "n": null, "t": true });
        assert_eq!(
            shown(serde_json::json!({ "source": "1", "params": params })),
            "Script{type=inline, lang='painless', idOrCode='1', options={}, params={a={b=[1, 2.5]}, s=x, y, \
             t=true, n=null}}"
        );
        assert_eq!(
            shown(serde_json::json!({ "id": "x" })),
            "Script{type=stored, lang='null', idOrCode='x', options=null, params={}}"
        );
    }

    #[test]
    fn requests_are_read() {
        let asked = Asked::read(&json!("1 + 1")).unwrap();
        assert_eq!(asked, Asked::read(&json!({ "source": "1 + 1", "lang": "painless" })).unwrap());
        assert!(!asked.is_stored());
        let asked = Asked::read(&json!({ "id": "sum", "params": { "a": 1 } })).unwrap();
        assert_eq!((asked.is_stored(), &asked.params["a"]), (true, &json!(1)));
        for (value, why) in [
            (json!({}), "must specify either [source] for an inline script or [id] for a stored script"),
            (json!({ "source": 5 }), "[script] source doesn't support values of type: VALUE_NUMBER"),
            (
                json!({ "source": "1", "id": "a" }),
                "must only use one of [source, id] when specifying a script",
            ),
            (json!({ "source": "1", "file": "a" }), "[script] unknown field [file]"),
            (
                json!({ "source": "1", "params": null }),
                "[script] params doesn't support values of type: VALUE_NULL",
            ),
            (json!({ "source": "1", "options": { "a": "b" } }), "illegal compiler options [{a=b}] specified"),
            (json!({ "id": "a", "lang": "painless" }), "illegally specified <lang> for a stored script"),
        ] {
            assert_eq!(refused(value), why);
        }
        let why = Asked::read_field("UpdateRequest", "script", &json!([1])).unwrap_err();
        assert_eq!(why.reason, "[UpdateRequest] script doesn't support values of type: START_ARRAY");
    }

    #[test]
    fn stored_scripts_are_found() {
        let script = |lang: &str, source: &str| ScriptSource {
            lang: lang.into(),
            source: source.into(),
            ..Default::default()
        };
        let mut stored = StoredScripts::default();
        stored.scripts.insert("half".into(), script("painless", "params.n / 2"));
        stored.scripts.insert("page".into(), script("mustache", "{{n}}"));
        let compile = |value: Json, context| Asked::read(&value).unwrap().compile(&stored, context);
        let half = compile(json!({ "id": "half" }), Context::PainlessTest).unwrap();
        assert_eq!(half.env(&json!({ "n": 6 })).run().unwrap(), json!(3));
        let missing = compile(json!({ "id": "third" }), Context::PainlessTest).unwrap_err();
        assert_eq!((missing.status, missing.kind), (404, "resource_not_found_exception"));
        let template = compile(json!({ "id": "page" }), Context::Update).unwrap_err();
        assert_eq!(template.reason, "Failed to compile stored script [page] using lang [mustache]");
        let unknown = compile(json!({ "source": "1", "lang": "awk" }), Context::Update).unwrap_err();
        assert_eq!(unknown.reason, "script_lang not supported [awk]");
        let long = " ".repeat(MAX_SOURCE + 1);
        let long = compile(json!({ "source": long }), Context::Update).unwrap_err();
        assert!(
            long.reason.starts_with("exceeded max allowed inline script size in bytes [65535] with size")
        );
    }

    #[test]
    fn scripts_are_checked_before_they_are_stored() {
        let check = |lang: &str, source: &str, context: &str| {
            let script = ScriptSource { lang: lang.into(), source: source.into(), ..Default::default() };
            check_stored("a", &script, context).map_err(|problem| match problem.cause {
                Some(cause) => cause.reason,
                None => problem.reason,
            })
        };
        assert_eq!(check("painless", "_score * 2", "score"), Ok(()));
        assert_eq!(check("mustache", "{{a}}", "template"), Ok(()));
        for (lang, source, context, why) in [
            ("painless", "1", "nothing", "Unknown context [nothing]"),
            ("painless", "1 +", "score", "compile error"),
            ("painless", "emit(1)", "long_field", "cannot store a script for context [long_field]"),
            (
                "expression",
                "1",
                "update",
                "expression engine does not know how to handle script context [update]",
            ),
            ("mustache", "1", "score", "mustache engine does not know how to handle context [score]"),
            ("mustache", "{{#a}}", "template", "Failed to close 'a' tag @[query-template:1]"),
        ] {
            assert_eq!(check(lang, source, context), Err(why.to_string()), "{source}");
        }
    }
}
