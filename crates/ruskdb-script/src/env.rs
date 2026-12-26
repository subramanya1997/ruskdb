//! Compiling scripts and running them: what the rest of the server uses.

use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ruskdb_common::{Cause, Problem};
use serde_json::Value as Json;

use crate::context::{Context, Global, Globals};
use crate::cycles;
use crate::docs::{Host, Lookup, StoredLookup, Values};
use crate::error::{
    CompileError, Exception, Excerpts, NOWHERE, Result as Ran, ScriptError, exception_name, pointer,
};
use crate::ir::{Program, Uses};
use crate::json;
use crate::made;
use crate::map::{Map, MapKind};
use crate::meter::{self, Limits};
use crate::record::Record;
use crate::sent::{Sent, Unfit, check_answer, pack};
use crate::types;
use crate::value::Value;
use crate::vm::Vm;

/// What a script is written in. Templates have a type of their own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Lang {
    Painless,
    /// Lucene expressions: one formula over numbers.
    Expression,
}

impl Lang {
    pub fn name(self) -> &'static str {
        match self {
            Lang::Painless => "painless",
            Lang::Expression => "expression",
        }
    }

    /// What scripts in it can be for.
    pub fn contexts(self) -> impl Iterator<Item = Context> {
        let fits = move |context: &Context| self == Lang::Painless || crate::expression::runs_in(*context);
        Context::ALL.iter().copied().filter(fits)
    }

    pub fn named(name: &str) -> Option<Lang> {
        [Lang::Painless, Lang::Expression].into_iter().find(|lang| lang.name() == name)
    }
}

/// A script ready to run. Copies share everything.
#[derive(Debug, Clone)]
pub struct Script {
    inner: Arc<Compiled>,
}

#[derive(Debug)]
struct Compiled {
    source: String,
    lang: Lang,
    context: Context,
    program: Arc<Program>,
}

/// Characters a source may have, as in Elasticsearch.
pub const MAX_SOURCE: usize = 65_535;
/// The compiler walks the source recursively, up to its bound on nesting.
/// That takes more stack than a thread of the server has.
const COMPILER_STACK: usize = 32 << 20;

/// Compiles a script. This takes a thread for a moment and far longer than
/// running it, so scripts should be compiled once and kept.
pub fn compile(source: &str, lang: Lang, context: Context) -> Result<Script, Box<ScriptError>> {
    let length = source.encode_utf16().count();
    if length > MAX_SOURCE {
        let reason = format!(
            "Scripts may be no longer than {MAX_SOURCE} characters. The passed in script is {length} characters. \
             Consider using a plugin if a script longer than this length is a requirement."
        );
        return Err(plain_error(source, lang, "compile error", types::ILLEGAL_ARGUMENT, Some(reason)));
    }
    if lang == Lang::Expression && !crate::expression::runs_in(context) {
        let name = context.name();
        let reason = format!("expression engine does not know how to handle script context [{name}]");
        let failed = format!("Failed to compile inline script [{source}] using lang [{}]", lang.name());
        let mut error = plain_error(source, lang, &failed, types::ILLEGAL_ARGUMENT, Some(reason));
        error.kind = "general_script_exception";
        return Err(error);
    }
    let translate = || match lang {
        Lang::Painless => {
            crate::parser::parse(source).and_then(|parsed| crate::compile::compile(&parsed, context))
        }
        Lang::Expression => crate::expression::compile(source, context),
    };
    let compiled = std::thread::scope(|scope| {
        let builder = std::thread::Builder::new().name("script-compiler".into()).stack_size(COMPILER_STACK);
        builder.spawn_scoped(scope, translate).map(|thread| thread.join())
    });
    let program = match compiled {
        Ok(Ok(result)) => result.map_err(|error| describe(source, lang, &error))?,
        _ => {
            let reason = "the script could not be compiled".to_string();
            return Err(plain_error(source, lang, "compile error", types::ILLEGAL_STATE, Some(reason)));
        }
    };
    let program = Arc::new(program);
    Ok(Script { inner: Arc::new(Compiled { source: source.to_string(), lang, context, program }) })
}

fn plain_error(
    source: &str,
    lang: Lang,
    reason: &str,
    class: types::ClassId,
    message: Option<String>,
) -> Box<ScriptError> {
    Box::new(ScriptError {
        kind: "script_exception",
        reason: reason.to_string(),
        script_stack: Vec::new(),
        script: source.to_string(),
        lang: lang.name(),
        position: None,
        cause: Cause { kind: exception_name(class.name()), reason: message, cause: None },
        explained: None,
        inner: None,
    })
}

