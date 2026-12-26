//! `completion` suggestions: the heaviest texts that begin the way somebody
//! has typed. Those of an index are in a [field of their
//! own](ruskdb_split::completion).

mod contexts;
mod heaviest;
mod walk;

use std::collections::HashSet;

use rayon::ThreadPool;
use rayon::prelude::*;
use ruskdb_common::{Error, Problem, Result, java_text};
use ruskdb_split::CompletionField;
use ruskdb_split::completion::Weights;
use serde_json::{Map, Value};
use tantivy::Searcher;

use self::contexts::Asked;
use self::heaviest::{Chosen, Head, Run, Segment, heaviest};
use self::walk::{Begins, Effort, Like, Near, Terms};
use super::refused;
use crate::aggs::options::{problem_of, token};
use crate::query::automaton::{self, DEFAULT_STATES, MOST_STATES};
use crate::query::regexp::{self, Flags};
use crate::query::{Fuzziness, QueryBuilder};
use crate::request::parse::{flag, int, x_content};
use crate::response::Hit;

/// Texts that may be suggested at once. The document of each is read.
const MOST: usize = 10_000;
/// Letters of a regular expression.
const LONGEST_PATTERN: usize = 1000;
/// Rows of words that may be looked for a few edits away.
const MOST_ROWS_NEARBY: usize = 100;

/// What a request says about them.
#[derive(Debug, Clone, Default)]
pub(super) struct Completion {
    pub field: String,
    pub size: usize,
    /// Whether a text comes only once.
    pub once: bool,
    analyzer: Option<String>,
    contexts: Option<Value>,
    near: Option<Near>,
    pattern: Option<Pattern>,
}

#[derive(Debug, Clone)]
struct Pattern {
    flags: Flags,
    states: u32,
}

/// What somebody has typed.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Typed {
    Text(String),
    Regex(String),
}

fn illegal(reason: impl Into<String>) -> Problem {
    Problem::bad("illegal_argument_exception", reason)
}

/// An option `name` of `what` could not be read.
fn unread(what: &str, name: &str, why: Error) -> Error {
    let reason = format!("[{what}] failed to parse field [{name}]");
    Problem::bad("x_content_parse_exception", reason).because(problem_of(why)).into()
}

fn not_for(what: &str, name: &str, value: &Value) -> Error {
    let found = token(value);
    x_content(format!("[{what}] {name} doesn't support values of type: {found}"))
}

impl Completion {
    pub fn parse(options: &Map<String, Value>) -> Result<Self> {
        let mut completion = Self { size: 5, ..Self::default() };
        for (name, value) in options {
            let unread = |why: Error| unread("completion", name, why);
            let not_for = || Err(not_for("completion", name, value));
            match (name.as_str(), value) {
                ("field", Value::String(field)) => completion.field = field.clone(),
                ("analyzer", Value::String(analyzer)) => completion.analyzer = Some(analyzer.clone()),
                ("size", Value::Number(_) | Value::String(_)) => {
                    let size = int(name, value).map_err(unread)?;
                    completion.size = match usize::try_from(size) {
                        Ok(1..=MOST) => size as usize,
                        Ok(1..) => {
                            let reason = format!("[size] of completion suggestions must be at most [{MOST}]");
                            return Err(illegal(reason).into());
                        }
                        _ => return Err(unread(illegal("size must be positive").into())),
                    };
                }
                // How many to keep of each shard. All that count are kept.
                ("shard_size", Value::Number(_) | Value::String(_)) => {
                    let size = int(name, value).map_err(unread)?;
                    if size < 1 {
                        return Err(refused(format!("ShardSize must be positive but was: {size}")));
                    }
                }
                ("skip_duplicates", Value::Bool(_) | Value::String(_)) => {
                    completion.once = flag(name, value).map_err(unread)?;
                }
                ("contexts", Value::Object(_)) => completion.contexts = Some(value.clone()),
                ("fuzzy", Value::Bool(wanted)) => {
                    completion.near = wanted.then(Near::default);
                }
                ("fuzzy", Value::Object(options)) => {
                    completion.near = Some(Near::parse(options).map_err(unread)?);
                }
                ("regex", Value::Object(options)) => {
                    completion.pattern = Some(Pattern::parse(options).map_err(unread)?);
                }
                (
                    "field" | "analyzer" | "size" | "shard_size" | "skip_duplicates" | "contexts" | "fuzzy"
                    | "regex",
                    _,
                ) => return not_for(),
                _ => return Err(x_content(format!("[completion] unknown field [{name}]"))),
            }
        }
        match completion.field.is_empty() {
            true => super::no_field(),
            false => Ok(completion),
        }
    }

    /// The best of what several indexes suggest, each with its number.
    pub fn best(&self, mut texts: Vec<(usize, Text)>) -> Vec<(usize, Text)> {
        texts.sort_by(|(at, a), (other, b)| {
            let place = |at: &usize, text: &Text| (*at, text.split, text.doc);
            let order = b.score.total_cmp(&a.score).then_with(|| a.text.cmp(&b.text));
            order.then_with(|| place(at, a).cmp(&place(other, b)))
        });
        if self.once {
            let mut known = HashSet::new();
            texts.retain(|(_, text)| known.insert(text.text.clone()));
        }
        texts.truncate(self.size);
        texts
    }

