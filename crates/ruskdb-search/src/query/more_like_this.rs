//! Documents that share the most telling words of others, or of a text.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};

use ruskdb_analysis::{Analyzer, Piece};
use ruskdb_common::{Error, FieldType, Problem, Result};
use serde_json::{Map, Value};
use tantivy::query::{Bm25StatisticsProvider, BooleanQuery, EmptyQuery, EnableScoring, Occur, Query, Weight};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{Score, Searcher, Term};

use super::guarded::union;
use super::lookups::{ANY_INDEX, SOURCES};
use super::options::{Minimum, Options, failed_to_create, illegal, scalar_text, unreadable};
use super::term_level::set_of;
use super::{Building, Clauses, boosted, not_yet};
use crate::fetch::values_at;
use crate::term::CachedTermQuery;
use crate::together::Choice;

/// Different words looked at in all fields together, and at least in each:
/// those that the documents have most often.
const MAX_WORDS: usize = 20_000;
const MIN_WORDS: usize = 100;

/// The words of some documents, of which those are looked for that say most
/// about them: words they have often and others do not.
#[derive(Debug, Clone)]
pub(crate) struct TellingWords {
    /// By field, or together if any field will do.
    groups: Vec<Vec<Candidate>>,
    how: How,
    chosen: Choice<Vec<(Term, Score)>>,
}

#[derive(Debug, Clone)]
struct Candidate {
    /// One word in each field it may be in. The one counts that has it most.
    terms: Vec<Term>,
    /// How often the documents have it.
    times: u32,
}

#[derive(Debug, Clone)]
struct How {
    /// The words chosen of each group.
    most: usize,
    /// How many documents have to have a word, and may.
    held: (u64, u64),
    /// How many of the chosen words a document needs.
    minimum: Minimum,
    /// Words count for more the more they tell, by this much.
    boost: Score,
}

impl TellingWords {
    /// All that may be chosen.
    pub fn terms(&self) -> impl Iterator<Item = &Term> {
        self.groups.iter().flatten().flat_map(|candidate| &candidate.terms)
    }

    fn choose(&self, statistics: &dyn Bm25StatisticsProvider) -> tantivy::Result<Vec<(Term, Score)>> {
        let documents = statistics.total_num_docs()? as f64;
        let mut chosen: Vec<(Term, Score)> = Vec::new();
        for group in &self.groups {
            let mut each: Vec<(Term, Score)> = Vec::new();
            for Candidate { terms, times } in group {
                let mut best: Option<(&Term, u64)> = None;
                for term in terms {
                    let held = statistics.doc_freq(term)?;
                    if best.is_none_or(|(_, most)| held > most) {
                        best = Some((term, held));
                    }
                }
                let Some((term, held)) = best else { continue };
                let (least, most) = self.how.held;
                if held == 0 || held < least || held > most {
                    continue;
                }
                let rare = ((documents + 1.0) / (held as f64 + 1.0)).ln() + 1.0;
                each.push((term.clone(), (f64::from(*times) * rare) as Score));
            }
            let by_worth = |a: &(Term, Score), b: &(Term, Score)| -> Ordering {
                b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0))
            };
            each.sort_unstable_by(by_worth);
            each.truncate(self.how.most);
            let least = each.last().map_or(1.0, |(_, worth)| *worth);
            let worth =
                |worth: Score| if self.how.boost > 0.0 { self.how.boost * worth / least } else { 1.0 };
            chosen.extend(each.into_iter().map(|(term, of)| (term, worth(of))));
        }
        Ok(chosen)
    }

    fn query(&self, searcher: &Searcher) -> tantivy::Result<Box<dyn Query>> {
        let chosen = self.chosen.of(searcher, |segments| self.choose(segments.statistics()))?;
        let word = |(term, boost): &(Term, Score)| {
            let word = CachedTermQuery::boxed(term.clone(), IndexRecordOption::WithFreqs);
            (Occur::Should, boosted(word, *boost))
        };
        let clauses: Vec<_> = chosen.iter().map(word).collect();
        let required = self.how.minimum.required(clauses.len());
        Ok(match (clauses.len(), required) {
            (0, _) => Box::new(EmptyQuery),
            (all, required) if required > all => Box::new(EmptyQuery),
            (_, 0 | 1) => Box::new(BooleanQuery::new(clauses)),
            _ => Box::new(BooleanQuery::with_minimum_required_clauses(clauses, required)),
        })
    }
}