fn describe(source: &str, lang: Lang, error: &CompileError) -> Box<ScriptError> {
    let mut described = plain_error(source, lang, "compile error", error.class, error.message.clone());
    described.cause.cause = error.inner.map(|kind| {
        Box::new(Cause { kind: kind.to_string(), reason: error.inner_message.clone(), cause: None })
    });
    if let Some(pos) = error.pos {
        if lang == Lang::Expression {
            described.script_stack = vec![source.to_string(), pointer(pos as usize)];
            return described;
        }
        let (position, stack) = Excerpts { source, statements: &[] }.around(pos);
        described.position = Some(position);
        described.script_stack = stack;
    }
    described
}

impl Script {
    pub fn source(&self) -> &str {
        &self.inner.source
    }

    pub fn lang(&self) -> Lang {
        self.inner.lang
    }

    pub fn context(&self) -> Context {
        self.inner.context
    }

    /// What the script reads, so that the host need not prepare the rest.
    pub fn uses(&self) -> Uses {
        self.inner.program.uses
    }

    /// The fields it names by constants.
    pub fn fields(&self) -> impl Iterator<Item = &str> {
        self.inner.program.fields.iter().map(|(name, _)| &**name)
    }

    /// Something to run the script in, with its parameters: a JSON object or
    /// null. Every thread needs its own.
    pub fn env(&self, params: &Json) -> Env {
        Env::new(self.clone(), params)
    }
}

/// Everything one thread needs to run a script again and again.
pub struct Env {
    script: Script,
    vm: Vm,
    limits: Limits,
    owner: u32,
    /// Memory in use on this thread before anything of the script was.
    baseline: usize,
    /// For one of several scripts that share what they make: how many lists
    /// and maps it has made since somebody looked which are still in use.
    pub(crate) loose: Option<usize>,
    /// The parameters as they were before the first run.
    first: Option<Params>,
}

/// `params` as a script sees them, and those of them it names by constants.
#[derive(Clone, Default)]
pub(crate) struct Params {
    pub map: Value,
    pub constants: Rc<[Value]>,
}

/// Numbers a similarity script computes a score from.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Statistics {
    pub weight: f64,
    pub boost: f32,
    pub doc_count: i64,
    pub sum_doc_freq: i64,
    pub sum_total_term_freq: i64,
    pub doc_freq: i64,
    pub total_term_freq: i64,
    pub length: i32,
    pub freq: f32,
}

/// Summary of a number over the terms of a query, for `_termStats`.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Summary {
    pub min: f64,
    pub max: f64,
    pub sum: f64,
    pub count: i64,
}

/// What `_termStats` tells about the terms of the query in a document.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TermStats {
    pub unique_terms: i32,
    pub matched_terms: i32,
    pub doc_freq: Summary,
    pub total_term_freq: Summary,
    pub term_freq: Summary,
    pub term_positions: Summary,
}

impl Env {
    fn new(script: Script, params: &Json) -> Env {
        let mut env = Self::owned_by(script, params, cycles::new_owner());
        env.loose = None;
        env
    }

    /// For one of several scripts that share what they make. Whoever made up
    /// the owner has to see to what is part of itself.
    pub(crate) fn owned_by(script: Script, params: &Json, owner: u32) -> Env {
        let baseline = meter::live();
        let _owned = cycles::own(owner);
        let program = &script.inner.program;
        let (doc, stored) = (Value::obj(Lookup), Value::obj(StoredLookup));
        let vm = Vm::new(program.clone(), Globals { doc, stored, ..Globals::default() });
        let mut env =
            Env { vm, limits: Limits::default(), owner, baseline, loose: Some(0), first: None, script };
        env.put_params(params);
        env
    }

    fn put_params(&mut self, params: &Json) {
        let map = match json::from_json(params, MapKind::Hash) {
            Value::Map(map) => map,
            _ => Map::new(MapKind::Hash),
        };
        let (program, globals) = (&self.script.inner.program, &self.vm.globals);
        for name in program.context.lookups().iter().filter(|_| program.puts_lookups) {
            let lookup = match *name {
                "_source" => Value::Null,
                "_fields" => globals.stored.clone(),
                _ => globals.doc.clone(),
            };
            map.put_str(name, lookup);
        }
        let params = self.params_of(map);
        self.put(params);
    }

