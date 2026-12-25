//! The scripts of a scripted metric that see the documents of a segment.
//!
//! Each bucket has a `state`, which the first script prepares, the second
//! changes with every document, and the third makes the answer of this
//! segment from. They also share the parameters of the aggregation, down to
//! what one of them changes inside of these; what a script puts into `params`
//! itself only that script sees again.

use std::rc::Rc;

use ruskdb_common::Problem;
use serde_json::Value as Json;

use crate::cycles;
use crate::docs::Host;
use crate::env::{Env, Params, Script};
use crate::error::ScriptError;
use crate::map::{Map, MapKind};
use crate::meter;
use crate::sent::{Sent, Unfit};
use crate::value::{List, ListKind, Value};

/// A script with parameters of its own.
#[derive(Clone, Copy)]
pub struct Given<'a> {
    pub script: &'a Script,
    pub params: &'a Json,
}

pub struct Metric {
    init: Option<One>,
    map: One,
    combine: One,
    /// Of the aggregation: an object or null.
    params: Json,
    /// By number. Those that no document was in have none.
    buckets: Vec<Option<Bucket>>,
    /// Holds on to what the buckets have, three values for each, so that it
    /// is known to be in use.
    all: Rc<List>,
    owner: u32,
    /// Memory in use on this thread before anything of this was.
    baseline: usize,
    doc: Option<u32>,
    /// How many lists and maps the scripts may make before it is time to see
    /// whether these are still in use.
    most_loose: usize,
}

/// One of the scripts.
struct One {
    env: Env,
    /// The parameters that came with it.
    own: Params,
}

struct Bucket {
    /// Where it is in `all`.
    at: usize,
    state: Value,
    shared: Rc<Map>,
    /// Those the script for documents sees.
    params: Params,
}

/// Lists and maps to look through at once at least, and how many bytes in use
/// make it worth to wait for one more.
const LOOSE: usize = 4096;
const BYTES_PER_LOOSE: usize = 256;

impl One {
    /// Its parameters with those of the aggregation.
    fn params_with(&self, shared: &Rc<Map>) -> Params {
        if shared.len() == 0 && self.env.reads_params_by_name() {
            return self.own.clone();
        }
        let map = Map::new(MapKind::Hash);
        for from in [&self.own.map, &Value::Map(shared.clone())] {
            if let Value::Map(from) = from {
                from.each(|name, value| drop(map.put(name.clone(), value.clone())));
            }
        }
        self.env.params_of(map)
    }

    /// Sets it on a bucket, or on none.
    fn enter(&mut self, state: Value, params: Params) {
        self.env.enter(state, params);
    }
}