impl Query for TellingWords {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let searcher = match scoring {
            EnableScoring::Enabled { searcher, .. } => searcher,
            EnableScoring::Disabled { searcher_opt: Some(searcher), .. } => searcher,
            EnableScoring::Disabled { .. } => return EmptyQuery.weight(scoring),
        };
        self.query(searcher)?.weight(scoring)
    }
}

const OPTIONS: &[&str] = &[
    "fields",
    "like",
    "unlike",
    "max_query_terms",
    "min_term_freq",
    "min_doc_freq",
    "max_doc_freq",
    "min_word_length",
    "max_word_length",
    "stop_words",
    "analyzer",
    "minimum_should_match",
    "boost_terms",
    "include",
    "fail_on_unsupported_field",
];

/// Something to be like.
enum Liked<'a> {
    Text(String),
    Document(&'a Map<String, Value>),
}

impl Liked<'_> {
    /// Whether it is a document that is in no index.
    fn is_given(&self) -> bool {
        matches!(self, Self::Document(document) if document.contains_key("doc"))
    }
}

fn unparsed(why: String) -> Error {
    Problem::bad("parse_exception", format!("failed to parse More Like This item. {why}")).into()
}

fn read(value: Option<&Value>) -> Result<Vec<Liked<'_>>> {
    let items = match value {
        None => &[],
        Some(Value::Array(items)) => &items[..],
        Some(only) => std::slice::from_ref(only),
    };
    items.iter().map(read_one).collect()
}

fn read_one(item: &Value) -> Result<Liked<'_>> {
    let document = match item {
        Value::Object(document) => document,
        Value::Array(_) => {
            return Err(illegal("Content of 'like' parameter should either be a string or an object"));
        }
        text => return Ok(Liked::Text(scalar_text(text)?)),
    };
    let known = [
        "_index",
        "_id",
        "doc",
        "fields",
        "per_field_analyzer",
        "routing",
        "version",
        "version_type",
        SOURCES,
    ];
    if let Some(key) = document.keys().find(|key| !known.contains(&key.as_str())) {
        return Err(unparsed(format!("unknown field [{key}]")));
    }
    match (document.contains_key("_id"), document.contains_key("doc")) {
        (true, true) => Err(unparsed("either [id] or [doc] can be specified, but not both!".into())),
        (false, false) => Err(unparsed("neither [id] nor [doc] is specified!".into())),
        _ => Ok(Liked::Document(document)),
    }
}

#[derive(Clone)]
struct LikedField {
    name: String,
    field: Field,
    /// A value is one word.
    is_whole: bool,
}

/// The fields that a request names.
#[derive(Clone, Default)]
struct Asked {
    known: Vec<LikedField>,
    /// The first name, if there is no such field.
    unknown: Option<String>,
}

impl Asked {
    /// The one that texts are analyzed for, unless an analyzer is given.
    fn first(&self, is_analyzed: bool) -> Result<Option<&LikedField>> {
        match &self.unknown {
            Some(name) if !is_analyzed => Err(illegal(format!("No analyzer configured for field {name}"))),
            _ => Ok(self.known.first()),
        }
    }
}

/// Which words of a text count.
struct Counted {
    least_times: u32,
    lengths: (usize, usize),
    left_out: HashSet<String>,
}

impl Counted {
    fn has(&self, word: &str) -> bool {
        let (least, most) = self.lengths;
        let length = word.chars().count();
        length >= least && (most == 0 || length <= most) && !self.left_out.contains(word)
    }
}

/// How often there is each word.
type Tally = HashMap<String, u32>;

/// Those that are there often enough, no more than `most`.
fn often(tally: Tally, least: u32, most: usize) -> Vec<(String, u32)> {
    let mut words: Vec<_> = tally.into_iter().filter(|(_, times)| *times >= least).collect();
    words.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    words.truncate(most);
    words
}