    fn put(&mut self, params: Params) {
        (self.vm.globals.params, self.vm.globals.constants) = (params.map, params.constants);
    }

    pub(crate) fn params(&self) -> Params {
        let globals = &self.vm.globals;
        Params { map: globals.params.clone(), constants: globals.constants.clone() }
    }

    pub(crate) fn params_of(&self, map: Rc<Map>) -> Params {
        let names = self.script.inner.program.params.iter();
        let constants = names.map(|name| map.get_str(name).unwrap_or_default()).collect();
        Params { map: Value::Map(map), constants }
    }

    /// Whether the script does nothing with `params` but read what it names.
    pub(crate) fn reads_params_by_name(&self) -> bool {
        !self.script.inner.program.puts_lookups
    }

    /// Goes on with another `state`, and the parameters that belong to it.
    pub(crate) fn enter(&mut self, state: Value, params: Params) {
        self.vm.globals.subject = state;
        self.put(params);
    }

    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// Stops runs soon after `is_due` says so. It is asked every fraction of
    /// a millisecond, and loops may go on for as long as they like.
    pub fn stopped_when(mut self, is_due: impl Fn() -> bool + 'static) -> Self {
        self.vm.stop = Some(Rc::new(is_due));
        self.limits = std::mem::take(&mut self.limits).stoppable();
        self
    }

    /// Stops runs soon after the flag is set.
    pub fn cancelled_by(self, flag: Arc<AtomicBool>) -> Self {
        self.stopped_when(move || flag.load(Ordering::Relaxed))
    }

    pub fn script(&self) -> &Script {
        &self.script
    }

    /// Names the runtime field the script is for, for its errors.
    pub fn name_field(&mut self, name: &str) {
        self.vm.globals.field = name.into();
    }

    // What the script sees.

    /// Gives it other parameters, or the same as before it changed them: a
    /// JSON object or null.
    pub fn set_params(&mut self, params: &Json) {
        let _owned = cycles::own(self.owner);
        self.first = None;
        self.put_params(params);
    }

    /// Gives it the parameters it had when this was first called. What is
    /// inside of lists and maps among them stays the way it has been changed.
    pub fn renew_params(&mut self) {
        let _owned = cycles::own(self.owner);
        let first = self.first.get_or_insert_with(|| Params {
            map: self.vm.globals.params.clone(),
            constants: self.vm.globals.constants.clone(),
        });
        // Nobody sees that it is the same map unless the script has kept it.
        let map = match std::mem::take(&mut self.vm.globals.params) {
            Value::Map(map) if Rc::strong_count(&map) == 1 => {
                map.clear();
                map
            }
            _ => Map::new(MapKind::Hash),
        };
        if let Value::Map(first) = &first.map {
            first.each(|name, value| drop(map.put(name.clone(), value.clone())));
        }
        let params = Params { map: Value::Map(map), constants: first.constants.clone() };
        self.put(params);
    }

    /// Sets one parameter to a number, or to null.
    pub fn set_param(&mut self, name: &str, number: Option<f64>) {
        self.put_param(name, number.map_or(Value::Null, Value::Double));
    }

    /// Sets one parameter to a number of things, with which scripts compute
    /// in whole numbers.
    pub fn set_count(&mut self, name: &str, count: u64) {
        let count = i64::try_from(count).unwrap_or(i64::MAX);
        self.put_param(name, i32::try_from(count).map_or(Value::Long(count), Value::Int));
    }

    fn put_param(&mut self, name: &str, value: Value) {
        let named = self.script.inner.program.params.iter().position(|known| **known == *name);
        if let Some(at) = named {
            Rc::make_mut(&mut self.vm.globals.constants)[at] = value.clone();
        }
        if let Value::Map(params) = &self.vm.globals.params {
            params.put_str(name, value);
        }
    }

    /// Gives access to the documents of a segment.
    pub fn bind(&mut self, host: Rc<dyn Host>) {
        self.vm.docs.bind(host);
    }

    pub fn set_doc(&mut self, doc: u32) {
        self.vm.docs.turn_to(doc);
    }

    /// `_score`
    pub fn set_score(&mut self, score: f64) {
        self.vm.globals.score = score;
    }

    /// `_value` of an aggregation.
    pub fn set_value(&mut self, value: &Json) {
        self.set(Global::Value, |_| json::from_json(value, MapKind::Hash));
    }