impl Metric {
    /// None of the scripts can have a parameter of the same name as the
    /// aggregation. Runs stop soon after `is_due` says so.
    pub fn new(
        init: Option<Given<'_>>,
        map: Given<'_>,
        combine: Given<'_>,
        params: &Json,
        host: &Rc<dyn Host>,
        is_due: &Rc<dyn Fn() -> bool>,
    ) -> Self {
        let (baseline, owner) = (meter::live(), cycles::new_owner());
        let env = |given: Given<'_>| {
            let mut env = Env::owned_by(given.script.clone(), given.params, owner);
            env.bind(host.clone());
            let is_due = is_due.clone();
            One { own: env.params(), env: env.stopped_when(move || is_due()) }
        };
        let (init, map, combine) = (init.map(env), env(map), env(combine));
        let _owned = cycles::own(owner);
        let all = List::new(ListKind::ArrayList, Vec::new());
        cycles::keep(owner, Value::List(all.clone()));
        Self {
            init,
            map,
            combine,
            params: params.clone(),
            buckets: Vec::new(),
            all,
            owner,
            baseline,
            doc: None,
            most_loose: LOOSE,
        }
    }

    /// Bytes that the scripts and all states take.
    pub fn size(&self) -> usize {
        meter::live().saturating_sub(self.baseline) + self.buckets.capacity() * size_of::<Option<Bucket>>()
    }

    /// Runs the script for a document in a bucket. Documents come in order,
    /// once for each bucket they are in.
    pub fn add(&mut self, bucket: u32, doc: u32, score: f64) -> Result<(), Box<ScriptError>> {
        if self.doc != Some(doc) {
            // Not before the script is through with a document, as it keeps
            // what it has read of that.
            if self.loose().sum::<usize>() > self.most_loose {
                self.tidy();
            }
            self.doc = Some(doc);
            self.map.env.set_doc(doc);
        }
        self.map.env.set_score(score);
        let at = bucket as usize;
        if !self.has(bucket) {
            let new = self.open()?;
            if self.buckets.len() <= at {
                self.buckets.resize_with(at + 1, || None);
            }
            self.buckets[at] = Some(new);
        }
        let Some(Some(bucket)) = self.buckets.get(at) else { return Ok(()) };
        self.map.enter(bucket.state.clone(), bucket.params.clone());
        self.map.env.run_only()
    }

    /// Whether a document was in this bucket.
    pub fn has(&self, bucket: u32) -> bool {
        self.buckets.get(bucket as usize).is_some_and(Option::is_some)
    }

    /// Makes the answer of this segment for a bucket, whether or not it got
    /// any document, and forgets the bucket.
    pub fn combine(&mut self, bucket: u32) -> Result<Sent, Problem> {
        let bucket = match self.buckets.get_mut(bucket as usize).and_then(Option::take) {
            Some(bucket) => bucket,
            None => self.open()?,
        };
        let params = self.combine.params_with(&bucket.shared);
        self.combine.enter(bucket.state.clone(), params);
        let result = self.combine.env.run_packed();
        self.combine.enter(Value::Null, Params::default());
        self.map.enter(Value::Null, Params::default());
        for at in bucket.at..bucket.at + 3 {
            self.all.set(at, Value::Null);
        }
        let illegal = |reason: String| Problem::bad("illegal_argument_exception", reason);
        match result? {
            Ok(sent) => Ok(sent),
            Err(Unfit::Class(class)) => {
                Err(illegal(format!("Cannot write type [{}] to stream", class.replace('$', "."))))
            }
            Err(Unfit::Key(class)) => Err(illegal(format!("Cannot write a map with keys of type [{class}]"))),
            Err(_) => Err(illegal(
                "Iterable object is self-referencing itself (Scripted metric aggs combine script)".into(),
            )),
        }
    }

    /// Prepares the state of a new bucket.
    fn open(&mut self) -> Result<Bucket, Box<ScriptError>> {
        let _owned = cycles::own(self.owner);
        let state = Value::Map(Map::new(MapKind::Hash));
        let shared = match crate::json::from_json(&self.params, MapKind::Hash) {
            Value::Map(params) => params,
            _ => Map::new(MapKind::Hash),
        };
        let params = self.map.params_with(&shared);
        let at = self.all.len();
        let kept = vec![state.clone(), Value::Map(shared.clone()), params.map.clone()];
        self.all.edit(|all| all.extend(kept));
        if let Some(init) = &mut self.init {
            let params = init.params_with(&shared);
            init.enter(state.clone(), params);
            let result = init.env.run_only();
            init.enter(Value::Null, Params::default());
            result?;
        }
        Ok(Bucket { at, state, shared, params })
    }

    fn scripts(&mut self) -> impl Iterator<Item = &mut One> {
        self.init.iter_mut().chain([&mut self.map, &mut self.combine])
    }

    /// Lists and maps the scripts have made since the last time.
    fn loose(&mut self) -> impl Iterator<Item = usize> {
        self.scripts().filter_map(|one| one.env.loose)
    }

    /// Frees what is part of itself and of nothing else.
    fn tidy(&mut self) {
        let left = cycles::tidy(self.owner);
        self.scripts().for_each(|one| one.env.loose = Some(0));
        self.most_loose = left.max(LOOSE).max(self.size() / BYTES_PER_LOOSE);
    }
}

impl Drop for Metric {
    fn drop(&mut self) {
        self.buckets.clear();
        self.scripts().for_each(|one| one.enter(Value::Null, Params::default()));
        cycles::disown(self.owner);
    }
}
