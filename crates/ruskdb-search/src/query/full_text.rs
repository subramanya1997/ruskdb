//! Clauses that analyze their text: `match` and its relatives.

use std::sync::Arc;

use ruskdb_analysis::{Analyzer, Expansion, Piece};
use ruskdb_common::{Error, FieldType, Part, Problem, Result};
use ruskdb_split::MappedField;
use serde_json::Value;
use tantivy::Term;
use tantivy::query::{AllQuery, BooleanQuery, EmptyQuery, Occur, Query, QueryParser, QueryParserError};
use tantivy::query_grammar::{UserInputAst, UserInputLeaf};
use tantivy::schema::{Field, IndexRecordOption};

use super::automaton::{prefixes, states_of};
use super::beginnings::Lengths;
use super::compound::{combined, with_beside};
use super::constant::{ConstantQuery, everything_scored};
use super::guarded::union;
use super::kinds::Shingling;
use super::options::{
    Fuzziness, Minimum, Options, conjunction, failed_to_create, field_clause, illegal, not_yet, scalar_text,
    token, unfit, unreadable,
};
use super::pattern::{PatternQuery, Rewrite, boosted};
use super::phrases::{Phrase, Place};
use super::positions::{PositionalQuery, TooMany, Wanted};
use super::same_word::SameWordQuery;
use super::shingles::{ADJACENT_WORDS_BOOST, Made, ShingledPhrase, ShingledQuery, ShingledWord, Sizes, runs};
use super::similarity::FieldQuery;
use super::steps::{Finder, side_by_side, steps, written_out};
use super::telling::{BegunQuery, BestOf};
use super::term_level::reach_options;
use super::{Building, pieces_by};
use crate::describe::value_of;
use crate::fuzzy::{Reach, ScoredFuzzyQuery};
use crate::limits::{fields_named, parse_query_string};
use crate::phrase::PrunedPhraseQuery;
use crate::term::CachedTermQuery;
use crate::together::Together;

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

fn as_phrase(words: Vec<(usize, Term)>) -> Box<dyn Query> {
    Box::new(PrunedPhraseQuery::new(words))
}

/// The shingles an analyzer makes beside the words themselves.
fn shingles_beside_words(expansion: Option<Expansion>) -> Option<Sizes> {
    match expansion {
        Some(Expansion::Shingle { min, max, unigrams: true }) => Some(Sizes { min, max }),
        _ => None,
    }
}

/// Longer shingles add nothing to the score of a word.
const LONGEST_SHINGLE: usize = 16;

/// The word of the first step with the shingles that begin with it, if any.
fn shingled_word(
    field: Field,
    steps: &[Vec<Piece>],
    typed: Sizes,
    sizes: Sizes,
    splits: &Arc<Together>,
) -> Option<Box<dyn Query>> {
    let mut words: Vec<Term> = Vec::new();
    let mut expected = None;
    for step in steps.iter().take(typed.max.min(LONGEST_SHINGLE)) {
        match &step[..] {
            [Piece::Word { position, text }] if expected.is_none_or(|at| at == *position) => {
                words.push(Term::from_field_text(field, text));
                expected = Some(position + 1);
            }
            _ => break,
        }
    }
    if typed.within(words.len()) == 0 {
        return None;
    }
    Some(ShingledWord::boxed(words, typed.min, sizes, splits))
}

/// Words in these places and the shingles of all that are neighbours, if
/// there are any.
fn shingled_phrase(
    field: Field,
    words: &Way,
    sizes: Sizes,
    slop: u32,
    splits: &Arc<Together>,
) -> Option<Box<dyn Query>> {
    let term = |(at, words): &(usize, Wanted)| match words {
        Wanted::These(terms) if terms.len() == 1 => Some((*at, terms[0].clone())),
        _ => None,
    };
    let terms = words.iter().map(term).collect::<Option<Vec<_>>>()?;
    let runs = runs(&terms);
    if runs.iter().all(|run| sizes.within(*run) == 0) {
        return None;
    }
    // An exact phrase counts once for each shingle in its first place too.
    let times = if slop == 0 { 1 + sizes.within(runs[0]) as u32 } else { 1 };
    let place = |(at, words): &(usize, Wanted)| Place { offset: *at as u32, words: words.clone() };
    let phrase = Phrase { field, places: words.iter().map(place).collect(), slop, times };
    Some(ShingledPhrase::boxed(terms, sizes, PositionalQuery::boxed(phrase, splits), splits))
}

