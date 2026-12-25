//! Clauses that analyze their text: `match` and its relatives.

use std::sync::Arc;

use ruskdb_analysis::{Analyzer, Expansion, Piece};
use ruskdb_common::{Error, FieldType, Part, Problem, Result};
use ruskdb_split::{DocMapper, MappedField};
use serde_json::Value;
use tantivy::Term;
use tantivy::query::{
    AllQuery, BooleanQuery, BoostQuery, DisjunctionMaxQuery, EmptyQuery, FuzzyTermQuery, Occur,
    PhrasePrefixQuery, PhraseQuery, Query, QueryParser, QueryParserError, TermQuery,
};
use tantivy::schema::{Field, IndexRecordOption};

use super::Building;
use super::automaton::{prefixes, states_of};
use super::constant::ConstantQuery;
use super::kinds::is_searched_by_default;
use super::options::{
    Fuzziness, Minimum, Options, conjunction, failed_to_create, field_clause, illegal, not_yet, scalar_text,
    token, unfit, unreadable,
};
use super::pattern::{PatternQuery, Rewrite, boosted};
use super::phrases::{Phrase, Place};
use super::positions::{PositionalQuery, TooMany, Wanted};
use super::similarity::FieldQuery;
use super::term_level::{reach_options, union};
use super::written::Unsaid;
use crate::fuzzy::{Reach, SameWordQuery, ScoredFuzzyQuery};
use crate::limits::{fields_named, parse_query_string};
use crate::phrase::PrunedPhraseQuery;
use crate::term::CachedTermQuery;

/// How much two typed words standing side by side in a document add to
/// its score, as a share of the phrase's own score.
const ADJACENT_WORDS_BOOST: f32 = 0.2;

/// Options every clause that analyzes text may have.
pub(super) const TEXT_OPTIONS: &[&str] = &["analyzer", "zero_terms_query"];
/// Those of clauses that look for words in any order.
pub(super) const WORD_OPTIONS: &[&str] = &[
    "analyzer",
    "zero_terms_query",
    "operator",
    "minimum_should_match",
    "fuzziness",
    "prefix_length",
    "max_expansions",
    "fuzzy_transpositions",
    "fuzzy_rewrite",
    "lenient",
    "auto_generate_synonyms_phrase_query",
];

/// How the words of a text are looked for.
#[derive(Clone)]
pub(super) struct Matching<'a> {
    pub conjunction: bool,
    fuzziness: Fuzziness,
    /// All but the edits, which depend on the word.
    reach: Reach,
    /// Near words all score the same.
    flat: bool,
    /// Only looked at when there are several words, as its errors are.
    pub minimum: Option<&'a Value>,
    /// Text that is no value of a field finds nothing there.
    pub lenient: bool,
    pub analyzer: Option<Analyzer>,
    /// Text without any words finds everything.
    pub all_if_empty: bool,
    /// The last word may go on.
    pub prefix_last: bool,
    /// Several words that stand for one have to stand side by side.
    pub synonyms_as_phrases: bool,
}

impl<'a> Matching<'a> {
    pub fn parse(building: &Building<'_>, options: &Options<'a>) -> Result<Self> {
        let (same, expansions, swaps) = reach_options(&options.called("match"))?;
        let rewrite = Rewrite::parse(options.text("fuzzy_rewrite")?)?;
        let expansions = match rewrite {
            Some(Rewrite::Top(most) | Rewrite::TopConstant(most) | Rewrite::TopBlended(most)) => {
                expansions.min(most.max(1))
            }
            _ => expansions,
        };
        Ok(Self {
            conjunction: conjunction(options, "operator")?,
            fuzziness: Fuzziness::parse(options.get("fuzziness"))?,
            reach: Reach { same, expansions, swaps, ..Reach::edits(0) },
            flat: matches!(rewrite, Some(Rewrite::Constant | Rewrite::ConstantFew | Rewrite::TopConstant(_))),
            minimum: options.get("minimum_should_match"),
            lenient: options.flag("lenient", false)?,
            analyzer: building.named_analyzer(options)?,
            all_if_empty: all_if_empty(options)?,
            prefix_last: false,
            synonyms_as_phrases: options.flag("auto_generate_synonyms_phrase_query", true)?,
        })
    }

    fn near(&self, term: Term, edits: u8) -> Box<dyn Query> {
        let near = Box::new(ScoredFuzzyQuery::new(term, Reach { edits, ..self.reach }));
        if self.flat { ConstantQuery::boxed(near, 1.0) } else { near }
    }
}

/// `zero_terms_query`.
pub(super) fn all_if_empty(options: &Options<'_>) -> Result<bool> {
    match options.text("zero_terms_query")?.map(|text| text.to_ascii_lowercase()).as_deref() {
        None | Some("none") => Ok(false),
        Some("all") => Ok(true),
        Some(_) => {
            let given = options.text("zero_terms_query")?.unwrap_or_default();
            Err(unreadable(format!("Unsupported zero_terms_query value [{given}]")))
        }
    }
}

/// What is wrong with a field if nobody knows where its words stand.
const NO_POSITIONS: &str = "was indexed without position data";