    /// Finds out what is asked for in an index.
    pub fn plan(&self, typed: &Typed, builder: &QueryBuilder) -> Result<Planned> {
        let mapper = builder.mapper();
        let name = &self.field;
        let Some(field) = mapper.completion(name) else {
            let is_known = mapper.mapped(name).is_some() || mapper.field(name).is_some();
            return Err(refused(match is_known || mapper.special(name).is_some() {
                true => format!("Field [{name}] is not a completion suggest field"),
                false => format!("no mapping found for field [{name}]"),
            }));
        };
        let analyzer = self.analyzer.as_ref().map(|name| {
            mapper.analyzer(name).map_err(|_| refused(format!("analyzer [{name}] doesn't exists")))
        });
        let analyzer = analyzer.transpose()?;
        let begins = match typed {
            Typed::Regex(_) if self.near.is_some() => {
                return Err(refused("can not use 'fuzzy' options with 'regex"));
            }
            Typed::Regex(pattern) if pattern.is_empty() => Begins::With(Vec::new()),
            Typed::Regex(pattern) => {
                Begins::Matching(self.pattern.clone().unwrap_or_default().build(pattern)?)
            }
            Typed::Text(text) => {
                let rows = field.typed(text, analyzer.as_ref())?;
                match self.near {
                    Some(_) if rows.len() > MOST_ROWS_NEARBY => {
                        return Err(refused(format!(
                            "[fuzzy] takes texts that can be read in at most {MOST_ROWS_NEARBY} ways"
                        )));
                    }
                    Some(near) => Begins::Like(Like::new(&rows, near)),
                    None => Begins::With(rows),
                }
            }
        };
        let contexts = contexts::asked(name, &field.options, self.contexts.as_ref())?;
        Ok(Planned { field: field.clone(), begins, contexts, size: self.size, once: self.once })
    }
}

impl Default for Near {
    fn default() -> Self {
        Self { edits: 1, swaps: true, least: 3, fixed: 1, letters: false }
    }
}

impl Near {
    fn parse(options: &Map<String, Value>) -> Result<Self> {
        let mut near = Self::default();
        for (name, value) in options {
            let count = |called: &str| {
                let count = int(name, value)?;
                usize::try_from(count)
                    .map_err(|_| Error::from(illegal(format!("{called} must not be negative"))))
            };
            let mut read = || -> Result<bool> {
                match name.as_str() {
                    // As the reference does, one edit is right for all.
                    "fuzziness" => {
                        near.edits = match Fuzziness::parse(Some(value))? {
                            Fuzziness::Exact => return Err(not_for("fuzzy", name, value)),
                            Fuzziness::Fixed(edits) => edits,
                            Fuzziness::Auto(..) => 1,
                        }
                    }
                    "transpositions" => near.swaps = flag(name, value)?,
                    "unicode_aware" => near.letters = flag(name, value)?,
                    "min_length" => near.least = count("fuzzyMinLength")?,
                    "prefix_length" => near.fixed = count("fuzzyPrefixLength")?,
                    // Nothing is determinized.
                    "max_determinized_states" => _ = count("maxDeterminizedStates")?,
                    _ => return Ok(false),
                }
                Ok(true)
            };
            if !read().map_err(|why| unread("fuzzy", name, why))? {
                return Err(x_content(format!("[fuzzy] unknown field [{name}]")));
            }
        }
        Ok(near)
    }
}

impl Default for Pattern {
    fn default() -> Self {
        Self { flags: Flags::ALL, states: DEFAULT_STATES }
    }
}

impl Pattern {
    fn parse(options: &Map<String, Value>) -> Result<Self> {
        let mut pattern = Self::default();
        for (name, value) in options {
            let read = match name.as_str() {
                "flags" => Flags::parse(&java_text(value))
                    .map(|flags| pattern.flags = flags)
                    .map_err(|unknown| illegal(format!("Unknown regexp flag [{unknown}]")).into()),
                "max_determinized_states" => int(name, value).and_then(|states| {
                    let wrong = |_| illegal("maxDeterminizedStates must not be negative");
                    pattern.states = u32::try_from(states).map_err(wrong)?.min(MOST_STATES);
                    Ok(())
                }),
                "flags_value" => Err(illegal("[flags_value] is not supported yet").into()),
                _ => return Err(x_content(format!("[regex] unknown field [{name}]"))),
            };
            read.map_err(|why| unread("regex", name, why))?;
        }
        Ok(pattern)
    }

    fn build(&self, pattern: &str) -> Result<automaton::Matcher> {
        if pattern.chars().count() > LONGEST_PATTERN {
            let reason = format!("[regex] of completion suggestions takes at most {LONGEST_PATTERN} letters");
            return Err(refused(reason));
        }
        let mut effort = automaton::Effort::new(self.states);
        regexp::compile(pattern, self.flags, false, &mut effort).map_err(refused)
    }
}

