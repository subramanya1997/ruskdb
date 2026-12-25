//! What a phrase may have been meant as.
//!
//! Each word may stand for itself or for one that is like it. Of all the
//! phrases these make, the most likely ones are found: those whose words are
//! most like the ones given, and follow one another most often in the
//! index. This is a noisy channel in front of a language model of words,
//! pairs and triples of words.

use std::collections::BTreeMap;

use ruskdb_common::{Error, Result, java_text};
use serde_json::Value;

use super::dictionary::Dictionary;
use super::spelling::Spelling;
use crate::request::parse::{flag, float, int, object, parsing, x_content};

/// Refuses requests that would have to weigh more phrases than this.
const MOST_WEIGHED: usize = 20_000_000;

/// How likely a word is when it has not been seen after the ones before it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Smoothing {
    /// As likely as after fewer words, less a discount.
    Backoff(f64),
    /// As if every phrase had been seen this many times more.
    Added(f64),
    /// A mix of how likely it is after two words, after one and alone.
    Mixed { three: f64, two: f64, one: f64 },
}

/// Where words like the given ones come from.
#[derive(Debug, Clone, Default)]
pub(super) struct Source {
    pub spelling: Spelling,
    /// Analyzers that a word goes through before it is looked up, and those
    /// that are found.
    pub before: Option<String>,
    pub after: Option<String>,
}

/// Phrases found in an index, unless more are asked for.
const KEPT: usize = 5;

#[derive(Debug, Clone)]
pub(super) struct Phrase {
    pub field: String,
    pub analyzer: Option<String>,
    pub sources: Vec<Source>,
    pub size: usize,
    /// How many phrases to find in an index, and words like each. If not
    /// given, at least [`KEPT`].
    kept: Option<usize>,
    /// How many words that follow each other are looked at together. If not
    /// given, as many as the analyzer of the field joins.
    pub together: Option<usize>,
    /// Whether phrases that the analyzer makes are no words.
    pub only_words: bool,
    /// Phrases with as many words as this or more get no suggestions.
    pub limit: usize,
    /// How likely it is that a word of the index was not meant.
    likelihood: f64,
    /// How much more likely than the phrase itself a suggestion has to be.
    confidence: f64,
    /// How many words may be wrong. Below 1, a share of them.
    errors: f32,
    separator: String,
    marks: Option<(String, String)>,
    smoothing: Smoothing,
}

impl Default for Phrase {
    fn default() -> Self {
        Self {
            field: String::new(),
            analyzer: None,
            sources: Vec::new(),
            size: 5,
            kept: None,
            together: None,
            only_words: true,
            limit: 10,
            likelihood: 0.95,
            confidence: 1.0,
            errors: 0.5,
            separator: " ".into(),
            marks: None,
            smoothing: Smoothing::Backoff(0.4),
        }
    }
}

/// A phrase that may have been meant.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Meant {
    pub text: String,
    pub marked: Option<String>,
    pub score: f64,
}

/// A word that may stand in some place of the phrase.
struct Choice {
    text: String,
    /// How likely it is to have become the given one.
    channel: f64,
    /// How often it occurs in the field it comes from.
    frequency: u64,
}

impl Source {
    fn parse(value: &Value) -> Result<Self> {
        let mut source = Self::default();
        for (name, value) in object("direct_generator", value)? {
            match name.as_str() {
                "pre_filter" => source.before = Some(java_text(value)),
                "post_filter" => source.after = Some(java_text(value)),
                _ => match source.spelling.set(name, value) {
                    Ok(true) => {}
                    Ok(false) => return Err(x_content(format!("[direct_generator] unknown field [{name}]"))),
                    Err(error) => {
                        let failed = format!("[direct_generator] failed to parse field [{name}]");
                        return Err(match (x_content(failed), error) {
                            (Error::Problem(failed), Error::Problem(cause)) => failed.because(*cause).into(),
                            (_, error) => error,
                        });
                    }
                },
            }
        }
        match source.spelling.field.is_empty() {
            true => Err(Error::invalid("Required [field]")),
            false => Ok(source),
        }
    }