/// What an error in the value for one field comes to where the clause is
/// lenient.
pub(super) fn or_nothing(lenient: bool, query: Result<Box<dyn Query>>) -> Result<Box<dyn Query>> {
    match query {
        Err(Error::Problem(_)) if lenient => Ok(Box::new(EmptyQuery)),
        other => other,
    }
}

fn lacks_positions(query: &Result<Box<dyn Query>>) -> bool {
    let Err(Error::Problem(problem)) = query else { return false };
    problem.cause.as_ref().is_some_and(|cause| cause.reason.contains(NO_POSITIONS))
}

impl Building<'_> {
    pub(super) fn match_clause(&self, body: &Value) -> Result<Box<dyn Query>> {
        let (name, value, options) = field_clause("match", body, "query", WORD_OPTIONS)?;
        let matching = Matching::parse(self, &options)?;
        let query = self.lenient_field(name, || self.match_field(name, value, &matching))?;
        self.finish(&options, query)
    }

    /// Search as you type: the last word matches as a prefix.
    pub(super) fn match_bool_prefix(&self, body: &Value) -> Result<Box<dyn Query>> {
        let known = [
            "analyzer",
            "operator",
            "minimum_should_match",
            "fuzziness",
            "prefix_length",
            "max_expansions",
            "fuzzy_transpositions",
            "fuzzy_rewrite",
        ];
        let (name, value, options) = field_clause("match_bool_prefix", body, "query", &known)?;
        let matching = Matching { prefix_last: true, ..Matching::parse(self, &options)? };
        let query = self.lenient_field(name, || self.match_field(name, value, &matching))?;
        self.finish(&options, query)
    }

    /// The words of a text on a field, with what they may stand for.
    pub(super) fn pieces_of(&self, name: &str, text: &str, analyzer: Option<&Analyzer>) -> Vec<Piece> {
        match analyzer {
            Some(analyzer) => analyzer.analyze_query(text),
            None => self.index.pieces(name, text),
        }
    }

    fn nothing_typed(&self, all: bool) -> Box<dyn Query> {
        // Text that analyzes to nothing matches nothing, unless asked to.
        if all { Box::new(AllQuery) } else { Box::new(EmptyQuery) }
    }

    /// The text of `value` on one field: any of its words, or all with
    /// `and`.
    pub(super) fn match_field(
        &self,
        name: &str,
        value: &Value,
        matching: &Matching<'_>,
    ) -> Result<Box<dyn Query>> {
        or_nothing(matching.lenient, self.match_words(name, value, matching))
    }

    fn match_words(&self, name: &str, value: &Value, matching: &Matching<'_>) -> Result<Box<dyn Query>> {
        let (field, field_type) = self.index.field(name)?;
        self.searchable(name, if matching.prefix_last { "match_bool_prefix" } else { "match" })?;
        if field_type == FieldType::Text {
            return self.match_text(name, field, value, matching);
        }
        // Everything else is one value, unless the clause brings its own
        // idea of what a word is.
        let splits = self.index.mapper.mapped(name).is_some_and(|field| field.splits_queries);
        let words = match &matching.analyzer {
            Some(analyzer) => analyzer.words(&scalar_text(value)?).into_iter().map(|t| t.text).collect(),
            None if splits => scalar_text(value)?.split_whitespace().map(str::to_string).collect(),
            None => Vec::new(),
        };
        let one = |value: &Value| -> Result<Box<dyn Query>> {
            let text = scalar_text(value)?;
            let edits = matching.fuzziness.edits(&text);
            match field_type {
                FieldType::Keyword if matching.prefix_last && self.computed(name).is_none() => {
                    self.starting(name, text, false, Rewrite::Constant)
                }
                FieldType::Keyword if edits > 0 => {
                    if let Some(field) = self.computed(name) {
                        let reach = Reach { edits, ..matching.reach };
                        return Ok(self.computed_near(field, text, reach));
                    }
                    let text = self.index.keyword(name, text);
                    Ok(matching.near(Term::from_field_text(field, &text), edits))
                }
                FieldType::Keyword => self.exact(name, value),
                _ if matching.fuzziness != Fuzziness::Exact && !self.index.is_old() => {
                    Err(failed_to_create(format!(
                        "Can only use fuzzy queries on keyword and text fields - not on [{name}] which is {}",
                        self.told_type(name)
                    )))
                }
                _ => self.exact(name, value),
            }
        };
        if matching.analyzer.is_none() && !splits {
            return one(value);
        }
        let each: Result<Vec<_>> = words.into_iter().map(|word: String| one(&Value::String(word))).collect();
        self.together(each?, matching)
    }

    /// One query for the words of a text.
    pub(super) fn together(
        &self,
        mut each: Vec<Box<dyn Query>>,
        matching: &Matching<'_>,
    ) -> Result<Box<dyn Query>> {
        self.count(each.len())?;
        match each.len() {
            0 => return Ok(self.nothing_typed(matching.all_if_empty)),
            1 => return Ok(each.pop().expect("length checked")),
            _ => {}
        }
        let optional = if matching.conjunction { 0 } else { each.len() };
        let occur = if matching.conjunction { Occur::Must } else { Occur::Should };
        let required = match Minimum::parse(matching.minimum)? {
            Some(minimum) => minimum.required(optional),
            None => 0,
        };
        if required > optional {
            // Older indexes took a minimum above the number of words for
            // all of them, and gave none together with `and` a meaning.
            match (self.index.is_old(), matching.conjunction) {
                (false, _) => return Ok(Box::new(EmptyQuery)),
                (true, true) => {}
                (true, false) => {
                    let all = each.into_iter().map(|q| (Occur::Must, q)).collect();
                    return Ok(Box::new(BooleanQuery::new(all)));
                }
            }
        }
        let clauses = each.into_iter().map(|query| (occur, query)).collect();
        Ok(Box::new(match required {
            _ if matching.conjunction => BooleanQuery::new(clauses),
            0 | 1 => BooleanQuery::new(clauses),
            _ => BooleanQuery::with_minimum_required_clauses(clauses, required),
        }))
    }

    fn match_text(
        &self,
        name: &str,
        field: Field,
        value: &Value,
        matching: &Matching<'_>,
    ) -> Result<Box<dyn Query>> {
        let occur = if matching.conjunction { Occur::Must } else { Occur::Should };
        let steps = steps(self.pieces_of(name, &scalar_text(value)?, matching.analyzer.as_ref()));
        let last = steps.len().saturating_sub(1);
        let term = |text: &str| Term::from_field_text(field, text);
        let index_expansion = self.index.mapper.index_expansion(name);
        let search_expansion = match &matching.analyzer {
            Some(analyzer) => analyzer.expansion(),
            None => self.index.mapper.search_expansion(name),
        };
        if let Some(Part::Shingles(size)) = self.index.part(name) {
            if matching.fuzziness != Fuzziness::Exact {
                return Err(not_yet(format!("[fuzziness] on the field [{name}]")));
            }
            return self.match_shingles(name, &steps, size, matching.prefix_last, occur);
        }
        // Words have to be the whole value where only that is known.
        if !self.index.is_old() && !self.index.in_dictionary(name)? {
            let words = steps.iter().flatten().filter_map(|piece| match piece {
                Piece::Word { text, .. } => Some(self.exact(name, &text.as_str().into())),
                Piece::Any { .. } => None,
            });
            return self.together(words.collect::<Result<_>>()?, matching);
        }
        // Indexed as phrases only: the typed words count only side by side.
        if let Some(Expansion::Shingle { min, max, unigrams: false }) = index_expansion {
            let wanted = match search_expansion {
                Some(Expansion::Shingle { min: typed_min, max: typed_max, .. }) => {
                    side_by_side(&steps, field, min.max(typed_min), max.min(typed_max))
                }
                _ => Vec::new(),
            };
            return Ok(match wanted.len() {
                0 => Box::new(EmptyQuery),
                _ => Box::new(BooleanQuery::new(wanted.into_iter().map(|q| (occur, q)).collect())),
            });
        }
        // One word on its own is best as tantivy's term query, which skips
        // postings by their best score. Among several, the lookup of where
        // each word's postings are is what costs, and that is remembered.
        let alone = steps.len() == 1;
        let word = |text: &str| -> Box<dyn Query> {
            let option = IndexRecordOption::WithFreqs;
            match alone && self.index.is_old() {
                true => Box::new(TermQuery::new(term(text), option)),
                false => CachedTermQuery::boxed(term(text), option),
            }
        };
        // One piece on its own. `first` is false for the extra tokens of a
        // step, which are never typed text and so are matched as they are.
        let single = |piece: &Piece, first: bool, is_last: bool| -> Box<dyn Query> {
            match piece {
                // The field's documents were analyzed into prefixes of each
                // word. They are not stored: a word matches when the typed
                // text is a prefix of it, of a length the analyzer makes.
                Piece::Word { text, .. } if matches!(index_expansion, Some(Expansion::Prefix { .. })) => {
                    let Some(Expansion::Prefix { min, max }) = index_expansion else { unreachable!() };
                    let length = text.chars().count();
                    let typed: Option<String> = match search_expansion {
                        // The query is cut into prefixes too, so sharing
                        // the shortest one is enough.
                        Some(Expansion::Prefix { min: typed_min, .. }) => {
                            let shortest = min.max(typed_min);
                            (length >= shortest).then(|| text.chars().take(shortest).collect())
                        }
                        _ => (min..=max).contains(&length).then(|| text.clone()),
                    };
                    match typed {
                        Some(prefix) => Box::new(ScoredFuzzyQuery::prefix(term(&prefix))),
                        None => Box::new(EmptyQuery),
                    }
                }
                Piece::Word { text, .. } => {
                    let edits = if first { matching.fuzziness.edits(text) } else { 0 };
                    match (first && matching.prefix_last && is_last, edits) {
                        (true, _) => Box::new(FuzzyTermQuery::new_prefix(term(text), edits, true)),
                        (false, 0) => word(text),
                        // Near misses score like the words they turn out to
                        // be, a little lower per edit, so exact matches
                        // rank first.
                        (false, _) => matching.near(term(text), edits),
                    }
                }
                // Synonyms: the best of the ways to say it. One of several
                // words must appear as a phrase.
                Piece::Any { alternatives, .. } => {
                    let each = alternatives.iter().map(|words| match &words[..] {
                        [(_, only)] => word(only),
                        words if matching.synonyms_as_phrases => {
                            let terms = words.iter().map(|(at, w)| (*at, term(w)));
                            Box::new(PrunedPhraseQuery::new(terms.collect())) as Box<dyn Query>
                        }
                        words => {
                            let all = words.iter().map(|(_, w)| (Occur::Must, word(w)));
                            Box::new(BooleanQuery::new(all.collect()))
                        }
                    });
                    Box::new(DisjunctionMaxQuery::new(each.collect()))
                }
            }
        };
        let clauses: Vec<Box<dyn Query>> = steps
            .iter()
            .enumerate()
            .map(|(index, step)| {
                let is_last = index == last;
                let plain: Vec<Term> = step
                    .iter()
                    .filter_map(|piece| match piece {
                        Piece::Word { text, .. } => Some(term(text)),
                        Piece::Any { .. } => None,
                    })
                    .collect();
                match &step[..] {
                    [only] => single(only, true, is_last),
                    // All plain tokens: scored together as one word, so a
                    // rare phrase is not mistaken for a rare word.
                    _ if plain.len() == step.len() => {
                        let together: Box<dyn Query> = Box::new(SameWordQuery::new(plain));
                        let typed = single(&step[0], true, is_last);
                        match (matching.fuzziness.edits(step_text(&step[0])), matching.prefix_last && is_last)
                        {
                            (0, false) => together,
                            _ => Box::new(DisjunctionMaxQuery::new(vec![together, typed])),
                        }
                    }
                    step => {
                        let each = step.iter().enumerate().map(|(i, piece)| single(piece, i == 0, is_last));
                        Box::new(DisjunctionMaxQuery::new(each.collect()))
                    }
                }
            })
            .map(|clause| self.index.scored(name, clause))
            .collect();
        let nothing = clauses.is_empty();
        let query = self.together(clauses, matching)?;
        // Indexed as words and phrases, and searched the same way: typed
        // words that stand side by side in a document count for more, as
        // their phrase tokens would have. They select nothing on their own.
        let adjacent = match (index_expansion, search_expansion) {
            (
                Some(Expansion::Shingle { min, max, unigrams: true }),
                Some(Expansion::Shingle { min: typed_min, max: typed_max, .. }),
            ) => side_by_side(&steps, field, min.max(typed_min), max.min(typed_max)),
            _ => Vec::new(),
        };
        if nothing || adjacent.is_empty() {
            return Ok(query);
        }
        let mut all: Vec<(Occur, Box<dyn Query>)> = vec![(Occur::Must, query)];
        all.extend(adjacent.into_iter().map(|phrase| {
            (Occur::Should, Box::new(BoostQuery::new(phrase, ADJACENT_WORDS_BOOST)) as Box<dyn Query>)
        }));
        Ok(Box::new(BooleanQuery::new(all)))
    }

    pub(super) fn match_phrase(&self, body: &Value) -> Result<Box<dyn Query>> {
        let known = [TEXT_OPTIONS, &["slop"]].concat();
        let (name, value, options) = field_clause("match_phrase", body, "query", &known)?;
        let slop = slop(&options)?;
        let analyzer = self.named_analyzer(&options)?;
        let all = all_if_empty(&options)?;
        let query =
            self.lenient_field(name, || self.phrase_field(name, value, slop, analyzer.as_ref(), all))?;
        self.finish(&options, query)
    }

    /// The words of `value` next to each other, at most `slop` moves apart.
    pub(super) fn phrase_field(
        &self,
        name: &str,
        value: &Value,
        slop: u32,
        analyzer: Option<&Analyzer>,
        all_if_empty: bool,
    ) -> Result<Box<dyn Query>> {
        let (field, field_type) = self.index.field(name)?;
        self.searchable(name, "match_phrase")?;
        if field_type != FieldType::Text {
            return self.exact(name, value);
        }
        let text = scalar_text(value)?;
        if !self.index.is_old() {
            return self.phrase_of(name, field, value, (slop, None), analyzer, all_if_empty);
        }
        let mut terms = self.phrase_terms(name, field, &text, analyzer);
        self.count(terms.len())?;
        // An analyzer may give several tokens for one word (a part number
        // and its pieces). Older indexes look for the first of each.
        terms.dedup_by_key(|(position, _)| *position);
        Ok(match terms.len() {
            0 => self.nothing_typed(all_if_empty),
            1 => {
                let only = terms.pop().expect("length checked").1;
                CachedTermQuery::boxed(only, IndexRecordOption::WithFreqs)
            }
            _ if slop == 0 => Box::new(PrunedPhraseQuery::new(terms)),
            _ => FieldQuery::boxed(field, Box::new(PhraseQuery::new_with_offset_and_slop(terms, slop))),
        })
    }

    /// The words of a text one after the other, with a slop. The last one
    /// may only be the beginning of a word, and then stands for so many.
    fn phrase_of(
        &self,
        name: &str,
        field: Field,
        value: &Value,
        how: (u32, Option<usize>),
        analyzer: Option<&Analyzer>,
        all_if_empty: bool,
    ) -> Result<Box<dyn Query>> {
        let phrase = self.words_in_order(name, field, value, how, analyzer, all_if_empty)?;
        Ok(self.index.scored(name, phrase))
    }

    fn words_in_order(
        &self,
        name: &str,
        field: Field,
        value: &Value,
        (slop, begun): (u32, Option<usize>),
        analyzer: Option<&Analyzer>,
        all_if_empty: bool,
    ) -> Result<Box<dyn Query>> {
        let analyzer = analyzer.or(self.index.mapper.quote_analyzer(name));
        let pieces = self.pieces_of(name, &scalar_text(value)?, analyzer);
        let typed = self.typed(field, pieces.clone(), begun, false)?;
        match self.index.part(name) {
            Some(Part::Shingles(size)) if typed.len() < size => return Ok(Box::new(EmptyQuery)),
            Some(Part::Beginnings(_)) => {
                let why = format!("field:[{name}] {NO_POSITIONS}; cannot run PhraseQuery");
                return Err(failed_to_create(why));
            }
            _ => {}
        }
        let plain = typed.iter().all(|step| step.length == 1 && step.ways.len() == 1);
        if (typed.len() > 1 || !plain) && !self.index.has_positions(field) {
            let several = |step: &Typed| {
                let mut words = step.ways.iter().flatten();
                words.any(|(_, words)| words.terms().len() > 1)
            };
            let kind = if typed.iter().any(several) { "MultiPhraseQuery" } else { "PhraseQuery" };
            return Err(failed_to_create(format!("field:[{name}] {NO_POSITIONS}; cannot run {kind}")));
        }
        if typed.is_empty() {
            return Ok(self.nothing_typed(all_if_empty));
        }
        if plain {
            let word = |step: Typed| step.ways.into_iter().flatten().map(move |(_, words)| (step.at, words));
            return Ok(self.placed(field, typed.into_iter().flat_map(word).collect(), slop));
        }
        if slop == 0 {
            return self.any_spelling(field, typed);
        }
        // Every way to write all of it is a loose phrase of its own.
        let typed = self.typed(field, pieces, begun, true)?;
        let paths = typed.iter().fold(1, |paths: usize, step| paths.saturating_mul(step.ways.len()));
        self.count(paths.saturating_mul(typed.len()))?;
        let first = typed[0].at;
        let mut all: Vec<(usize, Way)> = vec![(first, Vec::new())];
        let mut expected = first;
        for step in typed {
            let gap = step.at.saturating_sub(expected);
            expected = step.at + step.length;
            let longer = |(end, path): &(usize, Way), way: &Way| {
                let start = end + gap;
                let words = way.iter().map(|(at, words)| (start + at, words.clone()));
                let end = start + way.last().map_or(0, |(at, _)| at + 1);
                (end, path.iter().cloned().chain(words).collect())
            };
            let ways = |path| step.ways.iter().map(|way| longer(path, way)).collect::<Vec<_>>();
            all = all.iter().flat_map(ways).collect();
        }
        Ok(union(all.into_iter().map(|(_, path)| self.placed(field, path, slop)).collect()))
    }

    /// Words that stand in these places.
    pub(super) fn placed(&self, field: Field, mut words: Way, slop: u32) -> Box<dyn Query> {
        if words.len() == 1 {
            return match words.remove(0).1 {
                Wanted::These(terms) if terms.len() > 1 => Box::new(SameWordQuery::new(terms)),
                Wanted::These(terms) => match terms.into_iter().next() {
                    Some(only) => CachedTermQuery::boxed(only, IndexRecordOption::WithFreqs),
                    None => Box::new(EmptyQuery),
                },
                Wanted::Like { matcher, most, .. } => PatternQuery::boxed(field, matcher, Rewrite::Top(most)),
                _ => unreachable!("no other words are typed"),
            };
        }
        let term = |(at, words): &(usize, Wanted)| match words {
            Wanted::These(terms) if terms.len() == 1 => Some((*at, terms[0].clone())),
            _ => None,
        };
        if slop == 0
            && let Some(terms) = words.iter().map(term).collect::<Option<Vec<_>>>()
        {
            return Box::new(PrunedPhraseQuery::new(terms));
        }
        let place = |(at, words)| Place { offset: at as u32, words };
        Box::new(PositionalQuery(Phrase { field, places: words.into_iter().map(place).collect(), slop }))
    }

    /// What was typed, step by step, with all the ways to write each. The
    /// last word may only be the beginning of one, and then stands for so
    /// many. Words that can stand in one place are together, or `apart`.
    pub(super) fn typed(
        &self,
        field: Field,
        pieces: Vec<Piece>,
        begun: Option<usize>,
        apart: bool,
    ) -> Result<Vec<Typed>> {
        let steps = written_out(steps(pieces));
        let last = steps.len().saturating_sub(1);
        let typed = |(n, step)| self.typed_step(field, step, begun.filter(|_| n == last), apart);
        steps.into_iter().enumerate().map(typed).collect()
    }

    fn typed_step(&self, field: Field, step: Vec<Piece>, begun: Option<usize>, apart: bool) -> Result<Typed> {
        let word = |text: &str| Wanted::These(vec![Term::from_field_text(field, text)]);
        let beginning = |texts: &[&str], most: usize| {
            let states = texts.iter().map(|text| states_of(text)).fold(0, u32::saturating_add);
            let matcher = self.compile(states, |effort| prefixes(texts, false, effort))?;
            Ok::<_, Error>(Wanted::Like {
                field,
                matcher: Arc::new(matcher),
                most,
                too_many: TooMany::KeepFirst,
            })
        };
        let (mut at, mut length) = (0, 1);
        let mut short: Vec<String> = Vec::new();
        let mut ways: Vec<Way> = Vec::new();
        for piece in step {
            match piece {
                Piece::Word { position, text } => {
                    at = position;
                    short.push(text);
                }
                Piece::Any { position, length: typed, mut alternatives } => {
                    (at, length) = (position, typed);
                    // Whichever of them was typed, it is the same step.
                    alternatives.sort_unstable();
                    for mut way in alternatives {
                        if let [(0, _)] = &way[..] {
                            short.extend(way.pop().map(|(_, text)| text));
                            continue;
                        }
                        let last = way.len().saturating_sub(1);
                        let words = way.iter().enumerate().map(|(n, (at, text))| {
                            Ok((
                                *at,
                                match begun {
                                    Some(most) if n == last => beginning(&[text], most)?,
                                    _ => word(text),
                                },
                            ))
                        });
                        ways.push(words.collect::<Result<_>>()?);
                    }
                }
            }
        }
        self.count(short.len() + ways.iter().map(Vec::len).sum::<usize>())?;
        if !short.is_empty() {
            short.sort_unstable();
            short.dedup();
            let together = if apart { 1 } else { short.len() };
            let each = short.chunks(together).map(|texts| {
                let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
                let words = match begun {
                    Some(most) => beginning(&texts, most)?,
                    None => {
                        Wanted::These(texts.iter().map(|text| Term::from_field_text(field, text)).collect())
                    }
                };
                Ok(vec![(0, words)])
            });
            ways.splice(0..0, each.collect::<Result<Vec<Way>>>()?);
        }
        Ok(Typed { at, length, ways })
    }

    fn phrase_terms(
        &self,
        name: &str,
        field: Field,
        text: &str,
        analyzer: Option<&Analyzer>,
    ) -> Vec<(usize, Term)> {
        let words = match analyzer.or(self.index.mapper.quote_analyzer(name)) {
            Some(analyzer) => analyzer.words(text).into_iter().map(|t| (t.position, t.text)).collect(),
            None => self.index.tokens(name, text),
        };
        words.into_iter().map(|(at, word)| (at, Term::from_field_text(field, &word))).collect()
    }

    pub(super) fn match_phrase_prefix(&self, body: &Value) -> Result<Box<dyn Query>> {
        let known = [TEXT_OPTIONS, &["slop", "max_expansions"]].concat();
        let (name, value, options) = field_clause("match_phrase_prefix", body, "query", &known)?;
        let slop = slop(&options)?;
        let expansions = expansions(&options)?;
        let analyzer = self.named_analyzer(&options)?;
        let all = all_if_empty(&options)?;
        let query = self.lenient_field(name, || {
            self.phrase_prefix_field(name, value, slop, expansions, analyzer.as_ref(), all)
        })?;
        self.finish(&options, query)
    }

    /// A phrase whose last word is a prefix: "ball va" finds "ball valve".
    pub(super) fn phrase_prefix_field(
        &self,
        name: &str,
        value: &Value,
        slop: u32,
        expansions: u32,
        analyzer: Option<&Analyzer>,
        all_if_empty: bool,
    ) -> Result<Box<dyn Query>> {
        let (field, field_type) = self.index.field(name)?;
        if field_type != FieldType::Text {
            return Err(failed_to_create(format!(
                "Can only use phrase prefix queries on text fields - not on [{name}] which is {}",
                self.told_type(name)
            )));
        }
        if !self.index.is_old() {
            let how = (slop, Some(expansions as usize));
            return self.phrase_of(name, field, value, how, analyzer, all_if_empty);
        }
        let mut terms = self.phrase_terms(name, field, &scalar_text(value)?, analyzer);
        self.count(terms.len())?;
        if slop > 0 {
            return Err(not_yet("[match_phrase_prefix] with a [slop]"));
        }
        Ok(match terms.len() {
            0 => self.nothing_typed(all_if_empty),
            1 => Box::new(FuzzyTermQuery::new_prefix(terms.pop().expect("length checked").1, 0, true)),
            _ => {
                let mut query = PhrasePrefixQuery::new_with_offset(terms);
                query.set_max_expansions(expansions);
                FieldQuery::boxed(field, Box::new(query))
            }
        })
    }

    /// One text searched in several fields. `best_fields` (the default)
    /// scores a document by its best field plus `tie_breaker` times the
    /// others; `most_fields` adds the fields up.
    pub(super) fn multi_match(&self, body: &Value) -> Result<Box<dyn Query>> {
        let options = Options::body("multi_match", body)?;
        options.only(&[WORD_OPTIONS, &["query", "fields", "type", "slop", "tie_breaker"]].concat())?;
        let value = match options.get("query") {
            None => return Err(unreadable("No text specified for multi_match query")),
            Some(value @ (Value::Array(_) | Value::Object(_))) => {
                return Err(unreadable(format!(
                    "[multi_match] unknown token [{}] after [query]",
                    token(value)
                )));
            }
            Some(value) => value,
        };
        let kind = options.text("type")?.unwrap_or_else(|| "best_fields".into()).to_ascii_lowercase();
        let known = ["best_fields", "most_fields", "cross_fields", "phrase", "phrase_prefix", "bool_prefix"];
        if !known.contains(&kind.as_str()) {
            let why = format!("failed to parse [multi_match] query type [{kind}]. unknown type.");
            return Err(Problem::bad("parse_exception", why).into());
        }
        if options.has("fuzziness") && matches!(kind.as_str(), "cross_fields" | "phrase" | "phrase_prefix") {
            return Err(unreadable(format!("Fuzziness not allowed for type [{kind}]")));
        }
        if options.has("slop") && kind == "bool_prefix" {
            return Err(unreadable("[slop] not allowed for type [bool_prefix]"));
        }
        let (slop, expansions) = (slop(&options)?, expansions(&options)?);
        let fields = self.asked_fields(options.get("fields"))?;
        let mut matching = Matching::parse(self, &options)?;
        matching.prefix_last = kind == "bool_prefix";
        // A word is no number, so a field of numbers cannot match. That is an
        // error in Elasticsearch unless all fields are searched, and here
        // only for those who ask.
        matching.lenient = options.flag("lenient", true)?;
        let asked = options.has("lenient");
        let tie_breaker = options.float("tie_breaker")?;
        let analyzer = matching.analyzer.as_ref();
        let mut queries: Vec<Box<dyn Query>> = Vec::new();
        for (name, boost) in &fields {
            let query = match kind.as_str() {
                "phrase" => self.phrase_field(name, value, slop, analyzer, matching.all_if_empty),
                "phrase_prefix" => {
                    self.phrase_prefix_field(name, value, slop, expansions, analyzer, matching.all_if_empty)
                }
                _ => self.match_field(name, value, &matching),
            };
            let lenient = matching.lenient && (asked || !lacks_positions(&query));
            queries.push(boosted(or_nothing(lenient, query)?, *boost));
        }
        queries.retain(|query| !query.is::<EmptyQuery>());
        let summed = matches!(kind.as_str(), "most_fields" | "cross_fields" | "bool_prefix");
        let query = match (queries.len(), tie_breaker) {
            (0 | 1, _) => union(queries),
            (_, None) if summed => union(queries),
            (_, tie_breaker) => {
                Box::new(DisjunctionMaxQuery::with_tie_breaker(queries, tie_breaker.unwrap_or(0.0)))
            }
        };
        self.finish(&options, query)
    }

    /// The fields a clause names, or those it means by naming none.
    pub(super) fn asked_fields(&self, spec: Option<&Value>) -> Result<Vec<(String, f32)>> {
        let everything = match spec {
            None => true,
            Some(Value::Array(names)) => {
                names.is_empty() || names.iter().any(|name| name.as_str() == Some("*"))
            }
            Some(name) => name.as_str() == Some("*"),
        };
        if !everything {
            return self.index.expand_fields(spec);
        }
        if self.index.is_old() {
            return self.index.expand_fields(None);
        }
        // Flags are left out: any word would have to be read as one.
        let fields = self.index.mapper.all().filter(|field| is_searched_by_default(field));
        Ok(fields.map(|field| (field.name.clone(), 1.0)).collect())
    }

    pub(super) fn query_string(&self, body: &Value) -> Result<Box<dyn Query>> {
        let options = Options::body("query_string", body)?;
        options.only(&["query", "default_field", "fields", "default_operator"])?;
        let text = options.text("query")?;
        let text = text.ok_or_else(|| unreadable("[query_string] must be provided with a [query]"))?;
        let mut names: Vec<&str> = Vec::new();
        names.extend(options.get("default_field").and_then(Value::as_str));
        if let Some(Value::Array(fields)) = options.get("fields") {
            names.extend(fields.iter().filter_map(Value::as_str));
        }
        let mapper = &self.index.mapper;
        let (computed, stored): (Vec<_>, Vec<_>) = match names.is_empty() {
            true => (mapper.runtime_fields().filter(|field| is_searched(field)).collect(), Vec::new()),
            false => names
                .iter()
                .flat_map(|name| searched(mapper, name))
                .partition(|field| field.runtime.is_some()),
        };
        let defaults = match names.is_empty() {
            true => mapper.text_fields(),
            false => stored.into_iter().map(|field| field.field).collect(),
        };
        let is_lenient = names.is_empty();
        let parsed = parse_query_string(&text)?;
        let mut named = names;
        fields_named(&parsed, &mut named);
        // The parser would only see the lower ends of ranges.
        if let Some(name) = named.into_iter().find(|name| self.ends(name).is_some()) {
            return Err(not_yet(format!("[query_string] on the range field [{name}]")));
        }
        let mut parser = QueryParser::new(mapper.schema().clone(), defaults, mapper.tokenizers().clone());
        let conjunction = conjunction(&options, "default_operator")?;
        if conjunction {
            parser.set_conjunction_by_default();
        }
        if !computed.is_empty() || self.names_computed(&parsed) {
            let occur = if conjunction { Occur::Must } else { Occur::Should };
            let computed = computed.into_iter().map(|field| field.name.as_str()).collect();
            let query = self.written(parsed, &Unsaid { parser: &parser, occur, computed, is_lenient })?;
            return self.finish(&options, query);
        }
        let query = match parser.build_query_from_user_input_ast(parsed) {
            // There is nowhere to look for what names no field.
            Err(QueryParserError::NoDefaultFieldDeclared) => Box::new(EmptyQuery),
            Err(why) => return Err(unfit(format!("Failed to parse query [{text}]: {why}"))),
            Ok(query) => query,
        };
        self.finish(&options, query)
    }
}

