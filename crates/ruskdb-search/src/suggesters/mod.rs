//! The `suggest` section of a search: words and phrases of an index that a
//! text may have been meant as.

mod dictionary;
mod likeness;
mod phrase;
mod spelling;

use std::collections::HashMap;

use rayon::ThreadPool;
use ruskdb_analysis::{Analyzer, Expansion};
use ruskdb_common::{Error, FieldType, Problem, Result, java_text};
use serde_json::{Map, Value, json};
use tantivy::Searcher;
use tantivy::schema::Field;

use self::dictionary::Dictionary;
use self::phrase::{Filter, Origin, Phrase, Source};
use self::spelling::{Order, Similar, Spelling};
use crate::query::{QueryBuilder, Span};
use crate::request::parse::{int, parsing};

/// Words that all texts of a request may have together. Each is looked up in
/// every segment.
const MAX_WORDS: usize = 250;
/// Suggestions kept for each word until those of all indexes are known.
const KEPT: usize = 100;

#[derive(Debug, Clone, Default)]
pub struct SuggestRequest {
    sections: Vec<Section>,
}

#[derive(Debug, Clone)]
struct Section {
    name: String,
    text: Option<String>,
    kind: Kind,
}

#[derive(Debug, Clone)]
enum Kind {
    Term { spelling: Spelling, analyzer: Option<String> },
    Phrase(Box<Phrase>),
}

impl SuggestRequest {
    pub fn from_json(value: &Value) -> Result<Self> {
        let sections = value.as_object().ok_or_else(|| Error::invalid("[suggest] has to be an object"))?;
        let mut shared = None;
        let mut request = Self::default();
        for (name, value) in sections {
            match value {
                Value::Object(options) => request.sections.push(Section::parse(name, options)?),
                Value::Array(_) => return Err(parsing(format!("[suggest] does not support [{name}]"))),
                text if name == "text" => shared = Some(java_text(text)),
                _ => return Err(Error::invalid(format!("[suggest] does not support [{name}]"))),
            }
        }
        for section in &mut request.sections {
            section.text = section.text.take().or_else(|| shared.clone());
        }
        Ok(request)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.sections.is_empty()
    }
}

impl Section {
    fn parse(name: &str, options: &Map<String, Value>) -> Result<Self> {
        let mut text = None;
        let mut kind = None;
        for (option, value) in options {
            match (option.as_str(), value) {
                ("text" | "prefix" | "regex", value) if !value.is_object() && !value.is_array() => {
                    text = Some(java_text(value));
                }
                (_, Value::Object(_)) if kind.is_some() => {
                    return Err(parsing(format!("suggestion [{name}] is of more than one type")));
                }
                ("term", Value::Object(options)) => kind = Some(Kind::term(options)?),
                ("phrase", Value::Object(options)) => kind = Some(Kind::phrase(options)?),
                ("completion", Value::Object(_)) => {
                    return Err(Error::invalid("[completion] suggestions are not supported yet"));
                }
                (_, Value::Object(_)) => {
                    let reason = format!("unknown field [{option}]");
                    return Err(Problem::bad("named_object_not_found_exception", reason).into());
                }
                _ => return Err(parsing(format!("suggestion does not support [{option}]"))),
            }
        }
        match kind {
            Some(kind) => Ok(Self { name: name.to_string(), text, kind }),
            None => Err(Problem::bad("parse_exception", "missing suggestion object").into()),
        }
    }
}

/// Something that does not work out with an index.
fn refused(reason: impl Into<String>) -> Error {
    Problem::bad("illegal_argument_exception", reason).into()
}

fn no_field<T>() -> Result<T> {
    Err(Problem::bad("parse_exception", "the required field option [field] is missing").into())
}

impl Kind {
    fn term(options: &Map<String, Value>) -> Result<Self> {
        let mut spelling = Spelling::default();
        let mut analyzer = None;
        for (name, value) in options {
            let known = match name.as_str() {
                "analyzer" => {
                    analyzer = Some(java_text(value));
                    true
                }
                // How many to keep of each shard. All that count are kept.
                "shard_size" => match int(name, value)? {
                    1.. => true,
                    n => return Err(Error::invalid(format!("ShardSize must be positive but was: {n}"))),
                },
                _ => !value.is_object() && !value.is_array() && spelling.set(name, value)?,
            };
            if !known {
                return Err(parsing(format!("suggester[term] doesn't support field [{name}]")));
            }
        }
        match spelling.field.is_empty() {
            true => no_field(),
            false => Ok(Self::Term { spelling, analyzer }),
        }
    }

