//! `terms_set`: documents with as many of some values as each of them asks
//! for.

use std::fmt;
use std::sync::Arc;

use ruskdb_common::{Problem, Result};
use ruskdb_script::Context;
use serde_json::Value;
use tantivy::query::{EmptyQuery, EnableScoring, Explanation, Occur, Query, Scorer, Weight};
use tantivy::{DocId, DocSet, Score, SegmentReader, TERMINATED, Term};

use super::Building;
use super::compound::combined;
use super::functions::{FieldColumn, Numbers};
use super::options::{Minimum, Options, failed_to_create, illegal, on_shard, token, unreadable};
use super::scripts::asks_script;
use super::two_steps::{Among, COST, Clause, FEW, Several, Stepping, SteppingWeight, TwoSteps, explained};
use crate::scripts::{Ready, Run};

/// Where it is said how many matches a document needs.
#[derive(Debug, Clone)]
enum Least {
    Field(FieldColumn),
    Script(Ready),
}

impl fmt::Display for Least {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Field(field) => write!(f, "long({})", field.name),
            Self::Script(script) => write!(f, "script({script})"),
        }
    }
}

impl Building<'_> {
    pub(super) fn terms_set(&self, body: &Value) -> Result<Box<dyn Query>> {
        const CLAUSE: &str = "terms_set";
        const VALUE: &str = "minimum_should_match";
        const FIELD: &str = "minimum_should_match_field";
        const SCRIPT: &str = "minimum_should_match_script";
        let unknown = |found: &str| unreadable(format!("[{CLAUSE}] unknown token [{found}]"));
        let refused = |key: &str| unreadable(format!("[{CLAUSE}] query does not support [{key}]"));
        let mut fields = Options::body(CLAUSE, body)?.iter();
        let (name, map) = match (fields.next(), fields.next()) {
            (Some((name, Value::Object(map))), None) => (name, map),
            (Some((_, Value::Object(_))), Some(_)) => return Err(unknown("FIELD_NAME")),
            (Some((_, other)), _) => return Err(unknown(token(other))),
            (None, _) => return Err(unknown("END_OBJECT")),
        };
        let options = Options::of(CLAUSE, map);
        options.only(&["terms", VALUE, FIELD, SCRIPT])?;
        let values = match options.get("terms") {
            None => &[],
            Some(Value::Array(values)) if !values.iter().any(|v| v.is_array() || v.is_object()) => {
                &values[..]
            }
            Some(_) => return Err(refused("terms")),
        };
        if values.iter().any(Value::is_null) {
            return Err(unreadable("No value specified for terms query"));
        }
        if [VALUE, FIELD, SCRIPT].iter().filter(|key| options.has(key)).count() > 1 {
            return Err(illegal(format!(
                "A field, script or value has already been specified. Cannot specify more than one of [{VALUE}], \
                 [{FIELD}] and [{SCRIPT}]"
            )));
        }
        if values.is_empty() {
            return self.finish(&options, Box::new(EmptyQuery));
        }

        self.count(values.len())?;
        let each = || values.iter().map(|value| self.exact(name, value)).collect::<Result<Vec<_>>>();
        let covering = |least: Least| {
            self.lenient_field(name, || {
                let each = each()?.into_iter().map(Arc::from).collect();
                Ok(Box::new(CoveringQuery { each, least }))
            })
        };
        let query = if let Some(field) = options.text(FIELD)? {
            let column = self.field_column(&field)?.ok_or_else(|| {
                let reason = format!("failed to find minimum_should_match field [{field}]");
                on_shard(Problem::bad("query_shard_exception", reason))
            })?;
            if !column.is_number() {
                let given = self.type_name(&field);
                return Err(failed_to_create(format!(
                    "the minimum_should_match field [{field}] is of type [{given}] and holds no numbers"
                )));
            }
            covering(Least::Field(column))?
        } else if let Some(script) = options.get(SCRIPT) {
            if !script.is_object() {
                return Err(refused(SCRIPT));
            }
            let mut asked = crate::request::script(script)?;
            if !asked.params.is_object() {
                asked.params = Value::Object(Default::default());
            }
            asked.params["num_terms"] = values.len().into();
            covering(Least::Script(self.compiled(asked, Context::TermsSet)?))?
        } else {
            let Some(minimum) = Minimum::parse(options.get(VALUE))? else {
                return Err(failed_to_create("No minimum should match has been specified"));
            };
            let required = minimum.required(values.len()).max(1);
            self.lenient_field(name, || {
                let clauses = each()?.into_iter().map(|query| (Occur::Should, query));
                Ok(combined(clauses.collect(), required))
            })?
        };
        self.finish(&options, query)
    }
}

