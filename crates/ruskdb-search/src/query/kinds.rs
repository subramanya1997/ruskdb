//! What clauses mean on fields that are neither plain words nor single
//! values.

use std::sync::Arc;

use ruskdb_analysis::Analyzer;
use ruskdb_common::{FieldType, Kind, Part, Result};
use ruskdb_split::MappedField;
use serde_json::Value;
use tantivy::Term;
use tantivy::query::{AllQuery, EmptyQuery, EnableScoring, Query, Scorer, Weight};
use tantivy::schema::Field;
use tantivy::{DocId, DocSet, Score, SegmentReader, TERMINATED};
use tantivy_common::BitSet;

use super::automaton::Matcher;
use super::constant::{ConstantQuery, narrowed, no_match};
use super::full_text::{Matching, Typed, Way};
use super::options::{failed_to_create, not_yet};
use super::pattern::{PatternQuery, Rewrite};
use super::positions::{PositionalQuery, Wanted};
use super::same_word::SameWordQuery;
use super::shingles::{Made, ShingledQuery};
use super::typed_shingles::{FILLER, Shingles, Start, starts};
use super::with_shingles::WithShingles;
use super::{Building, QueryBuilder, SOURCE};
use crate::fuzzy::Near;
use crate::knn::refused;
use crate::scripts::{SEQ_NO, VERSION};
use crate::texts::accepts;

/// Words that may stand where one was only begun, among others whose places
/// count.
const MOST_BEGUN: usize = 4096;

/// The longest beginning that `_index_prefix` has.
const LONGEST_BEGINNING: usize = 20;

/// Words side by side as the one word that a field of shingles has for them.
pub(super) fn shingled<T>(
    words: Vec<(usize, T, String)>,
    size: usize,
    together: impl Fn(&T, &T) -> T,
) -> Vec<(usize, T, String)> {
    let each = words.windows(size).filter(|run| run[0].0 + size - 1 == run[size - 1].0);
    each.map(|run| {
        let text: Vec<&str> = run.iter().map(|(.., text)| text.as_str()).collect();
        (run[0].0, together(&run[0].1, &run[size - 1].1), text.join(" "))
    })
    .collect()
}

/// Whether a clause that names fields with a pattern, or none, looks into
/// this one: what comes with another field says nothing that field does not.
pub(super) fn is_searched_by_pattern(field: &MappedField) -> bool {
    field.part.is_none()
        && !(field.field_type == FieldType::Binary || field.field_type.is_geometry())
        && (field.indexed || field.fast)
}

/// The shingles that the documents of a field and a text looked for in it are
/// made into, where at least one of them has nothing else.
#[derive(Debug, Clone, Copy)]
pub(super) struct Shingling {
    indexed: Option<Made>,
    /// None for plain words.
    typed: Option<Made>,
}

impl Shingling {
    pub fn between(indexed: Option<Made>, typed: Option<Made>) -> Option<Self> {
        let only = |made: Option<Made>| made.is_some_and(|made| !made.words);
        (only(indexed) || only(typed)).then_some(Self { indexed, typed })
    }
}

/// The shingles of a text by where they begin.
struct Places {
    all: Vec<Start>,
    /// The last one with a last word that may go on, if it was asked for.
    begun: Option<Start>,
}

impl QueryBuilder {
    /// The shingles that a field's documents have. Older indexes only know
    /// of them in some clauses.
    pub(super) fn shingles(&self, name: &str) -> Option<Made> {
        let made = Made::of(self.mapper.index_expansion(name)).filter(|_| !self.is_old());
        made.filter(|_| matches!(self.in_dictionary(name), Ok(true)))
    }

    /// Those of a text that is looked for in the field.
    pub(super) fn searched_shingles(&self, name: &str) -> Option<Made> {
        if self.is_old() { None } else { Made::of(self.mapper.search_expansion(name)) }
    }

    /// Whether a value is no single word of a field, but may be a shingle.
    pub(super) fn is_shingle(&self, name: &str, value: &Value) -> bool {
        let several = || value.as_str().is_some_and(|text| text.contains(' '));
        self.shingles(name).is_some_and(|made| !made.words || several())
    }