    /// The same words that a field holds are the ones to correct.
    pub fn of(field: &str) -> Self {
        let mut source = Self::default();
        source.spelling.field = field.to_string();
        source
    }
}

impl Smoothing {
    fn parse(value: &Value) -> Result<Self> {
        let mut smoothing = Self::Backoff(0.4);
        let kinds = object("smoothing", value)?;
        if kinds.len() > 1 {
            return Err(Error::invalid("suggester[phrase][smoothing] takes one way of smoothing"));
        }
        for (kind, options) in kinds {
            let known: &[(&str, f32)] = match kind.as_str() {
                "stupid_backoff" => &[("discount", 0.4)],
                "laplace" => &[("alpha", 0.5)],
                "linear" => &[("trigram_lambda", 0.0), ("bigram_lambda", 0.0), ("unigram_lambda", 0.0)],
                _ => {
                    let reason = format!("suggester[phrase] doesn't support object field [{kind}]");
                    return Err(Error::invalid(reason));
                }
            };
            let options = object(kind, options)?;
            if let Some(name) = options.keys().find(|name| known.iter().all(|(known, _)| name != known)) {
                let reason = format!("suggester[phrase][smoothing][{kind}] doesn't support field [{name}]");
                return Err(parsing(reason));
            }
            let mut given = Vec::with_capacity(known.len());
            for (name, default) in known {
                let number = options.get(*name).map_or(Ok(*default), |value| float(name, value))?;
                if number.is_nan() || number < 0.0 {
                    return Err(Error::invalid(format!("[{name}] must not be negative")));
                }
                given.push(f64::from(number));
            }
            smoothing = match given[..] {
                [three, two, one] if (three + two + one - 1.0).abs() < 0.001 => {
                    Self::Mixed { three, two, one }
                }
                [_, _, _] => return Err(Error::invalid("linear smoothing lambdas must sum to 1")),
                [discount] if kind == "stupid_backoff" => Self::Backoff(discount),
                _ => Self::Added(given[0]),
            };
        }
        Ok(smoothing)
    }
}

