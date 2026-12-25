//! Pipelines as they are written down, made ready to run.

use std::sync::Arc;
use std::time::Instant;

use ruskdb_common::{Problem, StoredScripts};
use ruskdb_extract::{Expression, Flavour};
use ruskdb_script::{Asked, Context};

use crate::config::{Options, about, not_a, wrapped_illegal, wrong};
use crate::error::Result;
use crate::path::Access;
use crate::processors::{self, Processor};
use crate::run::MAX_TIME;
use crate::stats::{Counter, PipelineCounters, Stats, StepName};
use crate::value::{Map, Value};

/// Processors of one pipeline, with those that others hold.
const MOST_STEPS: usize = 10_000;
/// Bytes that the expressions of one pipeline may take when compiled.
pub const MOST_ROOM: usize = 256 << 20;

#[derive(Debug)]
pub struct Pipeline {
    pub id: String,
    pub access: Access,
    pub steps: Vec<Step>,
    pub on_failure: Vec<Step>,
    /// None if its runs are not counted.
    pub counters: Option<Arc<PipelineCounters>>,
    /// Bytes that compiled expressions take in it.
    pub room: usize,
}

/// A processor with everything around it.
#[derive(Debug)]
pub struct Step {
    pub kind: &'static str,
    pub tag: Option<String>,
    pub description: Option<String>,
    pub condition: Option<Condition>,
    pub ignore_failure: bool,
    pub on_failure: Vec<Step>,
    pub what: Box<dyn Processor>,
    /// None if its runs are not counted.
    pub counter: Option<Arc<Counter>>,
}

#[derive(Debug)]
pub struct Condition {
    pub script: Arc<Asked>,
    /// Its source, or the name it is stored under.
    pub text: String,
}

/// What processors can refer to when they are made.
pub struct Making<'a> {
    /// None if stored ones are not to be looked for.
    scripts: Option<&'a StoredScripts>,
    steps: usize,
    /// Bytes that compiled expressions take so far.
    room: usize,
    /// Compiling many large expressions takes long, also if all of them are
    /// refused in the end.
    until: Instant,
}

impl Pipeline {
    /// Reads a pipeline. The error is about the first processor that is
    /// wrong and has the others with it.
    pub fn new(id: &str, config: &Map, scripts: &StoredScripts) -> Result<Pipeline> {
        Self::read(id, config, Some(scripts))
    }

    /// Reads a pipeline that was fine once. Scripts that it calls by name may
    /// be gone since, which shows when it comes to them.
    pub fn again(id: &str, config: &Map) -> Result<Pipeline> {
        Self::read(id, config, None)
    }

    fn read(id: &str, config: &Map, scripts: Option<&StoredScripts>) -> Result<Pipeline> {
        let mut options = Options::new(config.clone());
        let access = match options.text_if_any("field_access_pattern")?.as_deref() {
            None | Some("classic") => Access::Classic,
            Some("flexible") => Access::Flexible,
            Some(other) => {
                let what = format!("doesn't support value of [{other}] for parameter [field_access_pattern]");
                return Err(Problem::bad("parse_exception", format!("pipeline [{id}] {what}")));
            }
        };
        options.text_if_any("description")?;
        options.int("version")?;
        options.map("_meta")?;
        options.flag("deprecated", false)?;
        let steps = options.list("processors")?.ok_or_else(|| wrong("processors", REQUIRED))?;
        let mut making = Making { scripts, steps: 0, room: 0, until: Instant::now() + MAX_TIME };
        let steps = making.steps(steps)?;
        let on_failure = options.list("on_failure")?;
        let has_handler = on_failure.is_some();
        let on_failure = making.steps(on_failure.unwrap_or_default())?;
        // The dates are the server's.
        for name in ["created_date", "created_date_millis", "modified_date", "modified_date_millis"] {
            options.take(name);
        }
        options.finish(format!("pipeline [{id}]"))?;
        if has_handler && on_failure.is_empty() {
            let reason = format!("pipeline [{id}] cannot have an empty on_failure option defined");
            return Err(Problem::bad("parse_exception", reason));
        }
        Ok(Pipeline { id: id.to_string(), access, steps, on_failure, counters: None, room: making.room })
    }

    /// Has the runs of this pipeline counted from now on. `born` tells it from
    /// others that had its name before.
    pub fn counted(mut self, born: u64, stats: &Stats) -> Pipeline {
        let name = |step: &Step| {
            let mut label = step.kind.to_string();
            for part in [&step.what.calls(), &step.tag].into_iter().flatten() {
                label = label + ":" + part;
            }
            StepName { kind: step.kind, label }
        };
        let counters = stats.counters(&self.id, born, self.steps.iter().map(name).collect());
        for (step, (_, counter)) in self.steps.iter_mut().zip(&counters.steps) {
            step.counter = Some(counter.clone());
        }
        self.counters = Some(counters);
        self
    }
}

const REQUIRED: &str = "required property is missing";