impl Building<'_> {
    pub(super) fn more_like_this(&self, body: &Value) -> Result<Box<dyn Query>> {
        let options = Options::body("mlt", body)?;
        options.only(OPTIONS)?;
        let whole = |key: &str, default: i32| Ok::<_, Error>(options.whole(key)?.unwrap_or(default));
        let at_least = |key: &str, default: i32| Ok::<_, Error>(whole(key, default)?.max(0) as u32);
        let most = whole("max_query_terms", 25)?;
        if most <= 0 {
            return Err(illegal("requires 'maxQueryTerms' to be greater than 0"));
        }
        let left_out = match options.get("stop_words") {
            None => HashSet::new(),
            Some(Value::Array(words)) => words.iter().map(scalar_text).collect::<Result<_>>()?,
            Some(word) => HashSet::from([scalar_text(word)?]),
        };
        let counted = Counted {
            least_times: at_least("min_term_freq", 2)?,
            lengths: (at_least("min_word_length", 0)? as usize, at_least("max_word_length", 0)? as usize),
            left_out,
        };
        let spec = options.get("minimum_should_match").cloned().unwrap_or_else(|| "30%".into());
        let how = How {
            most: most as usize,
            held: (u64::from(at_least("min_doc_freq", 5)?), u64::from(at_least("max_doc_freq", i32::MAX)?)),
            minimum: Minimum::parse(Some(&spec))?.expect("there is one"),
            boost: options.float("boost_terms")?.unwrap_or(0.0).max(0.0),
        };
        let analyzer = self.named_analyzer(&options)?;
        let fails = options.flag("fail_on_unsupported_field", true)?;
        let asked = options.get("fields").map(|names| self.fields_named(names, fails)).transpose()?;
        let (like, unlike) = (read(options.get("like"))?, read(options.get("unlike"))?);
        if like.is_empty() {
            return Err(unreadable("more_like_this requires 'like' to be specified"));
        }
        let text = |item: &Liked<'_>| match item {
            Liked::Text(text) => Some(text.clone()),
            Liked::Document(_) => None,
        };
        // Texts are looked for where a query without a field looks, but
        // documents are like others in any field.
        let of_texts = match &asked {
            Some(asked) => asked.clone(),
            None if like.iter().chain(&unlike).all(|item| text(item).is_none()) => Asked::default(),
            None => self.default_likeable()?,
        };
        let everywhere = match asked.is_none() || like.iter().chain(&unlike).any(Liked::is_given) {
            true => self.likeable_fields()?,
            false => Vec::new(),
        };
        // A text is of no field, and is taken apart as for the first.
        let words_of_texts = |items: &[Liked<'_>]| -> Result<Tally> {
            let mut words = Tally::new();
            for typed in items.iter().filter_map(text) {
                if let Some(field) = of_texts.first(analyzer.is_some())? {
                    self.tally_text(field, &typed, analyzer.as_ref(), &counted, &mut words)?;
                }
            }
            Ok(words)
        };
        let words_of_documents = |items: &[Liked<'_>]| -> Result<BTreeMap<String, (Field, Tally)>> {
            let mut each: BTreeMap<String, (Field, Tally)> = BTreeMap::new();
            for item in items {
                let Liked::Document(document) = item else { continue };
                let own = document.get("fields").map(|names| self.fields_named(names, fails)).transpose()?;
                let fields = match (&own, &asked) {
                    (Some(own), _) => &own.known,
                    // One that is given is taken as it is.
                    (None, Some(asked)) if !item.is_given() => &asked.known,
                    (None, _) => &everywhere,
                };
                for field in fields {
                    let (_, words) =
                        each.entry(field.name.clone()).or_insert_with(|| (field.field, Tally::new()));
                    self.tally_document(field, document, analyzer.as_ref(), &counted, words)?;
                }
            }
            Ok(each)
        };
        let mut words = words_of_texts(&like)?;
        let mut liked = words_of_documents(&like)?;
        // Documents only say what others are not to be like.
        let mut unwanted = match like.iter().all(|item| text(item).is_some()) {
            true => BTreeMap::new(),
            false => words_of_documents(&unlike)?,
        };
        if let Some(first) = of_texts.known.first() {
            let (_, tally) =
                unwanted.entry(first.name.clone()).or_insert_with(|| (first.field, Tally::new()));
            tally.extend(words_of_texts(&unlike)?);
            words.retain(|word, _| !tally.contains_key(word));
        }
        for (name, (_, tally)) in &mut liked {
            if let Some((_, unwanted)) = unwanted.get(name) {
                tally.retain(|word, _| !unwanted.contains_key(word));
            }
        }

        let most_of_each = (MAX_WORDS / liked.len().max(1)).max(MIN_WORDS);
        if self.spent.is_to_mark {
            // Only a search knows which of them it chooses.
            let typed = often(words, counted.least_times, most_of_each);
            let mut each: BTreeMap<&str, HashSet<Term>> = BTreeMap::new();
            for field in &of_texts.known {
                let terms = typed.iter().map(|(word, _)| Term::from_field_text(field.field, word));
                each.entry(&field.name).or_default().extend(terms);
            }
            for (name, (field, tally)) in &liked {
                let held = often(tally.clone(), counted.least_times, most_of_each);
                let terms = held.iter().map(|(word, _)| Term::from_field_text(*field, word));
                each.entry(name).or_default().extend(terms);
            }
            let each = each.into_iter();
            let each = each.map(|(name, terms)| self.on(name, || None, set_of(terms.into_iter().collect())));
            return self.finish(&options, union(each.collect()));
        }
        let telling = |groups: Vec<Vec<Candidate>>| -> Result<Box<dyn Query>> {
            self.count(groups.iter().map(|group| group.len().min(how.most)).sum())?;
            Ok(match groups.iter().all(Vec::is_empty) {
                true => Box::new(EmptyQuery),
                false => Box::new(TellingWords { groups, how: how.clone(), chosen: self.splits().choice() }),
            })
        };
        let of_field = |(field, tally): (Field, Tally)| -> Vec<Candidate> {
            let words = often(tally, counted.least_times, most_of_each).into_iter();
            words
                .map(|(word, times)| Candidate { terms: vec![Term::from_field_text(field, &word)], times })
                .collect()
        };
        let documents = telling(liked.into_values().map(of_field).collect())?;
        let anywhere = |word: &str| {
            of_texts.known.iter().map(|field| Term::from_field_text(field.field, word)).collect()
        };
        let words = often(words, counted.least_times, most_of_each).into_iter();
        let words = words.map(|(word, times)| Candidate { terms: anywhere(&word), times });
        let texts = telling(vec![words.filter(|word| !word.terms.is_empty()).collect()])?;
        let found = union([documents, texts].into_iter().filter(|query| !query.is::<EmptyQuery>()).collect());
        let ids = like.iter().filter_map(|item| match item {
            Liked::Document(document) => document.get("_id"),
            Liked::Text(_) => None,
        });
        let id = self.index.mapper.id_field();
        let ids: Vec<Term> =
            ids.map(|id_of| Ok(Term::from_field_text(id, &scalar_text(id_of)?))).collect::<Result<_>>()?;
        let query = if ids.is_empty() || options.flag("include", false)? {
            found
        } else {
            Box::new(BooleanQuery::new(vec![(Occur::Must, found), (Occur::MustNot, set_of(ids))]))
        };
        self.finish(&options, query)
    }

    /// All fields with words, for those who name none.
    fn likeable_fields(&self) -> Result<Vec<LikedField>> {
        let all = self.index.expand_fields(Some(&"*".into()))?;
        all.into_iter().filter_map(|(name, _)| self.likeable(name).transpose()).collect()
    }

    /// The fields that queries look in which name none, if some are set.
    fn default_likeable(&self) -> Result<Asked> {
        let names = &self.index.settings.default_fields;
        if names.iter().any(|name| name == "*") {
            return Err(failed_to_create(
                "[more_like_this] query cannot infer the field to analyze the free text, you should update \
                 the [index.query.default_field] index setting to a field that exists in the mapping or set \
                 the [fields] option in the query.",
            ));
        }
        self.fields_named(&names.iter().map(String::as_str).collect(), false)
    }

    fn fields_named(&self, names: &Value, fails: bool) -> Result<Asked> {
        let names = match names {
            Value::Array(names) => &names[..],
            only => std::slice::from_ref(only),
        };
        if names.is_empty() {
            return Err(unreadable("more_like_this requires 'fields' to be non-empty"));
        }
        let mut fields = Asked::default();
        for (at, name) in names.iter().enumerate() {
            let name = scalar_text(name)?;
            let called = match name.contains('*') || self.index.is_known(&name) {
                true => self.index.expand_fields(Some(&Value::Array(vec![name.as_str().into()])))?,
                false => Vec::new(),
            };
            if at == 0 && called.is_empty() {
                fields.unknown = Some(name);
            }
            for (name, _) in called {
                match self.likeable(name.clone())? {
                    Some(field) => fields.known.push(field),
                    None if fails => {
                        let why = format!("more_like_this only supports text/keyword fields: [{name}]");
                        return Err(failed_to_create(why));
                    }
                    None => {}
                }
            }
        }
        Ok(fields)
    }

    /// Nothing if the field has no words, or if the index does not know what
    /// they are.
    fn likeable(&self, name: String) -> Result<Option<LikedField>> {
        let (field, field_type) = self.index.field(&name)?;
        let has_words = matches!(field_type, FieldType::Text | FieldType::Keyword)
            && !self.index.is_constant(&name)
            && self.computed(&name).is_none()
            && self.index.part(&name).is_none()
            && self.index.in_dictionary(&name)?;
        Ok(has_words.then_some(LikedField { name, field, is_whole: field_type == FieldType::Keyword }))
    }

    /// Adds the words of a text.
    fn tally_text(
        &self,
        field: &LikedField,
        text: &str,
        analyzer: Option<&Analyzer>,
        counted: &Counted,
        tally: &mut Tally,
    ) -> Result<()> {
        let mut add = |word: String| {
            if counted.has(&word) {
                let times = tally.entry(word).or_default();
                *times = times.saturating_add(1);
            }
        };
        match (analyzer.or(self.index.mapper.index_analyzer(&field.name)), field.is_whole) {
            (None, true) => add(self.index.keyword(&field.name, text.to_string())),
            (Some(analyzer), _) => analyzer.words(text).into_iter().for_each(|word| add(word.text)),
            // Older indexes use the same one for queries.
            (None, false) => {
                for piece in self.index.pieces(&field.name, text)? {
                    if let Piece::Word { text, .. } = piece {
                        add(text);
                    }
                }
            }
        }
        Ok(())
    }

    /// Adds the words that a document has in a field.
    fn tally_document(
        &self,
        field: &LikedField,
        document: &Map<String, Value>,
        analyzer: Option<&Analyzer>,
        counted: &Counted,
        tally: &mut Tally,
    ) -> Result<()> {
        let found =
            document.get(SOURCES).map(|found| found.get(&*self.index.fields.index).or(found.get(ANY_INDEX)));
        let source = match (document.get("doc"), found) {
            (Some(source), _) | (None, Some(Some(source))) => source,
            (None, Some(None)) => return Ok(()),
            (None, None) if matches!(self.occasion.nearest, Clauses::Unasked) => return Ok(()),
            (None, None) => {
                return Err(not_yet("[more_like_this] with the [_id] of a document in this place"));
            }
        };
        let named = document.get("per_field_analyzer").and_then(|each| each.get(&field.name));
        let named = named.map(|name| self.index.mapper.analyzer(&scalar_text(name)?)).transpose()?;
        let key = self.index.mapper.source_key(&field.name).unwrap_or(&field.name);
        for value in values_at(source, key) {
            if !value.is_null() && !value.is_object() {
                self.tally_text(field, &scalar_text(value)?, named.as_ref().or(analyzer), counted, tally)?;
            }
        }
        Ok(())
    }
}