impl Phrase {
    /// Takes an option, unless it is not one of these.
    pub fn set(&mut self, name: &str, value: &Value) -> Result<bool> {
        let positive = |what: &str| match float(name, value)? {
            n if n > 0.0 => Ok(n),
            _ => Err(Error::invalid(format!("{what} must be > 0.0"))),
        };
        let count = |reason: &str| match int(name, value)? {
            n if n >= 1 => Ok(n as usize),
            _ => Err(Error::invalid(reason)),
        };
        match (name, value) {
            ("direct_generator", Value::Array(sources)) => {
                self.sources = sources.iter().map(Source::parse).collect::<Result<_>>()?;
            }
            (_, Value::Array(_)) => {
                let reason = format!("suggester[phrase]  doesn't support array field [{name}]");
                return Err(parsing(reason));
            }
            ("smoothing", Value::Object(_)) => self.smoothing = Smoothing::parse(value)?,
            ("highlight", Value::Object(options)) => {
                let mut marks = [None, None];
                for (name, value) in options {
                    match name.as_str() {
                        "pre_tag" => marks[0] = Some(java_text(value)),
                        "post_tag" => marks[1] = Some(java_text(value)),
                        _ => {
                            let reason =
                                format!("suggester[phrase][highlight] doesn't support field [{name}]");
                            return Err(parsing(reason));
                        }
                    }
                }
                self.marks = match marks {
                    [Some(before), Some(after)] => Some((before, after)),
                    [None, None] => None,
                    _ => {
                        return Err(Error::invalid(
                            "Pre and post tag must both be null or both not be null.",
                        ));
                    }
                };
            }
            ("collate", Value::Object(_)) => {
                return Err(Error::invalid("[collate] of phrase suggestions is not supported yet"));
            }
            (_, Value::Object(_)) => {
                return Err(Error::invalid(format!(
                    "suggester[phrase] doesn't support object field [{name}]"
                )));
            }
            ("field", _) => self.field = java_text(value),
            ("analyzer", _) => self.analyzer = Some(java_text(value)),
            ("separator", _) => self.separator = java_text(value),
            ("size", _) => self.size = count("size must be positive")?,
            ("shard_size", _) => {
                self.kept = Some(count(&format!("ShardSize must be positive but was: {value}"))?);
            }
            ("gram_size", _) => self.together = Some(count("gramSize must be >= 1")?),
            ("token_limit", _) => self.limit = count("token_limit must be >= 1")?,
            ("force_unigrams", _) => self.only_words = flag(name, value)?,
            ("max_errors", _) => self.errors = positive("max_error")?,
            ("real_word_error_likelihood", _) => {
                self.likelihood = f64::from(positive("real_word_error_likelihood")?);
            }
            ("confidence", _) => match float(name, value)? {
                n if n >= 0.0 => self.confidence = f64::from(n),
                _ => return Err(Error::invalid("confidence must be >= 0.0")),
            },
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn kept(&self) -> usize {
        self.kept.unwrap_or(self.size.max(KEPT))
    }

    /// The phrases that `words` may have been meant as, best first, and the
    /// score they had to exceed.
    pub fn meant(
        &self,
        words: &[String],
        together: usize,
        field: &Dictionary<'_>,
        sources: &[Origin<'_>],
    ) -> Result<(Vec<Meant>, f64)> {
        if words.is_empty() || words.len() >= self.limit || sources.is_empty() {
            return Ok((Vec::new(), 0.0));
        }
        let choices =
            words.iter().map(|word| self.choices(word, field, sources)).collect::<Result<Vec<_>>>()?;
        let wrong = match self.errors {
            share if share < 1.0 => (share * words.len() as f32).round() as usize,
            number => number as usize,
        };
        let wrong = wrong.clamp(1, words.len());
        let together = together.min(3);
        let most = choices.iter().map(Vec::len).max().unwrap_or(1);
        let weighed =
            (words.len() * wrong * self.kept()).saturating_mul(most.saturating_pow(together as u32));
        if weighed > MOST_WEIGHED {
            return Err(Error::invalid(
                "[phrase] would have to weigh too many phrases: lower [max_errors], [shard_size], [gram_size], \
                 or the [size] of [direct_generator]",
            ));
        }
        let model = Model::new(field, self.smoothing, &self.separator);
        let given = vec![0; words.len()];
        let mut least = 0.0;
        if self.confidence > 0.0 {
            let mut score = 0.0;
            for at in 0..words.len() {
                score += model.step(&choices, &given[..=at], together)?;
            }
            least = score.exp() * self.confidence;
        }
        let found = best(&choices, wrong, self.kept(), together, &model)?;
        let meant = found.into_iter().map(|(score, path)| (score.exp(), path));
        let meant = meant.filter(|(score, _)| *score > least).map(|(score, path)| {
            let chosen: Vec<(&str, bool)> = path
                .iter()
                .zip(&choices)
                .map(|(&choice, choices)| (choices[choice].text.as_str(), choice > 0))
                .collect();
            let marked = self.marks.as_ref().map(|marks| marked(&chosen, marks));
            let words: Vec<&str> = chosen.into_iter().map(|(word, _)| word).collect();
            Meant { text: words.join(" "), marked, score }
        });
        Ok((meant.collect(), least))
    }

    /// The word itself, and then those like it.
    fn choices(&self, word: &str, field: &Dictionary<'_>, sources: &[Origin<'_>]) -> Result<Vec<Choice>> {
        // The field may have no single words.
        let words = sources.first().map_or(field, |origin| origin.dictionary);
        let given =
            Choice { text: word.to_string(), channel: self.likelihood, frequency: words.frequency(&[word])? };
        // Those from several sources are weighed by how common and alike they are.
        let mut others: Vec<(f64, Choice)> = Vec::new();
        for origin in sources {
            let looked_up = origin.before.as_ref().map(|filter| filter(word));
            let looked_up = looked_up.as_deref().unwrap_or(word);
            let similar = origin.source.spelling.similar(origin.dictionary, looked_up)?;
            for similar in similar.into_iter().take(origin.source.spelling.size) {
                let text = match &origin.after {
                    Some(filter) => filter(&similar.text),
                    None => similar.text.clone(),
                };
                if text == word || text.is_empty() || others.iter().any(|(_, other)| other.text == text) {
                    continue;
                }
                let alike = f64::from(similar.score);
                let frequency = origin.dictionary.frequency(&[&similar.text])?;
                // How alike words are says nothing about what a filter made of them.
                let channel = if text == similar.text { alike } else { self.likelihood };
                others.push((alike * (frequency + 1) as f64, Choice { text, channel, frequency }));
            }
        }
        others.sort_by(|(a, _), (b, _)| b.total_cmp(a));
        others.truncate(self.kept());
        let mut others: Vec<Choice> = others.into_iter().map(|(_, choice)| choice).collect();
        others.insert(0, given);
        Ok(others)
    }
}

/// A source with the words it takes from, and what its filters do.
pub(super) struct Origin<'a> {
    pub source: &'a Source,
    pub dictionary: &'a Dictionary<'a>,
    pub before: Option<Filter<'a>>,
    pub after: Option<Filter<'a>>,
}

pub(super) type Filter<'a> = Box<dyn Fn(&str) -> String + 'a>;

/// How likely words are, alone and after others.
struct Model<'a> {
    dictionary: &'a Dictionary<'a>,
    smoothing: Smoothing,
    separator: &'a str,
    /// Words of the field in all documents, and how many different ones.
    all: f64,
    different: f64,
}