/// What is asked for in an index.
pub(super) struct Planned {
    field: CompletionField,
    begins: Begins,
    contexts: Vec<Asked>,
    size: usize,
    once: bool,
}

/// A text that an index suggests, and where the document is.
#[derive(Debug, Clone)]
pub(crate) struct Text {
    pub text: String,
    pub score: f32,
    /// The number of the split, and the document in it.
    pub split: usize,
    pub doc: tantivy::DocAddress,
    /// The contexts asked for that it has, by name.
    pub contexts: Vec<(String, String)>,
}

impl Text {
    /// A suggestion with its document.
    pub fn show(self, hit: &Hit) -> Result<Value> {
        let mut shown = Map::from_iter([("text".to_string(), Value::String(self.text))]);
        if let Value::Object(hit) = serde_json::to_value(hit).map_err(Error::internal)? {
            shown.extend(hit);
        }
        if !self.contexts.is_empty() {
            let mut contexts = Map::new();
            for (name, value) in self.contexts {
                let values = contexts.entry(name).or_insert_with(|| Value::Array(Vec::new()));
                values.as_array_mut().into_iter().for_each(|values| values.push(value.clone().into()));
            }
            shown.insert("contexts".into(), Value::Object(contexts));
        }
        Ok(Value::Object(shown))
    }
}

impl Planned {
    /// Looks into every split. Call from a blocking thread.
    pub fn run(&self, searchers: &[Searcher], pool: &ThreadPool) -> Result<Vec<Text>> {
        let schema = searchers.first().map(Searcher::schema);
        let Some(called) = schema.map(|schema| schema.get_field_name(self.field.field)) else {
            return Ok(Vec::new());
        };
        let readers: Vec<(usize, u32, &tantivy::SegmentReader)> = searchers
            .iter()
            .enumerate()
            .flat_map(|(split, searcher)| {
                searcher.segment_readers().iter().zip(0..).map(move |(reader, ord)| (split, ord, reader))
            })
            .collect();
        let effort = Effort::default();
        let open = |(split, ord, reader): (usize, u32, _)| {
            self.open(called, &searchers[split], reader, &effort)
                .map(|opened| opened.map(|(segment, found)| ((split, ord), segment, found)))
        };
        let opened: Vec<_> = pool.install(|| readers.into_par_iter().map(open).collect::<Result<_>>())?;
        let mut places = Vec::new();
        let mut segments = Vec::new();
        let mut runs: Vec<Run> = Vec::new();
        let mut heads: Vec<Head> = Vec::new();
        for (place, segment, found) in opened.into_iter().flatten() {
            for (run, head) in found {
                heads.extend(head.map(|head| head.of(segments.len(), runs.len())));
                runs.push(run);
            }
            places.push(place);
            segments.push(segment);
        }
        let chosen = heaviest(&segments, runs, heads, self.size, self.once)?;
        let found = |chosen: Chosen| {
            let Chosen { text, score, place: (segment, doc), contexts } = chosen;
            let (split, ord) = places[segment];
            let named = |(place, value): (u8, String)| {
                (self.field.options.contexts[usize::from(place)].name.clone(), value)
            };
            let contexts = contexts.into_iter().map(named).collect();
            Text { text, score, split, doc: tantivy::DocAddress::new(ord, doc), contexts }
        };
        Ok(chosen.into_iter().map(found).collect())
    }

    /// What a segment has that is wanted, one run for each context.
    #[allow(clippy::type_complexity)]
    fn open<'a>(
        &self,
        called: &str,
        searcher: &'a Searcher,
        reader: &'a tantivy::SegmentReader,
        effort: &Effort,
    ) -> Result<Option<(Segment<'a>, Vec<(Run, Option<Head>)>)>> {
        let id = reader.segment_id().uuid_string();
        let Some(weights) = Weights::open(searcher.index().directory(), &id, called)? else {
            return Ok(None);
        };
        let index = reader.inverted_index(self.field.field).map_err(|e| Error::Index(e.to_string()))?;
        let segment = Segment { reader, index, weights };
        let terms = Terms(segment.index.terms());
        if terms.0.num_terms() as u64 != segment.weights.num_terms() {
            return Err(Error::Index(format!(
                "the weights of [{}] are not those of its terms",
                self.field.name
            )));
        }
        let within = match self.contexts.is_empty() {
            true => vec![None],
            false => contexts::found(&self.contexts, terms, effort)?.into_iter().map(Some).collect(),
        };
        let mut runs = Vec::new();
        for within in within {
            let start = within.as_ref().map_or(&[][..], |within| &within.start);
            let mut stretches = self.begins.stretches(start, terms, effort)?;
            if stretches.is_empty() {
                continue;
            }
            let boost = within.as_ref().map_or(0, |within| within.boost);
            stretches.iter_mut().for_each(|some| some.boost = some.boost.saturating_add(boost));
            let mut run = Run::new(&segment, within, stretches)?;
            let head = run.head(&segment)?;
            runs.push((run, head));
        }
        Ok(Some((segment, runs)))
    }
}