/// Whether a field is among those that a pattern stands for in a query
/// string.
fn is_searched(field: &MappedField) -> bool {
    matches!(field.field_type, FieldType::Text | FieldType::Keyword)
}

/// The fields that a name in a query string stands for.
fn searched<'a>(mapper: &'a DocMapper, name: &'a str) -> impl Iterator<Item = &'a MappedField> {
    mapper.matching(name).filter(|field| !name.contains('*') || is_searched(field))
}

fn slop(options: &Options<'_>) -> Result<u32> {
    let slop = options.whole("slop")?.unwrap_or(0);
    u32::try_from(slop).map_err(|_| illegal("No negative slop allowed."))
}

/// How many words may stand for the last one of a phrase.
fn expansions(options: &Options<'_>) -> Result<u32> {
    let expansions = options.whole("max_expansions")?.unwrap_or(crate::fuzzy::MAX_EXPANSIONS as i32);
    let expansions = u32::try_from(expansions).map_err(|_| illegal("No negative maxExpansions allowed."))?;
    Ok(expansions.min(1024))
}

/// One way to write something: words and how far into it they stand.
pub(super) type Way = Vec<(usize, Wanted)>;

/// A step of what was typed, with all the ways to write it.
pub(super) struct Typed {
    /// Its place in what was typed.
    pub at: usize,
    /// The places it takes up there.
    pub length: usize,
    pub ways: Vec<Way>,
}