    fn phrase(options: &Map<String, Value>) -> Result<Self> {
        let mut phrase = Phrase::default();
        for (name, value) in options {
            if !phrase.set(name, value)? {
                return Err(parsing(format!("suggester[phrase] doesn't support field [{name}]")));
            }
        }
        match phrase.field.is_empty() {
            true => no_field(),
            false => Ok(Self::Phrase(Box::new(phrase))),
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Term { .. } => "term",
            Self::Phrase(_) => "phrase",
        }
    }
}

/// What an index suggests for a word or a phrase.
#[derive(Debug, Clone)]
struct Entry {
    text: String,
    /// Where it is in the text given, in UTF-16 units.
    offset: usize,
    length: usize,
    options: Vec<Suggestion>,
    /// What suggestions had to exceed.
    least: f64,
}

#[derive(Debug, Clone)]
struct Suggestion {
    text: String,
    marked: Option<String>,
    score: f64,
    doc_freq: u64,
}

/// What an index suggests for each section of a request.
#[derive(Debug, Clone, Default)]
pub(crate) struct Suggested(Vec<Vec<Entry>>);

/// A request to be run on one index: its texts are taken apart, and it is
/// clear that everything it names is there.
pub(crate) struct Planned(Vec<Task>);

struct Task {
    kind: Kind,
    text: String,
    words: Vec<Word>,
    /// Where it looks. `None` if the field has no words.
    field: Option<Place>,
    sources: Vec<PlannedSource>,
    /// How many words are looked at together.
    together: usize,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Place {
    field: Field,
    phrases: Option<Expansion>,
}

struct PlannedSource {
    source: Source,
    place: Place,
    before: Option<Analyzer>,
    after: Option<Analyzer>,
}

struct Word {
    text: String,
    offset: usize,
    length: usize,
}

impl SuggestRequest {
    /// Finds out what a request is about in an index.
    pub(crate) fn plan(&self, builder: &QueryBuilder) -> Result<Planned> {
        let mut words = 0;
        let mut tasks = Vec::with_capacity(self.sections.len());
        for Section { text, kind, .. } in &self.sections {
            let text = text.clone().ok_or_else(|| refused("The required text option is missing"))?;
            let mapper = builder.mapper();
            let place = |name: &str| {
                let (field, kind) = mapper.field(name)?;
                let phrases = mapper.index_expansion(name);
                let place = Place { field, phrases };
                Some(matches!(kind, FieldType::Text | FieldType::Keyword).then_some(place))
            };
            let (name, analyzer) = match kind {
                Kind::Term { spelling, analyzer } => (&spelling.field, analyzer),
                Kind::Phrase(phrase) => (&phrase.field, &phrase.analyzer),
            };
            let field = place(name).ok_or_else(|| {
                refused(match mapper.level_around(mapper.own_name(name)) {
                    Some(level) if level.mapper.holder(name).is_some() => {
                        format!(
                            "suggesting words of nested objects, as [{name}] has them, is not supported yet"
                        )
                    }
                    _ => format!("no mapping found for field [{name}]"),
                })
            })?;
            let named = |analyzer: &Option<String>, what: &str| {
                let known = |name: &String| {
                    mapper.analyzer(name).map_err(|_| refused(format!("{what} [{name}] doesn't exists")))
                };
                analyzer.as_ref().map(known).transpose()
            };
            let analyzer = named(analyzer, "analyzer")?;
            let mut task =
                Task { kind: kind.clone(), text, words: Vec::new(), field, sources: Vec::new(), together: 1 };
            let mut only_words = false;
            if let Kind::Phrase(phrase) = kind {
                let joined = field.and_then(|place| place.phrases);
                let made = analyzer.as_ref().map_or(joined, Analyzer::expansion);
                if let Some(Expansion::Shingle { unigrams: false, .. }) = joined
                    && phrase.sources.is_empty()
                    && phrase.only_words
                {
                    return Err(refused(format!(
                        "The default candidate generator for phrase suggest can't operate on field: [{name}] \
                         since it doesn't emit unigrams. If this is intentional try to set the candidate \
                         generator field explicitly"
                    )));
                }
                if let Some(Expansion::Shingle { max, .. }) = made {
                    task.together = max;
                }
                if let (Some(Expansion::Shingle { .. }), false) = (made, phrase.only_words) {
                    return Err(refused(
                        "[force_unigrams] is not supported yet with an analyzer that joins words",
                    ));
                }
                if let Some(Expansion::Shingle { unigrams: false, .. }) = made {
                    return Err(refused("At least one unigram is required but all tokens were ngrams"));
                }
                only_words = phrase.only_words;
                task.together = phrase.together.unwrap_or(task.together);
                let own = [Source::of(name)];
                let sources = if phrase.sources.is_empty() { &own[..] } else { &phrase.sources[..] };
                for source in sources {
                    let before = named(&source.before, "Analyzer")?;
                    let after = named(&source.after, "Analyzer")?;
                    if let Some(Some(place)) = place(&source.spelling.field) {
                        task.sources.push(PlannedSource { source: source.clone(), place, before, after });
                    }
                }
            }
            task.words = split(builder, name, analyzer.as_ref(), &task.text, only_words);
            words += task.words.len();
            if words > MAX_WORDS {
                return Err(refused(format!("[suggest] takes texts of at most {MAX_WORDS} words")));
            }
            tasks.push(task);
        }
        Ok(Planned(tasks))
    }