/// How the words of a text are looked for.
#[derive(Clone)]
pub(super) struct Matching<'a> {
    pub conjunction: bool,
    pub fuzziness: Fuzziness,
    /// All but the edits, which depend on the word.
    pub reach: Reach,
    /// Near words all score the same.
    pub flat: bool,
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

    /// Words as they are, joined by one operator.
    pub fn plain(conjunction: bool, analyzer: Option<Analyzer>) -> Self {
        Self {
            conjunction,
            fuzziness: Fuzziness::Exact,
            reach: Reach::edits(0),
            flat: false,
            minimum: None,
            lenient: false,
            analyzer,
            all_if_empty: true,
            prefix_last: false,
            synonyms_as_phrases: true,
        }
    }

    fn reach_of(&self, edits: u8) -> Reach {
        Reach { edits, ..self.reach }
    }

    pub fn near(&self, term: Term, edits: u8, splits: &Arc<Together>) -> Box<dyn Query> {
        let near = Box::new(ScoredFuzzyQuery::new(term, self.reach_of(edits), splits));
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
    pub(super) fn pieces_of(
        &self,
        name: &str,
        text: &str,
        analyzer: Option<&Analyzer>,
    ) -> Result<Vec<Piece>> {
        let pieces = match analyzer {
            Some(analyzer) => pieces_by(analyzer, text),
            None => self.index.pieces(name, text),
        }?;
        if self.index.is_old() || self.index.part(name).is_some() {
            return Ok(pieces);
        }
        let analyzer = analyzer.or(self.index.mapper.search_analyzer(name));
        Ok(match Lengths::of(analyzer.and_then(Analyzer::expansion)) {
            Some(typed) => typed.cut_all(pieces, self.index.beginnings(name)),
            None => pieces,
        })
    }

    /// Whether the last word of a text goes up to its end, and may go on.
    fn ends_in_word(&self, name: &str, text: &str, analyzer: Option<&Analyzer>) -> bool {
        let words = self.index.spans(name, analyzer, text);
        words.iter().map(|word| word.range.end).max() == Some(text.len())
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

    pub(super) fn match_words(
        &self,
        name: &str,
        value: &Value,
        matching: &Matching<'_>,
    ) -> Result<Box<dyn Query>> {
        let Found { each, beside } = self.found_in(name, value, matching)?;
        Ok(with_beside(self.together(each, matching)?, beside))
    }

    /// What finds each word of a text in a field.
    pub(super) fn found_in(&self, name: &str, value: &Value, matching: &Matching<'_>) -> Result<Found> {
        let field_type = self.index.type_of(name)?;
        self.searchable(name, if matching.prefix_last { "match_bool_prefix" } else { "match" })?;
        if field_type == FieldType::Text {
            return self.words_of(name, self.index.field(name)?.0, value, matching);
        }
        // Everything else is one value, unless the clause brings its own
        // idea of what a word is.
        let mapped = self.index.mapped(name);
        let splits = mapped.is_some_and(|field| field.splits_queries);
        // Values of an object's keys are only found as a whole.
        let begins = matching.prefix_last && !mapped.is_some_and(MappedField::is_flattened);
        let words = match &matching.analyzer {
            Some(analyzer) => analyzer.words(&scalar_text(value)?).into_iter().map(|t| t.text).collect(),
            None if splits => scalar_text(value)?.split_whitespace().map(str::to_string).collect(),
            None => Vec::new(),
        };
        let constant = self.constant(name);
        let one = |value: &Value, is_last: bool| -> Result<Box<dyn Query>> {
            let text = scalar_text(value)?;
            let edits = matching.fuzziness.edits(&text);
            if let Some(constant) = &constant {
                return match matching.fuzziness {
                    Fuzziness::Exact => self.exact(name, value),
                    _ if matching.prefix_last && is_last => self.exact(name, value),
                    _ if constant.is_mapped() => {
                        let reach = matching.reach_of(edits);
                        Ok(constant.that(|value| reach.takes(&text, value)))
                    }
                    _ => Err(self.only_for_words(name)),
                };
            }
            match field_type {
                FieldType::Keyword if begins && is_last && self.computed(name).is_none() => {
                    self.starting(name, text, false, Rewrite::Constant)
                }
                FieldType::Keyword if edits > 0 => {
                    let reach = matching.reach_of(edits);
                    if let Some(field) = self.computed(name) {
                        return Ok(self.computed_near(field, text, reach));
                    }
                    self.whole_words(name, "fuzzy", &text)?;
                    let field = self.index.field(name)?.0;
                    let text = self.index.keyword(name, text);
                    let term = Term::from_field_text(field, &text);
                    if self.is_only_in_column(name)? {
                        return Ok(self.near_in_column(name, term, reach));
                    }
                    Ok(matching.near(term, edits, self.splits()))
                }
                FieldType::Keyword => self.exact(name, value),
                _ if matching.fuzziness != Fuzziness::Exact && !self.index.is_old() => {
                    Err(self.only_for_words(name))
                }
                _ => self.exact(name, value),
            }
        };
        if matching.analyzer.is_none() && !splits {
            return Ok(Found::plain(vec![one(value, true)?]));
        }
        let words: Vec<String> = words;
        let last = words.len().saturating_sub(1);
        let each = words.into_iter().enumerate();
        let each: Result<Vec<_>> = each.map(|(n, word)| one(&Value::String(word), n == last)).collect();
        Ok(Found::plain(each?))
    }

    /// What is typed with mistakes is a word.
    fn only_for_words(&self, name: &str) -> Error {
        failed_to_create(format!(
            "Can only use fuzzy queries on keyword and text fields - not on [{name}] which is {}",
            self.told_type(name)
        ))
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
                    return Ok(combined(all, 0));
                }
            }
        }
        let clauses = each.into_iter().map(|query| (occur, query)).collect();
        Ok(combined(clauses, required))
    }

    /// What finds each word of a text.
    pub(super) fn words_of(
        &self,
        name: &str,
        field: Field,
        value: &Value,
        matching: &Matching<'_>,
    ) -> Result<Found> {
        let text = scalar_text(value)?;
        let steps = steps(self.pieces_of(name, &text, matching.analyzer.as_ref())?);
        // Ways to say it in several words are taken as begun in any case.
        let several = |piece: &Piece| match piece {
            Piece::Word { .. } => false,
            Piece::Any { length, alternatives, .. } => {
                *length > 1 || alternatives.iter().any(|way| way.len() > 1)
            }
        };
        let goes_on = || {
            self.index.is_old()
                || steps.iter().flatten().any(several)
                || self.ends_in_word(name, &text, matching.analyzer.as_ref())
        };
        let ended = matching.prefix_last && !goes_on();
        let ended = ended.then(|| Matching { prefix_last: false, ..matching.clone() });
        let matching = ended.as_ref().unwrap_or(matching);
        let index_expansion = self.index.mapper.index_expansion(name);
        let search_expansion = match &matching.analyzer {
            Some(analyzer) => analyzer.expansion(),
            None => self.index.mapper.search_expansion(name),
        };
        let shingled = self.shingles(name);
        let typed_shingles = Made::of(search_expansion).filter(|_| !self.index.is_old());
        // Words have to be the whole value where only that is known.
        if !self.index.is_old() && !self.index.in_dictionary(name)? {
            let words = steps.iter().flatten().filter_map(|piece| match piece {
                Piece::Word { text, .. } => Some(self.exact(name, &text.as_str().into())),
                Piece::Any { .. } => None,
            });
            return Ok(Found::plain(words.collect::<Result<_>>()?));
        }
        // Where there are only shingles, on one side at least, words count
        // side by side.
        if let Some(how) = Shingling::between(shingled, typed_shingles) {
            if matching.fuzziness != Fuzziness::Exact && self.index.part(name).is_some() {
                return Err(not_yet(format!("[fuzziness] on the field [{name}]")));
            }
            let each = self.match_shingles(name, &text, matching, how)?;
            return Ok(Found::plain(each));
        }
        if let (true, Some(Expansion::Shingle { min, max, unigrams: false })) =
            (self.index.is_old(), index_expansion)
        {
            let shared = match search_expansion {
                Some(Expansion::Shingle { min: typed_min, max: typed_max, .. }) => {
                    side_by_side(&steps, field, (min.max(typed_min), max.min(typed_max)), as_phrase)
                }
                _ => Vec::new(),
            };
            let occur = if matching.conjunction { Occur::Must } else { Occur::Should };
            let each: Vec<_> = shared.into_iter().map(|query| (occur, query)).collect();
            return Ok(Found::plain(vec![match each.len() {
                0 => Box::new(EmptyQuery),
                // These never heeded a minimum.
                _ => Box::new(BooleanQuery::new(each)),
            }]));
        }
        let sizes = shingles_beside_words(index_expansion).filter(|_| !self.index.is_old());
        let long = |query| match sizes {
            Some(sizes) => ShingledQuery::boxed(field, sizes, query, self.splits()),
            None => query,
        };
        // Typed words that stand side by side in a document count for more,
        // as their shingles would have.
        let typed = shingles_beside_words(search_expansion);
        let finder = Finder {
            name,
            field,
            matching,
            splits: self.splits(),
            indexed: index_expansion,
            searched: search_expansion,
            shingled,
            placeless: self.index.mapped(name).is_some_and(|field| field.placeless),
            alone: steps.len() == 1 && self.index.is_old(),
        };
        let each = if self.index.is_old() {
            let each = steps.iter().enumerate();
            each.map(|(n, step)| finder.best_of(step, n + 1 == steps.len())).collect()
        } else {
            let steps = written_out(steps.clone(), Lengths::of(search_expansion).is_some());
            let last = steps.len().saturating_sub(1);
            let shingled =
                |n: usize| shingled_word(field, &steps[n..], sizes?.shared(typed?), sizes?, self.splits());
            let shingled: Vec<_> = (0..steps.len()).map(shingled).collect();
            let each = steps.into_iter().enumerate().zip(shingled);
            each.map(|((n, step), shingled)| {
                let plain = long(self.step(&finder, step, n == last)?);
                Ok(match shingled {
                    Some(word) if matching.fuzziness == Fuzziness::Exact => word,
                    Some(word) => BestOf::boxed(vec![word, plain], 0.0),
                    None => plain,
                })
            })
            .collect::<Result<Vec<_>>>()?
        };
        let each = each.into_iter().map(|clause| self.index.scored(name, clause)).collect();
        // In older indexes such words add something of their own, and select
        // nothing.
        let beside = match (index_expansion, search_expansion) {
            (
                Some(Expansion::Shingle { min, max, unigrams: true }),
                Some(Expansion::Shingle { min: typed_min, max: typed_max, .. }),
            ) if self.index.is_old() => {
                side_by_side(&steps, field, (min.max(typed_min), max.min(typed_max)), as_phrase)
            }
            _ => Vec::new(),
        };
        let beside = beside.into_iter().map(|phrase| boosted(phrase, ADJACENT_WORDS_BOOST));
        Ok(Found { each, beside: beside.collect() })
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
        let field_type = self.index.type_of(name)?;
        self.searchable(name, "match_phrase")?;
        if field_type != FieldType::Text {
            let Some(analyzer) = analyzer.filter(|_| !self.index.is_old()) else {
                return self.exact(name, value);
            };
            let mut words = analyzer.words(&scalar_text(value)?);
            return match (words.pop(), words.is_empty()) {
                (None, _) => Ok(self.nothing_typed(all_if_empty)),
                (Some(only), true) => self.exact(name, &Value::String(only.text)),
                _ => Err(failed_to_create(format!(
                    "Can only use phrase queries on text fields - not on [{name}] which is of type [{}]",
                    self.type_name(name)
                ))),
            };
        }
        let (field, text) = (self.index.field(name)?.0, scalar_text(value)?);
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
            _ => FieldQuery::loose(field, terms, slop),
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
        if let Some(Part::Beginnings(_)) = self.index.part(name) {
            let why = format!("field:[{name}] {NO_POSITIONS}; cannot run PhraseQuery");
            return Err(failed_to_create(why));
        }
        let analyzer = analyzer.or(self.index.mapper.quote_analyzer(name));
        let expansion = match (self.index.part(name), analyzer) {
            (None, Some(analyzer)) => analyzer.expansion(),
            _ => self.index.mapper.search_expansion(name),
        };
        let text = scalar_text(value)?;
        let shingled = self.shingles(name);
        if let Some(how) = Shingling::between(shingled, Made::of(expansion)) {
            let phrase = self.phrase_of_shingles(name, &text, (slop, begun), analyzer, how)?;
            return Ok(phrase.unwrap_or_else(|| self.nothing_typed(all_if_empty)));
        }
        let pieces = self.pieces_of(name, &text, analyzer)?;
        let typed = self.typed(name, field, pieces.clone(), begun, false)?;
        let plain = typed.iter().all(|step| step.length == 1 && step.ways.len() == 1);
        if (typed.len() > 1 || !plain) && self.index.refuses_positions(name, field) {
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
        // A phrase in a `search_as_you_type` field is weighed as the shingles
        // of as many words, which are a part of the field.
        let most = self.index.most_side_by_side(name).min(typed.len());
        if most > 1 && !self.index.is_old() && slop == 0 && has_no_gap(&typed) {
            let part = format!("{name}._{most}gram");
            return self.words_in_order(&part, field, value, (slop, begun), analyzer, all_if_empty);
        }
        let index_expansion = self.index.mapper.index_expansion(name);
        let sizes = shingles_beside_words(index_expansion).filter(|_| !self.index.is_old());
        let long = |query| match sizes {
            Some(sizes) => ShingledQuery::boxed(field, sizes, query, self.splits()),
            None => query,
        };
        if let (true, Some(lengths), None, [step]) = (plain, self.index.beginnings(name), begun, &typed[..]) {
            // It is no different from a word in `match`.
            let words = step.ways.iter().flatten().flat_map(|(_, words)| words.terms());
            let mut each: Vec<_> =
                words.map(|word| self.beginning(field, lengths, &value_of(word))).collect();
            return Ok(if each.len() == 1 { each.remove(0) } else { BestOf::boxed(each, 0.0) });
        }
        if plain {
            let word = |step: Typed| step.ways.into_iter().flatten().map(move |(_, words)| (step.at, words));
            let words: Way = typed.into_iter().flat_map(word).collect();
            // An analyzer may leave several words as one.
            if let (Some(_), [(_, Wanted::These(only))]) = (shingled, &words[..])
                && let [text] = &only.iter().map(value_of).collect::<Vec<_>>()[..]
                && text.contains(' ')
            {
                return self.exact_shingle(name, text);
            }
            let shared = sizes.zip(shingles_beside_words(expansion)).map(|(a, b)| a.shared(b));
            if let Some(phrase) =
                shared.and_then(|sizes| shingled_phrase(field, &words, sizes, slop, self.splits()))
            {
                return Ok(long(phrase));
            }
            return Ok(long(self.placed(field, words, slop)));
        }
        if slop == 0 {
            return Ok(long(self.any_spelling(field, typed)?));
        }
        // Every way to write all of it is a loose phrase of its own.
        let typed = self.typed(name, field, pieces, begun, true)?;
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
        Ok(long(union(all.into_iter().map(|(_, path)| self.placed(field, path, slop)).collect())))
    }

    /// Words that stand in these places.
    pub(super) fn placed(&self, field: Field, mut words: Way, slop: u32) -> Box<dyn Query> {
        if words.len() == 1 {
            return match words.remove(0).1 {
                Wanted::These(terms) if terms.len() > 1 => SameWordQuery::boxed(terms),
                Wanted::These(terms) => match terms.into_iter().next() {
                    Some(only) => CachedTermQuery::boxed(only, IndexRecordOption::WithFreqs),
                    None => Box::new(EmptyQuery),
                },
                Wanted::Like { matcher, most, .. } => {
                    PatternQuery::boxed(field, matcher, Rewrite::Top(most), self.splits())
                }
                every @ Wanted::Every { .. } => self.counted_as_one(field, every),
                _ => unreachable!("no other words are typed"),
            };
        }
        let term = |(at, words): &(usize, Wanted)| match words {
            Wanted::These(terms) if terms.len() == 1 => Some((*at, terms[0].clone())),
            _ => None,
        };
        // Where all words of a value are in one place none follows another.
        if !self.index.has_positions(field) {
            return Box::new(EmptyQuery);
        }
        if slop == 0
            && let Some(terms) = words.iter().map(term).collect::<Option<Vec<_>>>()
        {
            return Box::new(PrunedPhraseQuery::new(terms));
        }
        let place = |(at, words)| Place { offset: at as u32, words };
        let places = words.into_iter().map(place).collect();
        PositionalQuery::boxed(Phrase { field, places, slop, times: 1 }, self.splits())
    }

    /// What was typed, step by step, with all the ways to write each. The
    /// last word may only be the beginning of one, and then stands for so
    /// many. Words that can stand in one place are together, or `apart`.
    pub(super) fn typed(
        &self,
        name: &str,
        field: Field,
        pieces: Vec<Piece>,
        begun: Option<usize>,
        apart: bool,
    ) -> Result<Vec<Typed>> {
        let steps = written_out(steps(pieces), false);
        let last = steps.len().saturating_sub(1);
        let typed = |(n, step)| self.typed_step(name, field, step, begun.filter(|_| n == last), apart);
        steps.into_iter().enumerate().map(typed).collect()
    }

    /// At most so many words that begin with any of `texts`.
    pub(super) fn beginning_of(&self, field: Field, texts: &[&str], most: usize) -> Result<Wanted> {
        let states = texts.iter().map(|text| states_of(text)).fold(0, u32::saturating_add);
        let matcher = self.compile(states, |effort| prefixes(texts, false, effort))?;
        Ok(Wanted::Like { field, matcher: Arc::new(matcher), most, too_many: TooMany::KeepFirst })
    }

    pub(super) fn typed_step(
        &self,
        name: &str,
        field: Field,
        step: Vec<Piece>,
        begun: Option<usize>,
        apart: bool,
    ) -> Result<Typed> {
        let beginnings = self.index.beginnings(name);
        let words = |texts: &[&str], begun: Option<usize>| match (beginnings, begun) {
            (Some(lengths), begun) => self.with_beginnings(field, lengths, texts, begun.is_some()),
            (None, Some(most)) => self.beginning_of(field, texts, most),
            (None, None) => {
                Ok(Wanted::These(texts.iter().map(|text| Term::from_field_text(field, text)).collect()))
            }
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
                        let each = way.iter().enumerate();
                        let each = each
                            .map(|(n, (at, text))| Ok((*at, words(&[text], begun.filter(|_| n == last))?)));
                        ways.push(each.collect::<Result<_>>()?);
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
                Ok(vec![(0, words(&texts, begun)?)])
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
        if self.index.type_of(name)? != FieldType::Text {
            let holder = self.index.mapped(name).map_or(name, |field| &field.name);
            return Err(failed_to_create(format!(
                "Can only use phrase prefix queries on text fields - not on [{holder}] which is {}",
                self.told_type(name)
            )));
        }
        let field = self.index.field(name)?.0;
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
            1 => BegunQuery::boxed(terms.pop().expect("length checked").1, 0),
            _ => FieldQuery::begun(field, terms, expansions),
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
        let given = options.get("fields");
        let is_said = given.is_some_and(|names| names.as_array().is_none_or(|names| !names.is_empty()));
        let (mut fields, everywhere) = match is_said || self.index.is_old() {
            true => (self.asked_fields(given)?, true),
            false => self.default_fields()?,
        };
        if kind == "cross_fields" {
            self.as_one(&mut fields);
        }
        let mut matching = Matching::parse(self, &options)?;
        matching.prefix_last = kind == "bool_prefix";
        // A word is no number, so a field of numbers cannot match. That is an
        // error in Elasticsearch unless all fields are searched, and here
        // only for those who ask, or who name none in a clause.
        matching.lenient = options.flag("lenient", everywhere)?;
        let asked = options.has("lenient");
        let tie_breaker = options.float("tie_breaker")?;
        if kind == "cross_fields" && !self.index.is_old() {
            let query = self.across(&fields, value, &matching, tie_breaker.unwrap_or(0.0))?;
            return self.finish(&options, query.unwrap_or_else(|| self.nothing_typed(matching.all_if_empty)));
        }
        let analyzer = matching.analyzer.as_ref();
        let mut queries: Vec<Box<dyn Query>> = Vec::new();
        let mut everything = !fields.is_empty();
        for (name, boost) in &fields {
            let elsewhere = self.reaching(name);
            let there = elsewhere.as_ref().unwrap_or(self);
            let query = match kind.as_str() {
                "phrase" => there.phrase_field(name, value, slop, analyzer, matching.all_if_empty),
                "phrase_prefix" => {
                    there.phrase_prefix_field(name, value, slop, expansions, analyzer, matching.all_if_empty)
                }
                _ => there.match_field(name, value, &matching),
            };
            let lenient = matching.lenient && (asked || !lacks_positions(&query));
            let query = there.of_documents(name, or_nothing(lenient, query)?);
            everything &= query.is::<AllQuery>();
            let query = if fields.len() > 1 { everything_scored(query) } else { query };
            let query = self.joined_in(there.on(name, || None, query), there.index.level());
            queries.push(boosted(query, *boost));
        }
        queries.retain(|query| !query.is::<EmptyQuery>());
        if everything && kind == "cross_fields" {
            // The fields are as one, and no word was looked for in it.
            queries = vec![Box::new(AllQuery)];
        }
        let summed = matches!(kind.as_str(), "most_fields" | "cross_fields" | "bool_prefix");
        let query = match (queries.len(), tie_breaker) {
            (0 | 1, _) => union(queries),
            (_, None) if summed => union(queries),
            (_, tie_breaker) => BestOf::boxed(queries, tie_breaker.unwrap_or(0.0)),
        };
        self.finish(&options, query)
    }

    /// The fields a clause names, or all if it names none.
    pub(super) fn asked_fields(&self, spec: Option<&Value>) -> Result<Vec<(String, f32)>> {
        let all = match spec {
            None => true,
            Some(Value::Array(names)) if self.index.is_old() => {
                names.is_empty() || names.contains(&"*".into())
            }
            Some(Value::Array(names)) => names.is_empty(),
            Some(name) => self.index.is_old() && name == "*",
        };
        match (all, self.index.is_old()) {
            (false, _) => self.expanded(spec),
            (true, true) => self.index.expand_fields(None),
            (true, false) => self.expanded(Some(&Value::from("*"))),
        }
    }

    /// A query string as tantivy reads it, for indexes of older formats.
    pub(super) fn older_query_string(&self, options: &Options<'_>, text: &str) -> Result<Box<dyn Query>> {
        let mut names: Vec<&str> = Vec::new();
        names.extend(options.get("default_field").and_then(Value::as_str));
        if let Some(Value::Array(fields)) = options.get("fields") {
            names.extend(fields.iter().filter_map(Value::as_str));
        }
        let mapper = &self.index.mapper;
        let defaults = match names.is_empty() {
            true => mapper.text_fields(),
            false => names.iter().filter_map(|name| Some(mapper.field(name)?.0)).collect(),
        };
        let parsed = parse_query_string(text)?;
        let mut named = names;
        fields_named(&parsed, false, &mut named);
        // The parser would only see the lower ends of ranges.
        if let Some(name) = named.iter().find(|name| self.ends(name).is_some()) {
            return Err(not_yet(format!("[query_string] on the range field [{name}]")));
        }
        let is_shape = |name: &&&str| mapper.field(name).is_some_and(|(_, kind)| kind.is_geometry());
        if let Some(name) = named.iter().find(is_shape) {
            let kind = self.type_name(name);
            return Err(not_yet(format!("[query_string] on the {kind} field [{name}]")));
        }
        fields_named(&parsed, true, &mut named);
        if let Some(name) = named.iter().find(|name| mapper.keyed(name).is_some()) {
            return Err(not_yet(format!("[query_string] on [{name}], a key of a flattened field")));
        }
        if let Some(name) = named.iter().find(|name| self.computed(name).is_some()) {
            return Err(not_yet(format!("[query_string] on the runtime field [{name}]")));
        }
        let mut parser = QueryParser::new(mapper.schema().clone(), defaults, mapper.tokenizers().clone());
        let conjunction = conjunction(options, "default_operator")?;
        if conjunction {
            parser.set_conjunction_by_default();
        }
        let has_objects = self.asks_for_objects(&parsed);
        let query = match parser.build_query_from_user_input_ast(parsed.clone()) {
            // There is nowhere to look for what names no field.
            Err(QueryParserError::NoDefaultFieldDeclared) => Box::new(EmptyQuery),
            Err(why) => return Err(unfit(format!("Failed to parse query [{text}]: {why}"))),
            Ok(_) if has_objects => self.with_objects(&parser, conjunction, parsed)?,
            Ok(query) => query,
        };
        self.finish(options, query)
    }

    /// Whether a query string asks if there is anything under a name that is
    /// not a field with a column, the only ones that tantivy can tell it of.
    fn asks_for_objects(&self, ast: &UserInputAst) -> bool {
        match ast {
            UserInputAst::Clause(clauses) => clauses.iter().any(|(_, ast)| self.asks_for_objects(ast)),
            UserInputAst::Boost(ast, _) => self.asks_for_objects(ast),
            UserInputAst::Leaf(leaf) => match &**leaf {
                UserInputLeaf::Exists { field } => {
                    let schema = self.index.mapper.schema();
                    let field = schema.get_field(field).map(|field| schema.get_field_entry(field));
                    !field.is_ok_and(|entry| entry.is_fast())
                }
                _ => false,
            },
        }
    }

    /// What the parser makes of a query string that asks for such.
    fn with_objects(
        &self,
        parser: &QueryParser,
        conjunction: bool,
        ast: UserInputAst,
    ) -> Result<Box<dyn Query>> {
        if !self.asks_for_objects(&ast) {
            return parser.build_query_from_user_input_ast(ast).map_err(|why| unfit(why.to_string()));
        }
        Ok(match ast {
            UserInputAst::Clause(clauses) => {
                let otherwise = if conjunction { Occur::Must } else { Occur::Should };
                let mut each = Vec::new();
                for (occur, ast) in clauses {
                    let may_be_empty = !self.asks_for_objects(&ast);
                    let query = self.with_objects(parser, conjunction, ast)?;
                    // Words that no field keeps ask for nothing.
                    if !(may_be_empty && query.is::<EmptyQuery>()) {
                        each.push((occur.unwrap_or(otherwise), query));
                    }
                }
                Box::new(BooleanQuery::new(each))
            }
            UserInputAst::Boost(ast, boost) => {
                boosted(self.with_objects(parser, conjunction, *ast)?, boost.into_inner() as f32)
            }
            UserInputAst::Leaf(leaf) => match *leaf {
                UserInputLeaf::Exists { field } => everything_scored(self.exists_called(&field)?),
                _ => unreachable!("only these ask for objects"),
            },
        })
    }
}

/// What finds the words of a text in a field.
pub(super) struct Found {
    /// One clause for each step of what was typed.
    pub each: Vec<Box<dyn Query>>,
    /// What only adds to the score.
    pub beside: Vec<Box<dyn Query>>,
}

impl Found {
    fn plain(each: Vec<Box<dyn Query>>) -> Self {
        Self { each, beside: Vec::new() }
    }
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

/// Whether a single word follows on the other, however it may be written.
fn has_no_gap(typed: &[Typed]) -> bool {
    let single = |step: &Typed| step.length == 1 && step.ways.iter().all(|words| words.len() == 1);
    typed.iter().all(single) && typed.windows(2).all(|pair| pair[0].at + 1 == pair[1].at)
}