    /// The same for a number.
    pub fn set_number(&mut self, value: f64) {
        self.vm.globals.set(Global::Value, Value::Double(value));
    }

    /// The same for text.
    pub fn set_text(&mut self, value: &str) {
        self.set(Global::Value, |_| Value::str(value));
    }

    /// `ctx`, from the text of a JSON object.
    pub fn set_ctx(&mut self, ctx: &str) -> Result<(), Box<ScriptError>> {
        let _owned = cycles::own(self.owner);
        let kind = match self.script.context() {
            Context::ProcessorConditional => MapKind::Frozen,
            _ => MapKind::Linked,
        };
        let ctx = json::read(ctx, kind).map_err(|why| {
            plain_error(
                self.script.source(),
                self.script.lang(),
                "runtime error",
                types::ILLEGAL_ARGUMENT,
                Some(why),
            )
        })?;
        self.vm.globals.subject = crate::ctx::prepare(self.script.context(), ctx);
        Ok(())
    }

    /// What the script made of `ctx`, as the text of a JSON object.
    pub fn ctx(&mut self) -> Result<String, Box<ScriptError>> {
        self.guarded(|vm| json::write(&vm.globals.subject.clone()))
    }

    /// The same for one member of `ctx`. None if there is no such member.
    pub fn ctx_member(&mut self, name: &str) -> Result<Option<String>, Box<ScriptError>> {
        self.guarded(|vm| match &vm.globals.subject {
            Value::Map(ctx) => ctx.get_str(name).map(|member| json::write(&member)).transpose(),
            _ => Ok(None),
        })
    }

    /// `states` of a scripted metric. They do not count against the memory of
    /// the script.
    pub fn set_states(&mut self, states: &[Sent]) {
        self.set(Global::Subject, |_| Value::list(states.iter().map(Sent::unpack).collect()));
        self.baseline = meter::live();
    }

    /// `values` of a moving function.
    pub fn set_window(&mut self, values: &[f64]) {
        self.set(Global::Second, |_| {
            Value::array(types::ty::DOUBLE, values.iter().map(|v| Value::Double(*v)).collect())
        });
    }

    /// `query`, `field`, `term`, `doc` and `weight` of a similarity.
    pub fn set_statistics(&mut self, s: &Statistics) {
        let long = Value::Long;
        let globals = &mut self.vm.globals;
        globals.second = Value::Double(s.weight);
        globals.similarity = [
            Record::value(types::SIMILARITY_QUERY, vec![Value::Float(s.boost)]),
            Record::value(
                types::SIMILARITY_FIELD,
                vec![long(s.doc_count), long(s.sum_doc_freq), long(s.sum_total_term_freq)],
            ),
            Record::value(types::SIMILARITY_TERM, vec![long(s.doc_freq), long(s.total_term_freq)]),
            Record::value(types::SIMILARITY_DOC, vec![Value::Int(s.length), Value::Float(s.freq)]),
        ];
    }

    /// `_termStats`
    pub fn set_term_stats(&mut self, stats: &TermStats) {
        let summary = |s: &Summary| {
            let average = if s.count == 0 { 0.0 } else { s.sum / s.count as f64 };
            let numbers = [s.min, s.max, average, s.sum].map(Value::Double);
            Record::value(types::STATS_SUMMARY, numbers.into_iter().chain([Value::Long(s.count)]).collect())
        };
        self.vm.globals.term_stats = Record::value(
            types::TERM_STATS,
            vec![
                Value::Int(stats.unique_terms),
                Value::Int(stats.matched_terms),
                summary(&stats.doc_freq),
                summary(&stats.total_term_freq),
                summary(&stats.term_freq),
                summary(&stats.term_positions),
            ],
        );
    }

    /// `interval` of an intervals query.
    pub fn set_interval(&mut self, start: i32, end: i32, gaps: i32) {
        let numbers = [start, end, gaps].map(Value::Int).to_vec();
        self.vm.globals.subject = Record::value(types::INTERVAL, numbers);
    }

    /// `token` of an analysis predicate.
    pub fn set_token(&mut self, token: &Token) {
        let ints = [
            token.position,
            token.position_increment,
            token.position_length,
            token.start_offset,
            token.end_offset,
        ];
        let mut values = vec![Value::str(token.term), Value::str(token.kind), Value::Bool(token.keyword)];
        values.extend(ints.map(Value::Int));
        self.vm.globals.subject = Record::value(types::TOKEN, values);
    }