    /// Puts together what the indexes suggest.
    pub(crate) fn finish(&self, found: Vec<Suggested>, typed: bool) -> Result<Value> {
        let mut answer = Map::new();
        let mut each: Vec<_> = found.into_iter().map(|Suggested(sections)| sections.into_iter()).collect();
        for Section { name, kind, .. } in &self.sections {
            let mut entries: Vec<Entry> = Vec::new();
            for (at, found) in each.iter_mut().filter_map(Iterator::next).enumerate() {
                match at {
                    0 => entries = found,
                    _ => join(&mut entries, found)?,
                }
            }
            let size = match kind {
                Kind::Term { spelling, .. } => spelling.size,
                Kind::Phrase(phrase) => phrase.size,
            };
            let entries = entries.into_iter().map(|mut entry| {
                entry.options.retain(|option| option.score > entry.least);
                kind.rank(&mut entry.options);
                entry.options.truncate(size);
                let options: Vec<Value> = entry.options.iter().map(|option| kind.show(option)).collect();
                json!({
                    "text": entry.text, "offset": entry.offset, "length": entry.length, "options": options,
                })
            });
            let name = if typed { format!("{}#{name}", kind.name()) } else { name.clone() };
            answer.insert(name, entries.collect());
        }
        Ok(Value::Object(answer))
    }
}

/// Adds what another index suggests for the same words. The more it is
/// found in, the more common a word is.
fn join(entries: &mut [Entry], others: Vec<Entry>) -> Result<()> {
    let same = |(a, b): (&Entry, &Entry)| (&a.text, a.offset, a.length) == (&b.text, b.offset, b.length);
    if entries.len() != others.len() || !entries.iter().zip(&others).all(same) {
        return Err(Error::invalid(
            "[suggest] cannot be answered for indexes that take the same text apart in different ways",
        ));
    }
    for (entry, other) in entries.iter_mut().zip(others) {
        entry.least = entry.least.max(other.least);
        let mut known: HashMap<String, usize> =
            entry.options.iter().enumerate().map(|(at, option)| (option.text.clone(), at)).collect();
        for option in other.options {
            match known.get(&option.text) {
                Some(&at) => {
                    let known = &mut entry.options[at];
                    known.score = known.score.max(option.score);
                    known.doc_freq += option.doc_freq;
                }
                None => {
                    known.insert(option.text.clone(), entry.options.len());
                    entry.options.push(option);
                }
            }
        }
    }
    Ok(())
}

impl Kind {
    fn rank(&self, options: &mut [Suggestion]) {
        let order = match self {
            Self::Term { spelling, .. } => spelling.order,
            Self::Phrase(_) => Order::Score,
        };
        options.sort_by(|a, b| order.compare((a.score, a.doc_freq, &a.text), (b.score, b.doc_freq, &b.text)));
    }