/// Documents that match as many of `each` as they ask for.
#[derive(Debug, Clone)]
pub(crate) struct CoveringQuery {
    each: Vec<Arc<dyn Query>>,
    least: Least,
}

impl CoveringQuery {
    pub fn each(&self) -> impl ExactSizeIterator<Item = &dyn Query> {
        self.each.iter().map(|query| &**query)
    }

    /// How many are needed, in words.
    pub fn least(&self) -> impl fmt::Display {
        &self.least
    }

    pub fn asks_script(&self) -> bool {
        let is_asked = match &self.least {
            Least::Field(field) => field.is_made(),
            Least::Script(_) => true,
        };
        is_asked || self.each().any(asks_script)
    }
}

impl Query for CoveringQuery {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let weight = CoveringWeight {
            each: self.each.iter().map(|query| query.weight(scoring)).collect::<tantivy::Result<_>>()?,
            least: self.least.clone(),
            asks_script: self.asks_script(),
        };
        Ok(match weight.asks_script || weight.each.len() > FEW {
            true => Box::new(SteppingWeight(weight)),
            false => Box::new(Straight(weight)),
        })
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.each.iter().for_each(|query| query.query_terms(visitor));
    }
}

struct CoveringWeight {
    each: Vec<Box<dyn Weight>>,
    least: Least,
    asks_script: bool,
}

impl CoveringWeight {
    fn least_on(&self, segment: &SegmentReader) -> tantivy::Result<LeastHere> {
        Ok(match &self.least {
            Least::Field(field) => LeastHere::Field(Box::new(Numbers::on(field, segment)?), Vec::new()),
            Least::Script(script) => LeastHere::Script(Box::new(script.on(segment))),
        })
    }
}

/// For a few clauses, none of which runs a script. All of them can go on
/// together then, without a second step for each.
struct Straight(CoveringWeight);

impl Weight for Straight {
    fn scorer(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let each = self.0.each.iter().map(|weight| weight.scorer(segment, boost));
        let each = each.map(|scorer| scorer.map(|scorer| (scorer.doc(), scorer)));
        let each = each.collect::<tantivy::Result<_>>()?;
        let mut scorer = CoveringScorer { each, least: self.0.least_on(segment)?, doc: 0 };
        scorer.settle();
        Ok(Box::new(scorer))
    }

    fn explain(&self, segment: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        explained(&self.0, segment, doc)
    }
}

struct CoveringScorer {
    /// The clauses, and the document each is at.
    each: Vec<(DocId, Box<dyn Scorer>)>,
    least: LeastHere,
    doc: DocId,
}

impl CoveringScorer {
    /// Goes to the first document from here on that enough clauses are at.
    fn settle(&mut self) -> DocId {
        loop {
            self.doc = self.each.iter().map(|(at, _)| *at).min().unwrap_or(TERMINATED);
            if self.doc == TERMINATED {
                return TERMINATED;
            }
            let matches = self.each.iter().filter(|(at, _)| *at == self.doc).count();
            if self.least.of(self.doc).is_some_and(|needed| matches >= needed) {
                return self.doc;
            }
            self.pass();
        }
    }