/// Tokens an analyzer puts in the same place (a word and the phrases or
/// prefixes that start with it) are one step of the query.
fn steps(pieces: Vec<Piece>) -> Vec<Vec<Piece>> {
    let mut steps: Vec<Vec<Piece>> = Vec::new();
    let mut previous = None;
    for piece in pieces {
        let position = match &piece {
            Piece::Word { position, .. } | Piece::Any { position, .. } => *position,
        };
        match steps.last_mut() {
            Some(step) if previous == Some(position) => step.push(piece),
            _ => steps.push(vec![piece]),
        }
        previous = Some(position);
    }
    steps
}

/// The same steps with what a rule replaced in only one way written out,
/// as if it had been typed like this.
fn written_out(steps: Vec<Vec<Piece>>) -> Vec<Vec<Piece>> {
    let mut out = Vec::with_capacity(steps.len());
    let (mut more, mut less) = (0, 0);
    for mut step in steps {
        for piece in &mut step {
            let (Piece::Word { position, .. } | Piece::Any { position, .. }) = piece;
            *position = *position + more - less;
        }
        match &step[..] {
            [Piece::Any { position, length, alternatives }] if alternatives.len() == 1 => {
                let word = |(at, text): &(usize, String)| {
                    vec![Piece::Word { position: position + at, text: text.clone() }]
                };
                out.extend(alternatives[0].iter().map(word));
                more += alternatives[0].last().map_or(0, |(at, _)| at + 1);
                less += length;
            }
            _ => out.push(step),
        }
    }
    out
}