    fn set(&mut self, global: Global, make: impl FnOnce(&mut Vm) -> Value) {
        let _owned = cycles::own(self.owner);
        let value = make(&mut self.vm);
        self.vm.globals.set(global, value);
    }

    // Running.

    /// Looks up the names of an expression, whose errors Elasticsearch
    /// reports before it reads a document. For other scripts there is nothing
    /// to do. Call this after `bind`.
    pub fn link(&mut self) -> Result<(), Box<ScriptError>> {
        self.guarded(|vm| {
            let program = vm.program.clone();
            program.formula.as_ref().map_or(Ok(()), |formula| formula.link(vm))
        })
    }

    /// Runs the script for a number, as for scores and sorting.
    pub fn run_double(&mut self) -> Result<f64, Box<ScriptError>> {
        self.guarded(|vm| vm.main().map(|v| v.to_f64()))
    }

    /// The same where it may also say that there is none, with null.
    pub fn run_number(&mut self) -> Result<Option<f64>, Box<ScriptError>> {
        self.guarded(|vm| match vm.main()? {
            Value::Null => Ok(None),
            result => crate::api::number(&result).map(Some),
        })
    }

    /// Runs the script for a yes or no.
    pub fn run_bool(&mut self) -> Result<bool, Box<ScriptError>> {
        let chooses_buckets = self.script.context() == Context::AggregationSelector;
        self.guarded(|vm| {
            Ok(match vm.main()? {
                // Expressions know numbers only.
                Value::Double(number) if chooses_buckets => number == 1.0,
                Value::Double(number) => number != 0.0,
                result => result.truth(),
            })
        })
    }

    /// Runs the script for its result as JSON.
    pub fn run(&mut self) -> Result<Json, Box<ScriptError>> {
        self.converted(|_, result| json::to_json(result))
    }

    /// Runs a script that returns nothing.
    pub(crate) fn run_only(&mut self) -> Result<(), Box<ScriptError>> {
        self.guarded(|vm| vm.main().map(drop))
    }

    /// Runs the script for a value that another one goes on with.
    pub(crate) fn run_packed(&mut self) -> Result<Result<Sent, Unfit>, Box<ScriptError>> {
        self.guarded(|vm| {
            let result = vm.main()?;
            match pack(&result) {
                Err(Unfit::Thrown(thrown)) => Err(thrown),
                packed => Ok(packed),
            }
        })
    }

    /// Runs the last script of a scripted metric for its answer.
    pub fn run_reduce(&mut self) -> Result<Json, Problem> {
        let result = self.guarded(|vm| {
            let result = vm.main()?;
            match check_answer(&result) {
                Err(Unfit::Thrown(thrown)) => Err(thrown),
                Err(unfit) => Ok(Err(unfit)),
                Ok(()) => json::to_json(&result).map(Ok),
            }
        })?;
        result.map_err(|unfit| {
            let reason = match unfit {
                Unfit::Class(class) => format!("can not write type [class {class}]"),
                Unfit::Key(class) => format!("can not write a map with keys of type [class {class}]"),
                _ => "Iterable object is self-referencing itself (reduce script)".into(),
            };
            Problem::bad("illegal_argument_exception", reason)
        })
    }

    /// Runs the script of a script field. A list or a set gives several
    /// values, an array is one.
    pub fn run_values(&mut self) -> Result<Vec<Json>, Box<ScriptError>> {
        self.converted(|_, result| {
            let is_one = match result {
                Value::List(list) => list.is_array(),
                Value::Map(map) => !map.set,
                _ => false,
            };
            Ok(match json::to_json_or_say_so(result)? {
                Json::Array(values) if !is_one => values,
                value => vec![value],
            })
        })
    }

    /// Runs the script of an aggregation for all numbers a document has:
    /// doubles, or longs if it is `whole` ones that are wanted.
    pub fn run_numbers(&mut self, whole: bool, out: &mut Values) -> Result<(), Box<ScriptError>> {
        out.clear();
        self.converted(|vm, result| made::numbers(vm, result, whole, out))
    }

    /// The same for texts.
    pub fn run_texts(&mut self, out: &mut Values) -> Result<(), Box<ScriptError>> {
        out.clear();
        self.converted(|vm, result| made::texts(vm, result, out))
    }

    /// Runs the script of an aggregation for what it makes of the number that
    /// is `_value`. If that is text, [`run_text`](Self::run_text) does.
    pub fn run_changed(&mut self) -> Result<f64, Box<ScriptError>> {
        self.converted(|_, result| made::changed(result))
    }