impl Making<'_> {
    /// Reads processors: objects with the kind as key.
    pub fn steps(&mut self, configs: Vec<Value>) -> Result<Vec<Step>> {
        let mut steps = Vec::new();
        let mut wrong = Vec::new();
        for config in configs {
            let Value::Map(config) = config else {
                return Err(crate::error::class_cast(config.class(), "java.util.Map"));
            };
            for (kind, config) in config {
                match self.step(&kind, config) {
                    Ok(step) => steps.push(step),
                    Err(why) => wrong.push(why),
                }
            }
        }
        let mut wrong = wrong.into_iter();
        let Some(first) = wrong.next() else { return Ok(steps) };
        let others: Vec<_> = wrong.map(|why| serde_json::to_value(why).unwrap_or_default()).collect();
        Err(if others.is_empty() { first } else { first.with("suppressed", others) })
    }

    /// Makes sure that the expressions do not take too much room.
    pub fn takes(&mut self, room: usize) -> Result<()> {
        self.room += room;
        if self.room > MOST_ROOM {
            let reason = "the expressions of this pipeline are too large when taken together";
            return Err(Problem::bad("parse_exception", reason));
        }
        if Instant::now() > self.until {
            let reason = format!("compiling this pipeline takes more than {} seconds", MAX_TIME.as_secs());
            return Err(Problem::bad("parse_exception", reason));
        }
        Ok(())
    }

    /// Compiles an expression of Java.
    pub fn expression(&mut self, source: &str) -> Result<Result<Expression, String>> {
        let compiled = Expression::new(source, Flavour::Java);
        self.takes(compiled.as_ref().map_or(0, Expression::room))?;
        Ok(compiled)
    }

    pub fn step(&mut self, kind: &str, config: Value) -> Result<Step> {
        self.steps += 1;
        if self.steps > MOST_STEPS {
            let reason = format!("a pipeline cannot have more than {MOST_STEPS} processors");
            return Err(Problem::bad("parse_exception", reason));
        }
        // Those after the one that was too much are not compiled either.
        self.takes(0)?;
        let mut options = match config {
            Value::Map(options) => Options::new(options),
            source @ Value::Str(_) if kind == "script" => {
                Options::new(Map::from_iter([("source".to_string(), source)]))
            }
            Value::Null => {
                let problem = Problem::bad("parse_exception", "processor config cannot be [null]");
                return Err(about(problem, kind, None));
            }
            other => {
                let reason = format!("property isn't a map, but of type [{}]", other.class());
                return Err(about(Problem::bad("parse_exception", reason), kind, None));
            }
        };
        let tag = options.text_if_any("tag")?;
        let described = |why| about(why, kind, tag.as_deref());
        let description = options.text_if_any("description")?;
        let ignore_failure = options.flag("ignore_failure", false)?;
        let on_failure = options.list("on_failure")?;
        let condition = match options.take("if") {
            None => None,
            Some(script @ (Value::Str(_) | Value::Map(_))) => {
                Some(self.condition(&script).map_err(described)?)
            }
            Some(other) => {
                let what = format!("property isn't a map or string, but of type [{}]", other.class());
                return Err(about(wrong("script", what), "conditional", None));
            }
        };
        let (kind, make) = processors::named(kind).map_err(described)?;
        let what = make(&mut options, self).map_err(described)?;
        options.finish(format!("processor [{kind}]")).map_err(described)?;
        let has_handler = on_failure.is_some();
        let on_failure = self.steps(on_failure.unwrap_or_default())?;
        if has_handler && on_failure.is_empty() {
            return Err(described(wrong("on_failure", "processors list cannot be empty")));
        }
        Ok(Step { kind, tag, description, condition, ignore_failure, on_failure, what, counter: None })
    }

    fn condition(&self, config: &Value) -> Result<Condition> {
        let script = self.script(config, Context::ProcessorConditional)?;
        let text = match (&script.script, config) {
            (ruskdb_script::Which::Inline(script), _) => script.source.clone(),
            (ruskdb_script::Which::Stored(id), _) => id.clone(),
        };
        Ok(Condition { script: Arc::new(script), text })
    }

    /// Reads a script and makes sure that it can be compiled. It is not kept
    /// compiled: a stored one may change, and those that are used often are
    /// remembered elsewhere.
    pub fn script(&self, config: &Value, context: Context) -> Result<Asked> {
        let json: serde_json::Value = serde_json::from_str(&config.to_json()).unwrap_or_default();
        let script = Asked::read(&json).map_err(|why| match why.kind {
            "x_content_parse_exception" => {
                crate::config::wrapped("org.elasticsearch.xcontent.XContentParseException", why)
            }
            _ => wrapped_illegal(why),
        })?;
        let nothing_stored;
        let scripts = match self.scripts {
            Some(scripts) => scripts,
            None if script.is_stored() => return Ok(script),
            None => {
                nothing_stored = StoredScripts::default();
                &nothing_stored
            }
        };
        match script.compile(scripts, context) {
            Err(why) if !(script.is_stored() && context == Context::ProcessorConditional) => Err(why),
            _ => Ok(script),
        }
    }

    /// The only processor in a map of one.
    pub fn only_step(&mut self, name: &str, config: Value) -> Result<Step> {
        let config = match config {
            Value::Map(config) => config,
            other => return Err(not_a("map", name, &other)),
        };
        let mut processors = config.into_iter();
        match (processors.next(), processors.next()) {
            (Some((kind, config)), None) => self.step(&kind, config),
            _ => Err(wrong(name, "Must specify exactly one processor type")),
        }
    }
}