    /// The type of a field as its mapping has it.
    pub(super) fn kind_name(&self, name: &str) -> &'static str {
        if let Some(kind) = self.kind_of_constant(name) {
            return kind;
        }
        if let Some(own) = [SEQ_NO, VERSION, SOURCE].into_iter().find(|own| *own == name) {
            return own;
        }
        let special = || self.mapper.special(name).map(Kind::name);
        let kind = self.mapped(name).map(|mapped| mapped.reading().kind.name());
        kind.or_else(special).unwrap_or("keyword")
    }

    pub(super) fn part(&self, name: &str) -> Option<Part> {
        self.mapper.mapped(name).and_then(|field| field.part)
    }

    /// Of how many words the beginnings of a `search_as_you_type` field are.
    pub(super) fn most_side_by_side(&self, name: &str) -> usize {
        match self.part(&format!("{name}._index_prefix")) {
            Some(Part::Beginnings(most)) => most,
            _ => 1,
        }
    }

    /// Whether matches in the field differ by how often it has a word, how
    /// rare the word is, and how long the field.
    pub(super) fn is_scored(&self, name: &str) -> bool {
        self.mapper.mapped(name).is_none_or(|field| field.kind != Kind::MatchOnlyText)
    }

    /// `query`, whose matches are all the same if the field says so. One for
    /// everything stays what it is, as it may say that no word was typed.
    pub(super) fn scored(&self, name: &str, query: Box<dyn Query>) -> Box<dyn Query> {
        if self.is_scored(name) || query.is::<AllQuery>() { query } else { self.unweighed(query) }
    }
}