    fn converted<T>(
        &mut self,
        convert: impl FnOnce(&mut Vm, &Value) -> Ran<T>,
    ) -> Result<T, Box<ScriptError>> {
        let mut has_run = false;
        let result = self.guarded(|vm| {
            let result = vm.main()?;
            has_run = true;
            convert(vm, &result)
        });
        result.map_err(|error| if has_run { error.of_result() } else { error })
    }

    /// Runs the script for its result as text, as `Objects.toString` gives it.
    pub fn run_text(&mut self) -> Result<Option<String>, Box<ScriptError>> {
        self.guarded(|vm| match vm.main()? {
            Value::Null => Ok(None),
            result => result.to_text().map(Some),
        })
    }

    /// Runs the script of a runtime field and collects what it emits. Numbers
    /// and strings are in the order they came in, not yet sorted. If it fails
    /// there is what it said before.
    pub fn run_field(&mut self, out: &mut Values) -> Result<(), Box<ScriptError>> {
        out.clear();
        let context = self.script.context();
        self.guarded(|vm| {
            let ran = vm.main();
            std::mem::take(&mut vm.globals.emitted)
                .iter()
                .for_each(|value| crate::api::doc::collect(value, out));
            if context == Context::BooleanField {
                out.sort_longs();
            }
            ran.map(drop)
        })
    }

    /// Runs the script of a composite runtime field, and passes on each value
    /// with the name it has it for. If it fails, that is what it said before.
    pub fn run_composite(&mut self, mut out: impl FnMut(&str, Json)) -> Result<(), Box<ScriptError>> {
        self.guarded(|vm| {
            let ran = vm.main();
            crate::api::doc::composite(&std::mem::take(&mut vm.globals.emitted), &mut out)?;
            ran.map(drop)
        })
    }

    /// Runs something within the limits, and turns what goes wrong into the
    /// error callers see.
    fn guarded<T>(&mut self, run: impl FnOnce(&mut Vm) -> Ran<T>) -> Result<T, Box<ScriptError>> {
        let _owned = cycles::own(self.owner);
        let since = cycles::tracked();
        // What several scripts keep is bounded by whoever has them run.
        let baseline = self.loose.map_or(self.baseline, |_| meter::live());
        let _limits = meter::enter(&self.limits, baseline);
        self.vm.globals.emitted.clear();
        let result = run(&mut self.vm).and_then(|done| meter::check(None).map(|()| done));
        self.vm.leave();
        let made = cycles::tracked().saturating_sub(since);
        match &mut self.loose {
            Some(loose) => *loose += made,
            None if made > 0 => {
                let first = self.first.iter().map(|first| &first.map);
                let roots: Vec<&Value> = self.vm.globals.roots().chain(first).collect();
                cycles::collect(since, &roots);
            }
            None => {}
        }
        result.map_err(|thrown| self.explain(&thrown))
    }

    #[cold]
    fn explain(&self, thrown: &Exception) -> Box<ScriptError> {
        let program = &self.script.inner.program;
        let (source, lang) = (self.script.source(), self.script.lang());
        let mut error = plain_error(source, lang, "runtime error", thrown.class, None);
        error.cause = thrown.into();
        error.explained = thrown.explained.clone();
        error.inner = thrown.inner.clone();
        if lang == Lang::Expression {
            error.reason = "link error".to_string();
            if let Some(name) = error.explained.take() {
                error.script_stack = vec![name.text, pointer(thrown.pos.unwrap_or(0) as usize)];
            }
            return error;
        }
        match thrown.pos.filter(|pos| *pos != NOWHERE) {
            Some(pos) => {
                let (position, stack) = Excerpts { source, statements: &program.statements }.statement(pos);
                error.position = Some(position);
                error.script_stack = stack;
            }
            None => error.script_stack = vec!["<<< unknown portion of script >>>".to_string()],
        }
        error
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        self.vm.globals = Globals::default();
        if self.loose.is_none() {
            cycles::disown(self.owner);
        }
    }
}

/// A token of an analysis chain, for predicates on tokens.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Token<'a> {
    pub term: &'a str,
    pub kind: &'a str,
    pub keyword: bool,
    pub position: i32,
    pub position_increment: i32,
    pub position_length: i32,
    pub start_offset: i32,
    pub end_offset: i32,
}
