//! `scripted_metric`: an answer that scripts make.
//!
//! There is a state for each bucket and segment, where Elasticsearch has one
//! for each bucket and shard. Scripts have to be able to join states anyway.

use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};

use ruskdb_common::{MetricScripts, Problem, Result};
use ruskdb_script::{Asked, Column, Context, Given, Host, Metric, Refusal, Sent, Values, Which};
use serde_json::{Map, Value};

use crate::aggs::answer::{Answer, Finishing, object};
use crate::aggs::block::{Block, Collector, Lease, Subs};
use crate::aggs::options::{Options, refused};
use crate::aggs::partial::{Partial, parts};
use crate::aggs::script::Scripted;
use crate::aggs::source::Binding;
use crate::aggs::tree::{Agg, Aggregation, Bound, Level, Segment};
use crate::query::Occasion;
use crate::query::mishap::Mishap;
use crate::scripts::MetricReady;
use crate::turn::Pace;

/// Bytes that all states of an aggregation may have, once they are sent to
/// where they are joined.
const MOST_SENT: usize = 100 << 20;

pub(crate) struct ScriptedMetric {
    init: Option<Asked>,
    map: Asked,
    combine: Option<Asked>,
    reduce: Option<Scripted>,
    /// The parameters all scripts share, and why the last one cannot have
    /// them.
    params: Value,
    clash: Option<Problem>,
    /// Whether it may be in buckets that nothing was collected for, which
    /// have no state.
    is_in_gaps: AtomicBool,
    sent: Arc<AtomicUsize>,
    /// What a state comes to that no document has changed.
    fresh: OnceLock<Sent>,
}

/// Adds the parameters of the aggregation to those of a script.
fn joined(shared: &Value, own: &Value) -> std::result::Result<Value, Problem> {
    let (Value::Object(shared), Value::Object(own)) = (shared, own) else {
        return Ok(if own.is_null() { shared.clone() } else { own.clone() });
    };
    let mut all: Map<String, Value> = own.clone();
    for (name, value) in shared {
        if all.insert(name.clone(), value.clone()).is_some() {
            let reason = format!("Parameter name \"{name}\" used in both aggregation and script parameters");
            return Err(Problem::bad("illegal_argument_exception", reason));
        }
    }
    Ok(Value::Object(all))
}

impl ScriptedMetric {
    pub fn parse(options: &Options<'_>) -> Result<Self> {
        let init = options.script("init_script")?;
        let map = options.script("map_script")?;
        let combine = options.script("combine_script")?;
        let reduce = options.script("reduce_script")?;
        let params = options.params()?.cloned().unwrap_or_default();
        let mut clash = None;
        let reduce = reduce.map(|mut asked| {
            match joined(&params, &asked.params) {
                Ok(all) => asked.params = all,
                Err(problem) => clash = Some(problem),
            }
            Scripted::new(asked, Context::AggsReduce)
        });
        Ok(Self {
            init,
            map: map.ok_or_else(|| options.lacks("map_script"))?,
            combine,
            reduce,
            params,
            clash,
            is_in_gaps: AtomicBool::new(false),
            sent: Arc::default(),
            fresh: OnceLock::new(),
        })
    }

    /// Fails if the cluster does not allow one of the scripts.
    fn check_allowed(&self, allowed: &MetricScripts, name: &str) -> Result<()> {
        let scripts = [
            ("init_script", self.init.as_ref()),
            ("map_script", Some(&self.map)),
            ("combine_script", self.combine.as_ref()),
            ("reduce_script", self.reduce.as_ref().map(Scripted::asked)),
        ];
        for (key, script) in scripts {
            let is_allowed = match script.map(|asked| &asked.script) {
                None => true,
                Some(Which::Inline(script)) => allowed.allows_inline(&script.source),
                Some(Which::Stored(id)) => allowed.allows_stored(id),
            };
            if !is_allowed {
                return Err(refused(format!("[{key}] contains not allowed script: [{name}]")));
            }
        }
        Ok(())
    }

    /// The last two scripts, which have to be there.
    fn ends(&self, name: &str) -> Result<(&Asked, &Scripted)> {
        let lacks = |key: &str| refused(format!("[{key}] must not be null: [{name}]"));
        let combine = self.combine.as_ref().ok_or_else(|| lacks("combine_script"))?;
        Ok((combine, self.reduce.as_ref().ok_or_else(|| lacks("reduce_script"))?))
    }

    /// What there is where no segment has anything to say.
    fn fresh(&self, name: &str, occasion: &Occasion) -> Result<Sent> {
        if let Some(sent) = self.fresh.get() {
            return Ok(sent.clone());
        }
        let Occasion { scripts, mishap, .. } = occasion;
        let compiled = |asked: &Asked, context| asked.compile(scripts, context);
        let init = match &self.init {
            Some(init) => Some((compiled(init, Context::AggsInit)?, &init.params)),
            None => None,
        };
        let (combine, _) = self.ends(name)?;
        let (map, last) = (compiled(&self.map, Context::AggsMap)?, compiled(combine, Context::AggsCombine)?);
        let host: Rc<dyn Host> = Rc::new(Nothing);
        let mut metric = Metric::new(
            init.as_ref().map(|(script, params)| Given { script, params }),
            Given { script: &map, params: &self.map.params },
            Given { script: &last, params: &combine.params },
            &self.params,
            &host,
            &mishap.as_stop(),
        );
        let sent = metric.combine(0)?;
        Ok(self.fresh.get_or_init(|| sent).clone())
    }
}