impl Building<'_> {
    /// The shingles that a field's documents have. How many words there are is
    /// only known for sure from what splits say of each other if the lengths
    /// of the documents are not recorded.
    pub(super) fn shingles(&self, name: &str) -> Option<Made> {
        let made = self.index.shingles(name)?;
        let field = self.index.field(name).ok()?.0;
        if !self.index.mapper.schema().get_field_entry(field).has_fieldnorms() {
            self.splits().need();
        }
        Some(made)
    }

    /// The same if an index can tell which documents have any: a dropped word
    /// may leave a shingle with a gap, and only the other words are counted.
    fn told_shingles(&self, name: &str) -> Option<Made> {
        let keeps_each = |analyzer: &Analyzer| analyzer.keeps_each_word();
        self.shingles(name).filter(|_| self.index.mapper.index_analyzer(name).is_some_and(keeps_each))
    }

    /// Refuses a clause on a field that nothing can be looked up in.
    pub(super) fn searchable(&self, name: &str, clause: &str) -> Result<()> {
        let features = self.index.mapper().feature_field(name).map(|field| field.options.kind);
        let is_computed = self.index.mapped(name).is_some_and(|field| field.runtime.is_some());
        match (self.index.type_of(name)?, clause) {
            _ if features == Some(Kind::RankFeature) && clause == "term" => {
                Err(refused("Queries on [rank_feature] fields are not supported"))
            }
            _ if features == Some(Kind::RankFeature) || (features.is_some() && clause == "range") => {
                let kind = self.type_name(name);
                Err(refused(format!("Field [{name}] of type [{kind}] does not support {clause} queries")))
            }
            _ if features.is_some() => Ok(()),
            (FieldType::Binary, "term") if self.index.mapper.lookup(name).is_some() => {
                Err(failed_to_create(format!("Cannot search on field [{name}] since it is a lookup field.")))
            }
            // Its texts are there as a whole, and their words are not.
            (FieldType::Binary, clause)
                if clause != "range" && self.index.mapper.completion(name).is_some() =>
            {
                Err(not_yet(format!("searching for words in the field [{name}] of type [completion]")))
            }
            (FieldType::Binary, "term") => Err(failed_to_create("Binary fields do not support searching")),
            (FieldType::Point, "range") if is_computed => Err(failed_to_create(format!(
                "Runtime field [{name}] of type [geo_point] does not support range queries"
            ))),
            (kind, clause) if kind.is_geometry() && (is_computed || clause == "term") => {
                Err(failed_to_create(format!(
                    "Geometry fields do not support exact searching, use dedicated geometry queries instead: \
                 [{name}]"
                )))
            }
            (kind, clause) if kind == FieldType::Binary || kind.is_geometry() => {
                Err(failed_to_create(format!(
                    "Field [{name}] of type [{}] does not support {clause} queries",
                    self.type_name(name)
                )))
            }
            _ => Ok(()),
        }
    }

    /// Refuses a clause that would have to look at several words at once:
    /// where they are indexed as one, and where `pattern` has several.
    pub(super) fn whole_words(&self, name: &str, clause: &str, pattern: &str) -> Result<()> {
        self.no_part(name, clause)?;
        match self.index.shingles(name) {
            Some(made) if !made.words || pattern.contains(' ') => {
                Err(not_yet(format!("[{clause}] for the shingles of the field [{name}]")))
            }
            _ => Ok(()),
        }
    }

    /// Refuses a clause on a field of beginnings or shingles that comes with
    /// another one.
    pub(super) fn no_part(&self, name: &str, clause: &str) -> Result<()> {
        if matches!(clause, "wildcard" | "regexp" | "fuzzy") && self.index.mapper.keyed(name).is_some() {
            return Err(failed_to_create(format!(
                "[{clause}] queries are not currently supported on keyed [flattened] fields."
            )));
        }
        match self.index.part(name) {
            None => Ok(()),
            Some(_) => Err(not_yet(format!("[{clause}] on the field [{name}]"))),
        }
    }

    /// The word `text` of a field that comes with another one.
    pub(super) fn exact_part(&self, name: &str, part: Part, text: &str) -> Result<Box<dyn Query>> {
        match part {
            Part::Shingles(_) => self.exact_shingle(name, text),
            Part::Beginnings(_) if (1..=LONGEST_BEGINNING).contains(&text.chars().count()) => {
                self.beginning_part(name, part, text)
            }
            _ => Ok(Box::new(EmptyQuery)),
        }
    }

    /// `text` as the one word that a field has for a shingle.
    pub(super) fn exact_shingle(&self, name: &str, text: &str) -> Result<Box<dyn Query>> {
        let field = self.index.field(name)?.0;
        if text.split(' ').any(|word| word == FILLER) {
            return Err(not_yet(format!("a shingle of the field [{name}] with a dropped word")));
        }
        let Some(made) = self.shingles(name) else { return Ok(Box::new(EmptyQuery)) };
        let place = Start::written(field, text, made);
        self.count(place.words.len())?;
        self.found_shingles(name, field, Some(made), vec![place], (0, false))
    }

    /// Words that begin with `text`, which may be several words itself.
    pub(super) fn beginning_part(&self, name: &str, part: Part, text: &str) -> Result<Box<dyn Query>> {
        // Short ones of a `search_as_you_type` field are looked up among all of
        // its beginnings.
        let part = match (self.index.part(name), name.rsplit_once('.')) {
            (Some(Part::Shingles(_)), Some((whole, _))) if text.chars().count() <= LONGEST_BEGINNING => {
                Part::Beginnings(self.index.most_side_by_side(whole))
            }
            _ => part,
        };
        let (most, made) = match part {
            Part::Shingles(most) => (most, self.told_shingles(name)),
            Part::Beginnings(most) => (most, None),
        };
        let field = self.index.field(name)?.0;
        if text.is_empty() {
            return Ok(match made.filter(|made| !made.words) {
                Some(made) => {
                    let having = WithShingles { field, size: made.sizes.min };
                    ConstantQuery::boxed(Box::new(having), 1.0)
                }
                None => self.exists(name)?,
            });
        }
        let mut words: Vec<&str> = text.split(' ').collect();
        if words.len() > most {
            return Ok(Box::new(EmptyQuery));
        }
        let mut begun = words.pop();
        if begun == Some("") && matches!(part, Part::Beginnings(_)) {
            // At the end of a value spaces stand for the words that it does
            // not have. The index does not tell where that is.
            begun = None;
            let count = words.iter().rposition(|word| !word.is_empty()).map_or(0, |last| last + 1);
            words.truncate(count);
        }
        let word = |word: &&str| Wanted::These(vec![Term::from_field_text(field, word)]);
        let mut way: Way = words.iter().map(word).enumerate().collect();
        if let Some(begun) = begun {
            way.push((way.len(), self.beginning_of(field, &[begun], MOST_BEGUN)?));
        }
        if way.is_empty() {
            return Ok(Box::new(EmptyQuery));
        }
        Ok(self.begun(field, way, made))
    }

    /// Words in their places, the last of which may go on. How well they fit
    /// does not depend on what it turns out to be.
    fn begun(&self, field: Field, words: Way, indexed: Option<Made>) -> Box<dyn Query> {
        let size = words.last().map_or(0, |(at, _)| at + 1);
        let found = match &words[..] {
            [(_, Wanted::Like { matcher, .. })] => {
                PatternQuery::boxed(field, matcher.clone(), Rewrite::Constant, self.splits())
            }
            _ => ConstantQuery::boxed(self.placed(field, words, 0), 1.0),
        };
        // The index does not tell whether other words follow these, but
        // whether there are enough in the document.
        match indexed.filter(|made| !made.has(size)) {
            Some(made) => narrowed(found, Box::new(WithShingles { field, size: made.sizes.min })),
            None => found,
        }
    }

    /// How many places a text takes up, with those of words dropped at the end.
    pub(super) fn end_of(
        &self,
        name: &str,
        text: &str,
        analyzer: Option<&Analyzer>,
        steps: &[Typed],
    ) -> usize {
        let analyzer = analyzer.or(self.index.mapper.search_analyzer(name));
        let dropped = analyzer.map_or(0, |analyzer| analyzer.dropped_at_end(text));
        steps.last().map_or(0, |step| step.at + step.length) + dropped
    }

    /// The shingles of a text. The last word of the last one may go on if
    /// `begun`, and then stands for at most so many.
    fn places_of(
        &self,
        name: &str,
        text: &str,
        analyzer: Option<&Analyzer>,
        how: Shingling,
        begun: Option<usize>,
    ) -> Result<Places> {
        let field = self.index.field(name)?.0;
        let pieces = self.pieces_of(name, text, analyzer)?;
        let steps = self.typed(name, field, pieces.clone(), None, false)?;
        let end = self.end_of(name, text, analyzer, &steps);
        let all = match (how.typed, how.indexed) {
            (Some(typed), indexed) => starts(&steps, end, typed, indexed.unwrap_or(typed)),
            // An analyzer may leave several words as one.
            (None, Some(indexed)) => steps.iter().map(|step| Start::of_step(field, step, indexed)).collect(),
            (None, None) => Vec::new(),
        };
        self.count(all.iter().map(|place| place.words.len()).sum())?;
        let begun = match begun.filter(|_| !all.is_empty()) {
            None => None,
            // It may be shorter than any in the index, and begin one of them.
            Some(_) => {
                let typed = how.typed.unwrap_or(Made::WORDS);
                starts(&self.typed(name, field, pieces, begun, false)?, end, typed, typed).pop()
            }
        };
        Ok(Places { all, begun })
    }

    /// Documents with any of the shingles of a place, or with some of each
    /// where there are more places.
    fn found_shingles(
        &self,
        name: &str,
        field: Field,
        indexed: Option<Made>,
        mut places: Vec<Start>,
        (slop, begun): (u32, bool),
    ) -> Result<Box<dyn Query>> {
        if places.iter().any(Start::is_empty) {
            return Ok(Box::new(EmptyQuery));
        }
        let Some(made) = indexed else {
            // Words of the index that no filter has joined.
            let words = places.pop().filter(|_| places.is_empty()).map(|place| place.joined(field));
            return Ok(words.map_or(Box::new(EmptyQuery), SameWordQuery::boxed));
        };
        if self.index.refuses_positions(name, field) {
            let why = format!("the shingles of the field [{name}], which was indexed without position data");
            return Err(not_yet(why));
        }
        let shingles = Shingles::new(field, made, places, slop);
        Ok(PositionalQuery::boxed(if begun { shingles.begun() } else { shingles }, self.splits()))
    }

    /// A query for single words of a field, whose documents are longer for
    /// their shingles.
    pub(super) fn beside_shingles(&self, name: &str, field: Field, query: Box<dyn Query>) -> Box<dyn Query> {
        match self.shingles(name) {
            Some(made) => ShingledQuery::boxed(field, made.sizes, query, self.splits()),
            None => query,
        }
    }

    /// The same for a last one that may go on.
    fn begun_shingles(
        &self,
        name: &str,
        field: Field,
        indexed: Option<Made>,
        place: Start,
    ) -> Box<dyn Query> {
        match indexed.filter(|made| place.size() <= made.sizes.max) {
            Some(_) => self.begun(field, place.words, self.told_shingles(name)),
            None => Box::new(EmptyQuery),
        }
    }

    /// One clause for each place where a shingle of the text begins.
    pub(super) fn match_shingles(
        &self,
        name: &str,
        text: &str,
        matching: &Matching<'_>,
        how: Shingling,
    ) -> Result<Vec<Box<dyn Query>>> {
        let field = self.index.field(name)?.0;
        let begun = matching.prefix_last.then_some(MOST_BEGUN);
        let Places { all, begun } = self.places_of(name, text, matching.analyzer.as_ref(), how, begun)?;
        let each = all
            .into_iter()
            .map(|place| self.found_shingles(name, field, how.indexed, vec![place], (0, false)));
        let mut each = each.collect::<Result<Vec<_>>>()?;
        if let (Some(last), Some(begun)) = (each.last_mut(), begun) {
            *last = self.begun_shingles(name, field, how.indexed, begun);
        }
        Ok(each)
    }

    /// The shingles of a text one after the other, or none if the text has
    /// not enough words.
    pub(super) fn phrase_of_shingles(
        &self,
        name: &str,
        text: &str,
        (slop, begun): (u32, Option<usize>),
        analyzer: Option<&Analyzer>,
        how: Shingling,
    ) -> Result<Option<Box<dyn Query>>> {
        let field = self.index.field(name)?.0;
        let begins = matches!(self.index.part(name), Some(Part::Shingles(_)));
        let begun = begun.map(|most| if begins { MOST_BEGUN } else { most });
        let Places { mut all, begun } = self.places_of(name, text, analyzer, how, begun)?;
        let mut as_one = false;
        if let Some(begun) = begun {
            let is_whole = how.indexed.is_some_and(|made| made.has(begun.size()));
            if all.len() == 1 && !is_whole {
                return Ok(Some(self.begun_shingles(name, field, how.indexed, begun)));
            }
            as_one = begins && is_whole && begun.letters() <= LONGEST_BEGINNING;
            all.pop();
            all.extend(is_whole.then_some(begun));
        }
        if all.is_empty() {
            return Ok(None);
        }
        self.found_shingles(name, field, how.indexed, all, (slop, as_one)).map(Some)
    }

    /// Documents with a word that `matcher` accepts, or with such a value if
    /// only the column has them.
    pub(super) fn by_pattern(
        &self,
        name: &str,
        matcher: Matcher,
        rewrite: Rewrite,
    ) -> Result<Box<dyn Query>> {
        if let Some(constant) = self.constant(name) {
            return Ok(constant.that(|value| accepts(&matcher, value.as_bytes())));
        }
        let field = self.index.field(name)?.0;
        if self.index.is_old() || self.index.in_dictionary(name)? {
            let matcher = match self.index.beginnings(name) {
                Some(beginnings) => beginnings.among(matcher),
                None => matcher,
            };
            return Ok(PatternQuery::boxed(field, matcher, rewrite, self.splits()));
        }
        Ok(self.in_column(name, InColumn::Like(matcher.into())))
    }

    /// The same for a field that has a column only.
    pub(super) fn in_column(&self, name: &str, sought: InColumn) -> Box<dyn Query> {
        // That of a key is in the column with all of them.
        let mapper = &self.index.mapper;
        let holder = mapper.keyed(name).map(|keyed| &keyed.field.stored_as);
        let holder = holder.or_else(|| Some(&mapper.mapped(name)?.name));
        let name = holder.map_or(name, String::as_str).to_owned();
        ConstantQuery::boxed(Box::new(ColumnPattern { name, sought }), 1.0)
    }
}