    fn show(&self, option: &Suggestion) -> Value {
        let mut shown = Map::from_iter([("text".to_string(), json!(option.text))]);
        if let Some(marked) = &option.marked {
            shown.insert("highlighted".into(), json!(marked));
        }
        shown.insert("score".into(), json!(option.score as f32));
        if let Self::Term { .. } = self {
            shown.insert("freq".into(), json!(option.doc_freq));
        }
        Value::Object(shown)
    }
}

/// The words of a text, as the analyzer of a field or another makes them.
fn split(
    builder: &QueryBuilder,
    name: &str,
    analyzer: Option<&Analyzer>,
    text: &str,
    only_words: bool,
) -> Vec<Word> {
    // Up to where the text has been measured, in bytes and UTF-16 units.
    let mut measured = (0, 0);
    let mut units = |at: usize| {
        if at < measured.0 {
            measured = (0, 0);
        }
        measured.1 += text[measured.0..at].chars().map(char::len_utf16).sum::<usize>();
        measured.0 = at;
        measured.1
    };
    let words = builder.spans(name, analyzer, text);
    let words = words.into_iter().filter(|word| !(only_words && word.joined));
    let measure = |Span { text, range, .. }: Span| {
        let offset = units(range.start);
        Word { text, offset, length: units(range.end) - offset }
    };
    words.map(measure).collect()
}

impl Planned {
    /// Reads the splits of the index. Call from a blocking thread.
    pub(crate) fn run(&self, searchers: &[Searcher], pool: &ThreadPool) -> Result<Suggested> {
        let mut places: Vec<Place> = Vec::new();
        for task in &self.0 {
            for place in task.field.into_iter().chain(task.sources.iter().map(|source| source.place)) {
                if !places.contains(&place) {
                    places.push(place);
                }
            }
        }
        let open = |place: &Place| Dictionary::open(searchers, place.field, place.phrases, pool);
        let dictionaries = places.iter().map(open).collect::<Result<Vec<_>>>()?;
        let of = |place: Place| {
            let at = places.iter().position(|known| *known == place);
            at.map(|at| &dictionaries[at])
        };
        self.0.iter().map(|task| task.run(&of)).collect::<Result<_>>().map(Suggested)
    }
}

impl Task {
    fn run<'a>(&'a self, of: &dyn Fn(Place) -> Option<&'a Dictionary<'a>>) -> Result<Vec<Entry>> {
        let field = self.field.and_then(of);
        match &self.kind {
            Kind::Term { spelling, .. } => {
                let mut entries = Vec::with_capacity(self.words.len());
                for word in &self.words {
                    let mut similar = match field {
                        Some(dictionary) => spelling.similar(dictionary, &word.text)?,
                        None => Vec::new(),
                    };
                    similar.truncate(spelling.size.max(KEPT));
                    entries.push(word.entry(similar.into_iter().map(Suggestion::from).collect()));
                }
                Ok(entries)
            }
            Kind::Phrase(phrase) => {
                let mut sources = Vec::with_capacity(self.sources.len());
                for planned in &self.sources {
                    let filter = |analyzer: &'a Option<Analyzer>| {
                        analyzer.as_ref().map(|analyzer| -> Filter<'a> {
                            Box::new(|word| {
                                let mut words = analyzer.words(word).into_iter();
                                words.next().map(|word| word.text).unwrap_or_default()
                            })
                        })
                    };
                    let Some(dictionary) = of(planned.place) else { continue };
                    let (before, after) = (filter(&planned.before), filter(&planned.after));
                    sources.push(Origin { source: &planned.source, dictionary, before, after });
                }
                let words: Vec<String> = self.words.iter().map(|word| word.text.clone()).collect();
                let (meant, least) = match field {
                    Some(field) => phrase.meant(&words, self.together, field, &sources)?,
                    None => Default::default(),
                };
                let options = meant.into_iter().map(|meant| Suggestion {
                    text: meant.text,
                    marked: meant.marked,
                    score: meant.score,
                    doc_freq: 0,
                });
                let length = self.text.chars().map(char::len_utf16).sum();
                Ok(vec![Entry {
                    text: self.text.clone(),
                    offset: 0,
                    length,
                    options: options.collect(),
                    least,
                }])
            }
        }
    }
}

impl Word {
    fn entry(&self, options: Vec<Suggestion>) -> Entry {
        Entry { text: self.text.clone(), offset: self.offset, length: self.length, options, least: -1.0 }
    }
}

impl From<Similar> for Suggestion {
    fn from(similar: Similar) -> Self {
        let Similar { text, score, doc_freq } = similar;
        Self { text, marked: None, score: f64::from(score), doc_freq }
    }
}