/// Keeps the share of a word that never occurs from being a division by
/// zero.
const HARDLY: f64 = 1e-11;

impl<'a> Model<'a> {
    fn new(dictionary: &'a Dictionary<'a>, smoothing: Smoothing, separator: &'a str) -> Self {
        let (all, different) = dictionary.size();
        Self { dictionary, smoothing, separator, all: all as f64, different: (different as f64).max(1.0) }
    }

    /// How often words follow each other.
    fn seen(&self, words: &[&str]) -> Result<f64> {
        let seen = match self.dictionary.joins_words() && self.separator == " " {
            true => self.dictionary.frequency(words)?,
            // The index may hold them joined.
            false => self.dictionary.frequency(&[&words.join(self.separator)])?,
        };
        Ok(seen as f64)
    }

    fn alone(&self, word: &str) -> Result<f64> {
        let more = match self.smoothing {
            Smoothing::Added(more) => more,
            _ => 1.0,
        };
        let frequency = self.dictionary.frequency(&[word])? as f64;
        Ok((more + frequency) / (self.all + more * self.different).max(HARDLY))
    }

    /// How much the last word of a path adds to its score.
    fn step(&self, choices: &[Vec<Choice>], path: &[usize], together: usize) -> Result<f64> {
        let at = path.len() - 1;
        let choice = |back: usize| &choices[at - back][path[at - back]];
        let word = choice(0);
        let likely = match (at + 1).min(together) {
            1 => self.alone(&word.text)?,
            2 => self.after_one(&word.text, choice(1))?,
            _ => self.after_two(&word.text, choice(1), choice(2))?,
        };
        Ok((word.channel * likely).log10())
    }

    fn after_one(&self, word: &str, before: &Choice) -> Result<f64> {
        let seen = self.seen(&[&before.text, word])?;
        let frequency = before.frequency as f64;
        Ok(match self.smoothing {
            Smoothing::Backoff(discount) if seen < 1.0 => discount * self.alone(word)?,
            Smoothing::Backoff(_) => seen / (frequency + HARDLY),
            Smoothing::Added(more) => (more + seen) / (frequency + more * self.different),
            Smoothing::Mixed { two, one, .. } => two * seen / (0.5 + frequency) + one * self.alone(word)?,
        })
    }