    /// Leaves the document it is at.
    fn pass(&mut self) {
        for (at, clause) in &mut self.each {
            if *at == self.doc {
                *at = clause.advance();
            }
        }
    }
}

impl DocSet for CoveringScorer {
    fn advance(&mut self) -> DocId {
        if self.doc != TERMINATED {
            self.pass();
            self.settle();
        }
        self.doc
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.doc < target {
            for (at, clause) in &mut self.each {
                if *at < target {
                    *at = clause.seek(target);
                }
            }
            self.settle();
        }
        self.doc
    }

    fn doc(&self) -> DocId {
        self.doc
    }

    fn size_hint(&self) -> u32 {
        self.each.iter().map(|(_, clause)| clause.size_hint()).max().unwrap_or(0)
    }

    fn cost(&self) -> u64 {
        self.each.iter().map(|(_, clause)| clause.cost()).sum()
    }
}

impl Scorer for CoveringScorer {
    fn score(&mut self) -> Score {
        let here = self.each.iter_mut().filter(|(at, _)| *at == self.doc);
        here.map(|(_, clause)| f64::from(clause.score())).sum::<f64>() as Score
    }
}

struct CoveringSteps<C> {
    several: Several<C>,
    least: LeastHere,
    /// How many matches the document it is at needs.
    needed: usize,
}

impl Stepping for CoveringWeight {
    type Steps<C: Clause> = CoveringSteps<C>;

    fn asks_script(&self) -> bool {
        self.asks_script
    }

    fn on<C: Clause>(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<CoveringSteps<C>> {
        let each = self.each.iter().map(|weight| weight.scorer(segment, boost).map(C::of));
        let least = self.least_on(segment)?;
        let each = each.collect::<tantivy::Result<Vec<C>>>()?;
        let all = each.len();
        Ok(CoveringSteps { several: Several::new(each, all, 1), least, needed: 0 })
    }

    fn explain<C: Clause>(
        &self,
        segment: &SegmentReader,
        doc: DocId,
        mut steps: CoveringSteps<C>,
    ) -> tantivy::Result<Explanation> {
        let score = steps.score();
        let (matches, needed) = (steps.several.matched(), steps.needed);
        let what = format!("{matches} matches for {needed} required matches, sum of:");
        let mut sum = Explanation::new_with_string(what, score);
        for weight in &self.each {
            if Among::new(weight.scorer(segment, 1.0)?).has(doc) {
                sum.add_detail(weight.explain(segment, doc)?);
            }
        }
        Ok(sum)
    }
}

enum LeastHere {
    Field(Box<Numbers>, Vec<f64>),
    Script(Box<Run>),
}

impl LeastHere {
    /// How many matches a document needs. Without a number it is not found,
    /// whatever it has.
    fn of(&mut self, doc: DocId) -> Option<usize> {
        let number = match self {
            Self::Field(numbers, values) => {
                numbers.read(doc, values);
                values.iter().copied().reduce(f64::min)?
            }
            Self::Script(run) => run.on(doc, |env| env.run_number()).flatten()?,
        };
        Some((number as usize).max(1))
    }
}

impl<C: TwoSteps> TwoSteps for CoveringSteps<C> {
    fn propose(&mut self, target: DocId) -> DocId {
        self.several.propose(target)
    }

    fn follow(&mut self) {
        self.several.follow();
    }

    fn confirm(&mut self) -> bool {
        let needed = self.least.of(self.several.at());
        self.needed = needed.unwrap_or(0);
        needed.is_some_and(|needed| self.several.have(needed, true))
    }

    fn score(&mut self) -> Score {
        self.several.scores().map(f64::from).sum::<f64>() as Score
    }

    fn size_hint(&self) -> u32 {
        self.several.size_hint()
    }

    fn cost(&self) -> u64 {
        let is_made = match &self.least {
            LeastHere::Field(numbers, _) => numbers.are_made(),
            LeastHere::Script(_) => true,
        };
        let cost = self.several.cost();
        if is_made { cost.saturating_mul(COST) } else { cost }
    }
}