/// Documents with a value in a column of texts that is one of those looked
/// for. Every document is looked at.
#[derive(Debug, Clone)]
pub(super) struct ColumnPattern {
    name: String,
    pub sought: InColumn,
}

#[derive(Debug, Clone)]
pub(super) enum InColumn {
    Like(Arc<Matcher>),
    Near(Near),
}

impl Query for ColumnPattern {
    fn weight(&self, _: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(self.clone()))
    }
}

impl Weight for ColumnPattern {
    fn scorer(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let mut found = BitSet::with_max_value(segment.max_doc());
        if let Some(column) = segment.fast_fields().str(&self.name)? {
            let dictionary = column.dictionary();
            let mut accepted = BitSet::with_max_value(dictionary.num_terms() as u32);
            match &self.sought {
                InColumn::Like(matcher) => {
                    let mut stream = dictionary.search(&**matcher).into_stream()?;
                    while stream.advance() {
                        accepted.insert(stream.term_ord() as u32);
                    }
                }
                InColumn::Near(near) => {
                    let mut stream = dictionary.stream()?;
                    while stream.advance() {
                        if std::str::from_utf8(stream.key()).is_ok_and(|word| near.takes(word)) {
                            accepted.insert(stream.term_ord() as u32);
                        }
                    }
                }
            }
            if accepted.len() > 0 {
                for doc in 0..segment.max_doc() {
                    if column.term_ords(doc).any(|ord| accepted.contains(ord as u32)) {
                        found.insert(doc);
                    }
                }
            }
        }
        let found = tantivy::query::BitSetDocSet::from(found);
        Ok(Box::new(tantivy::query::ConstScorer::new(found, boost)))
    }

    fn explain(&self, segment: &SegmentReader, doc: DocId) -> tantivy::Result<tantivy::query::Explanation> {
        let mut scorer = self.scorer(segment, 1.0)?;
        let at = if scorer.doc() < doc { scorer.seek(doc) } else { scorer.doc() };
        match at == doc && at != TERMINATED {
            true => Ok(tantivy::query::Explanation::new("a value that fits the pattern", 1.0)),
            false => Err(no_match(doc)),
        }
    }
}