/// Where scripts run without documents.
struct Nothing;

impl Host for Nothing {
    fn column(&self, _: &str) -> std::result::Result<Option<Column>, String> {
        Ok(None)
    }

    fn read(&self, _: usize, _: u32, _: &mut Values) -> std::result::Result<(), Refusal> {
        Ok(())
    }
}

impl Aggregation for ScriptedMetric {
    fn bind(&self, binding: &Binding<'_>, agg: &Agg) -> Result<Box<dyn Bound>> {
        self.check_allowed(&binding.occasion.metric_scripts, &agg.name)?;
        let (combine, _) = self.ends(&agg.name)?;
        for own in self.init.iter().chain([&self.map, combine]) {
            joined(&self.params, &own.params)?;
        }
        if let Some(clash) = &self.clash {
            return Err(clash.clone().into());
        }
        let scripts = (self.init.as_ref(), &self.map, combine);
        let ready = MetricReady::new(scripts, &self.params, binding.ctx.builder.fields(), binding.occasion)?;
        Ok(Box::new(BoundMetric { ready: Arc::new(ready), sent: self.sent.clone() }))
    }

    fn merge(&self, parts: Vec<Partial>, _: &Level) -> Result<Partial> {
        let is_gap = parts.iter().all(|part| matches!(part, Partial::Nothing));
        let states = parts!(parts, States).flatten().collect();
        Ok(if is_gap { Partial::Nothing } else { Partial::States(states) })
    }

    fn finish(&self, part: Partial, agg: &Agg, finishing: &Finishing<'_>) -> Result<Answer> {
        let states = match part {
            Partial::States(states) if !states.is_empty() => states,
            Partial::Nothing if self.is_in_gaps.load(Relaxed) => vec![Sent::Null],
            _ => vec![self.fresh(&agg.name, finishing.occasion)?],
        };
        let (_, reduce) = self.ends(&agg.name)?;
        let answer = reduce.start(finishing)?.next(|env| env.set_states(&states), |env| env.run_reduce())?;
        Ok(Answer::metric("scripted_metric", object([("value", answer)]), Vec::new()))
    }

    fn scripts(&self) -> Vec<&Asked> {
        let last = self.reduce.as_ref().map(Scripted::asked);
        self.init.iter().chain([&self.map]).chain(&self.combine).chain(last).collect()
    }

    fn is_scripted_metric(&self) -> bool {
        true
    }

    fn check(&self, _: &Agg, above: &[&Agg]) -> Result<()> {
        self.is_in_gaps.store(above.iter().any(|agg| agg.what.is_histogram()), Relaxed);
        Ok(())
    }
}

struct BoundMetric {
    ready: Arc<MetricReady>,
    sent: Arc<AtomicUsize>,
}

impl Bound for BoundMetric {
    fn needs_scores(&self) -> bool {
        self.ready.needs_scores()
    }

    fn collector(&self, segment: &Segment<'_>, _: Subs) -> Result<Box<dyn Collector>> {
        Ok(Box::new(MetricCollector {
            metric: self.ready.on(segment.reader),
            mishap: self.ready.mishap().clone(),
            pace: Pace::new(),
            lease: Lease::new(segment.budget),
            sent: self.sent.clone(),
        }))
    }
}

struct MetricCollector {
    metric: Metric,
    mishap: Mishap,
    pace: Pace,
    lease: Lease,
    sent: Arc<AtomicUsize>,
}

impl Collector for MetricCollector {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        for (at, &doc) in block.docs.iter().enumerate() {
            self.pace.step(&self.mishap);
            // What there is until now counts if the time is up.
            if self.mishap.is_set() {
                return Ok(());
            }
            let score = block.scores.map_or(0.0, |scores| f64::from(scores[at]));
            match self.metric.add(block.owners.of(at), doc, score) {
                Err(_) if self.mishap.is_set() => return Ok(()),
                result => result.map_err(Problem::from)?,
            }
            self.lease.hold(self.metric.size())?;
        }
        Ok(())
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        let mut out = Vec::with_capacity(owners.len());
        for &owner in owners {
            self.pace.step(&self.mishap);
            // Some are made up, for values that no document found has.
            if !self.metric.has(owner) || self.mishap.is_set() {
                out.push(Partial::States(Vec::new()));
                continue;
            }
            let state = match self.metric.combine(owner) {
                Err(_) if self.mishap.is_set() => {
                    out.push(Partial::States(Vec::new()));
                    continue;
                }
                result => result?,
            };
            let size = state.size();
            let all = self.sent.fetch_add(size, Relaxed) + size;
            if all > MOST_SENT {
                let reason = format!(
                    "[request] Data too large, the states of a [scripted_metric] have more than \
                     [{MOST_SENT}] bytes"
                );
                return Err(Problem::new(429, "circuit_breaking_exception", reason)
                    .with("bytes_wanted", all)
                    .with("bytes_limit", MOST_SENT)
                    .with("durability", "TRANSIENT")
                    .into());
            }
            out.push(Partial::States(vec![state]));
        }
        Ok(out)
    }
}