/// The text of a piece, when it is a single word.
fn step_text(piece: &Piece) -> &str {
    match piece {
        Piece::Word { text, .. } => text,
        Piece::Any { .. } => "",
    }
}

/// Phrases of `min` to `max` adjacent typed words, for analyzers that make
/// them. The index holds words and positions, so a phrase token is found as
/// those words side by side.
pub(super) fn side_by_side(
    steps: &[Vec<Piece>],
    field: Field,
    min: usize,
    max: usize,
) -> Vec<Box<dyn Query>> {
    let mut out: Vec<Box<dyn Query>> = Vec::new();
    let mut run: Vec<(usize, &str)> = Vec::new();
    let mut flush = |run: &mut Vec<(usize, &str)>| {
        for start in 0..run.len() {
            for size in min.max(2)..=max.min(run.len() - start) {
                let terms = run[start..start + size].iter().enumerate();
                let terms = terms.map(|(at, (_, text))| (at, Term::from_field_text(field, text)));
                out.push(Box::new(PrunedPhraseQuery::new(terms.collect())));
            }
        }
        run.clear();
    };
    for step in steps {
        match &step[..] {
            [Piece::Word { position, text }] if run.last().is_none_or(|(p, _)| p + 1 == *position) => {
                run.push((*position, text));
            }
            [Piece::Word { position, text }] => {
                flush(&mut run);
                run.push((*position, text));
            }
            _ => flush(&mut run),
        }
    }
    flush(&mut run);
    out
}