    fn after_two(&self, word: &str, before: &Choice, first: &Choice) -> Result<f64> {
        let three = || self.seen(&[&first.text, &before.text, word]);
        let two = self.seen(&[&before.text, word])?;
        Ok(match self.smoothing {
            Smoothing::Backoff(discount) if two < 1.0 => discount * self.alone(word)?,
            Smoothing::Backoff(discount) => match three()? {
                seen if seen < 1.0 => discount * two / (before.frequency as f64 + HARDLY),
                seen => seen / (two + HARDLY),
            },
            Smoothing::Added(more) => (more + three()?) / (two + more * self.different),
            Smoothing::Mixed { three: share, .. } => {
                let pair = self.seen(&[&first.text, &before.text])?;
                share * three()? / (1.0 + pair) + self.after_one(word, before)?
            }
        })
    }
}

/// The path of a phrase through the choices for each word, with its score.
type Path = (f64, Vec<usize>);

/// The `kept` best phrases with at most `wrong` words changed. A word is
/// judged by those just before it, so of all beginnings that end in the same
/// words only the best can be part of these.
fn best(
    choices: &[Vec<Choice>],
    wrong: usize,
    kept: usize,
    together: usize,
    model: &Model<'_>,
) -> Result<Vec<Path>> {
    // Where each choice stands in the order of texts, which breaks ties.
    let places: Vec<Vec<usize>> = choices
        .iter()
        .map(|choices| {
            let smaller = |text: &str| choices.iter().filter(|other| other.text.as_str() < text).count();
            choices.iter().map(|choice| smaller(&choice.text)).collect()
        })
        .collect();
    let compare = |a: &Path, b: &Path| {
        let order = |path: &Path| -> Vec<usize> { path.1.iter().zip(&places).map(|(c, p)| p[*c]).collect() };
        b.0.total_cmp(&a.0).then_with(|| order(a).cmp(&order(b)))
    };
    // Beginnings by how many words they changed and what they end in.
    let mut paths: BTreeMap<(usize, Vec<usize>), Vec<Path>> = BTreeMap::new();
    paths.insert((0, Vec::new()), vec![(0.0, Vec::new())]);
    for (at, here) in choices.iter().enumerate() {
        let mut longer: BTreeMap<(usize, Vec<usize>), Vec<Path>> = BTreeMap::new();
        for ((changed, _), beginnings) in &paths {
            let left = if *changed < wrong { here.len() } else { 1 };
            for choice in 0..left {
                // All of these end in the same words.
                let mut path = beginnings[0].1.clone();
                path.push(choice);
                let step = model.step(choices, &path, together)?;
                let end = path[(at + 2).saturating_sub(together.max(1)).min(at + 1)..].to_vec();
                let same = longer.entry((changed + usize::from(choice > 0), end)).or_default();
                same.extend(beginnings.iter().map(|(score, beginning)| {
                    (score + step, beginning.iter().copied().chain([choice]).collect())
                }));
            }
        }
        for same in longer.values_mut() {
            same.sort_by(compare);
            same.truncate(kept);
        }
        paths = longer;
    }
    let mut all: Vec<Path> = paths.into_values().flatten().collect();
    all.sort_by(compare);
    all.truncate(kept);
    Ok(all)
}

/// The phrase with marks around the words that were changed, those next to
/// each other together.
fn marked(words: &[(&str, bool)], (before, after): &(String, String)) -> String {
    let runs = words.chunk_by(|a, b| a.1 == b.1).map(|run| {
        let text: Vec<&str> = run.iter().map(|(word, _)| *word).collect();
        match run[0].1 {
            true => format!("{before}{}{after}", text.join(" ")),
            false => text.join(" "),
        }
    });
    runs.collect::<Vec<_>>().join(" ")
}
