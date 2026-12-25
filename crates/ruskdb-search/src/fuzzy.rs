//! A fuzzy word that scores like the words it stands for.
//!
//! Tantivy's fuzzy query gives every match the same flat score, so a typo
//! contributes nothing to ranking. This one looks up the indexed words
//! within the allowed edits, then scores a document by the best of them
//! with the usual relevance formula, weighted down a little for each edit.
//! The word itself, when it is indexed, is one of them at full weight.
//!
//! All of them are scored as if they were as common as the most common one.
//! Otherwise a rare misspelling, or a neighbouring part number that occurs
//! once, would outscore the word that was actually typed. Elasticsearch
//! blends frequencies the same way.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use smallvec::{SmallVec, smallvec};
use tantivy::index::SegmentId;
use tantivy::query::{
    Bm25StatisticsProvider, Bm25Weight, BooleanQuery, BoostQuery, DisjunctionMaxQuery, EmptyQuery,
    EnableScoring, FuzzyTermQuery, Query, Weight,
};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{Searcher, SegmentReader, TantivyError, Term};

use crate::query::automaton::{Effort, prefix, states_of};
use crate::query::similarity::FieldStats;
use crate::query::sums::{OftenWeight, PatternWeight};
use crate::together::{Choice, Segments, Together};

/// At most this many indexed words stand in for one typed word, closest
/// first and then most common first. Elasticsearch's default is the same.
pub(crate) const MAX_EXPANSIONS: usize = 50;
/// What a word scores for starting with the typed text when it is not one
/// of the most common words that do.
const REST_OF_PREFIX_SCORE: f32 = 0.1;

/// Stop reading a segment's dictionary after this many matching words. It
/// has to be generous: a six-digit number has thousands of neighbours in a
/// catalogue of part numbers, and the typed one must not be cut off.
const MAX_CANDIDATES: usize = 200_000;

type SegmentWord = (SegmentId, Field, String, Reach);
pub(crate) type Words = Vec<Word>;

/// Which words stand in for a typed one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Reach {
    pub edits: u8,
    /// Match words that start with the typed text instead of words near it.
    pub prefix: bool,
    /// How many letters at the start have to be the same.
    pub same: usize,
    /// How many of them, at most.
    pub expansions: usize,
    /// Whether swapping two neighbouring letters is one edit.
    pub swaps: bool,
}

impl Reach {
    pub fn edits(edits: u8) -> Self {
        Self { edits, prefix: false, same: 0, expansions: MAX_EXPANSIONS, swaps: true }
    }

    /// Whether `word` is one that stands in for a typed one.
    pub fn takes(&self, typed: &str, word: &str) -> bool {
        if self.prefix {
            return word.starts_with(typed);
        }
        let edits = usize::from(self.edits);
        // No letter has more than four bytes.
        typed == word
            || (typed.len().abs_diff(word.len()) <= 4 * edits
                && self.starts_alike(typed, word)
                && is_near(typed, word, edits, self.swaps))
    }

    /// Whether an indexed word begins as the typed one has to.
    fn starts_alike(&self, typed: &str, word: &str) -> bool {
        self.same == 0 || typed.chars().take(self.same).eq(word.chars().take(self.same))
    }

    fn is_plain(&self) -> bool {
        *self == Self { edits: self.edits, prefix: self.prefix, ..Self::edits(0) }
    }
}

/// An indexed word near a typed one.
pub(crate) struct Word {
    pub text: String,
    pub edits: usize,
    pub doc_freq: u64,
}

/// The closest indexed words to a typed word, per segment.
static SEGMENT_WORDS: LazyLock<moka::sync::Cache<SegmentWord, Arc<Words>>> =
    LazyLock::new(|| moka::sync::Cache::builder().max_capacity(100_000).build());

/// Words with their number of edits, and the number of documents that hold
/// the most common of them.
pub(crate) type Expansions = (Vec<(Term, usize)>, u64);

/// The indexed words that stand in for a typed one.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Near {
    pub term: Term,
    pub reach: Reach,
}

impl Near {
    /// Words that start with `term`.
    pub(crate) fn prefix(term: Term) -> Self {
        Self { term, reach: Reach { prefix: true, ..Reach::edits(0) } }
    }

    pub(crate) fn is_prefix(&self) -> bool {
        self.reach.prefix
    }

    /// Whether a word is within reach.
    pub(crate) fn takes(&self, word: &str) -> bool {
        self.reach.takes(self.term.value().as_str().unwrap_or_default(), word)
    }

    fn flat(&self) -> FuzzyTermQuery {
        match self.reach.prefix {
            true => FuzzyTermQuery::new_prefix(self.term.clone(), 0, true),
            false => FuzzyTermQuery::new(self.term.clone(), self.reach.edits, self.reach.swaps),
        }
    }

    /// The closest and most common words of one segment within reach, each
    /// with its number of edits and of documents. The rest can never be
    /// among the expansions.
    pub(crate) fn closest(&self, segment: &SegmentReader, typed: &str) -> tantivy::Result<Words> {
        let field = self.term.field();
        let expansions = self.reach.expansions;
        if !self.reach.prefix
            && self.reach.swaps
            && let Some(words) = crate::words::Words::of(segment, field)?
        {
            let mut near = words.near(typed, self.reach.edits, MAX_CANDIDATES);
            if self.reach.same > 0 {
                near.retain(|near| self.reach.starts_alike(typed, words.text(near.word)));
            }
            let rank =
                |near: &crate::words::Near| (near.edits, Reverse(words.doc_freq(near.word)), near.word);
            if near.len() > expansions {
                near.select_nth_unstable_by_key(expansions, rank);
                near.truncate(expansions);
            }
            near.sort_unstable_by_key(rank);
            let word = |near: crate::words::Near| Word {
                text: words.text(near.word).to_string(),
                edits: usize::from(near.edits),
                doc_freq: words.doc_freq(near.word),
            };
            return Ok(near.into_iter().map(word).collect());
        }
        let inverted = segment.inverted_index(field)?;
        let mut stream = inverted.terms().search(self.flat().automaton()?).into_stream()?;
        let mut words: Vec<Word> = Vec::new();
        while stream.advance() && words.len() < MAX_CANDIDATES {
            if let Ok(text) = std::str::from_utf8(stream.key())
                && self.reach.starts_alike(typed, text)
            {
                // A word that starts with the typed text is as good as the text.
                let edits = if self.reach.prefix { 0 } else { edit_distance(typed, text) };
                let doc_freq = u64::from(stream.value().doc_freq);
                words.push(Word { text: text.to_string(), edits, doc_freq });
            }
        }
        words.sort_by_key(|word| (word.edits, Reverse(word.doc_freq)));
        words.truncate(expansions);
        Ok(words)
    }

    /// Those of all segments together.
    pub(crate) fn expansions(&self, segments: &Segments<'_>) -> tantivy::Result<Expansions> {
        let field = self.term.field();
        let typed = self.term.value().as_str().unwrap_or_default().to_string();
        // Segments never change, so what a word expands to in one is worked
        // out once and remembered.
        let key = |segment: &SegmentReader| (segment.segment_id(), field, typed.clone(), self.reach);
        let known = |segment: &SegmentReader| SEGMENT_WORDS.get(&key(segment));
        let by_segment = segments.recall(known, |segment| {
            let words = Arc::new(self.closest(segment, &typed)?);
            SEGMENT_WORDS.insert(key(segment), words.clone());
            Ok(words)
        })?;
        // Word to (edits, documents holding it).
        let mut found: HashMap<String, (usize, u64)> = HashMap::new();
        for words in by_segment {
            for word in words.iter() {
                match found.get_mut(&word.text) {
                    Some(entry) => entry.1 += word.doc_freq,
                    None => {
                        found.insert(word.text.clone(), (word.edits, word.doc_freq));
                    }
                }
            }
        }
        let mut ranked: Vec<(String, (usize, u64))> = found.into_iter().collect();
        ranked.sort_by(|a, b| a.1.0.cmp(&b.1.0).then(b.1.1.cmp(&a.1.1)).then(a.0.cmp(&b.0)));
        ranked.truncate(self.reach.expansions);
        let most_common = ranked.iter().map(|(_, (_, doc_freq))| *doc_freq).max().unwrap_or(0);
        let terms = ranked.into_iter().map(|(word, (edits, _))| (Term::from_field_text(field, &word), edits));
        Ok((terms.collect(), most_common))
    }
}

/// Documents with one of the words near a typed one.
#[derive(Debug, Clone)]
pub(crate) struct ScoredFuzzyQuery {
    near: Near,
    chosen: Choice<Expansions>,
}

impl ScoredFuzzyQuery {
    pub(crate) fn new(term: Term, reach: Reach, splits: &Arc<Together>) -> Self {
        Self::of(Near { term, reach }, splits)
    }

    fn of(near: Near, splits: &Arc<Together>) -> Self {
        Self { near, chosen: splits.choice() }
    }

    /// Words that start with `term`, scored like the words they are.
    pub(crate) fn prefix(term: Term, splits: &Arc<Together>) -> Self {
        Self::of(Near::prefix(term), splits)
    }

    pub(crate) fn term(&self) -> &Term {
        &self.near.term
    }

    pub(crate) fn near(&self) -> &Near {
        &self.near
    }

    fn expansions(&self, searcher: &Searcher) -> tantivy::Result<Arc<Expansions>> {
        self.chosen.of(searcher, |segments| self.near.expansions(segments))
    }

    /// If more words start this way than are scored one by one: documents
    /// with any of them, by the one of those they have most often. The rest
    /// still match, below any of them.
    fn all_that_begin_so(
        &self,
        (expansions, doc_freq): &Expansions,
        scoring: EnableScoring<'_>,
    ) -> tantivy::Result<Option<Box<dyn Weight>>> {
        if !self.near.reach.prefix || expansions.len() < MAX_EXPANSIONS {
            return Ok(None);
        }
        let (field, typed) = (self.near.term.field(), self.near.term.value());
        let typed = typed.as_str().unwrap_or_default();
        let matcher = prefix(typed, false, &mut Effort::new(states_of(typed)))
            .map_err(|too_complex| TantivyError::InvalidArgument(too_complex.0))?;
        let EnableScoring::Enabled { searcher, statistics_provider } = scoring else {
            return Ok(Some(Box::new(PatternWeight { field, matcher: Arc::new(matcher) })));
        };
        let same = SameFrequency { inner: statistics_provider, field, doc_freq: *doc_freq };
        let stats = FieldStats::new(searcher, &same, field)?;
        let similarity = Bm25Weight::for_terms(&stats, std::slice::from_ref(&self.near.term))?;
        let word = |(term, _): &(Term, usize)| term.serialized_value_bytes().to_vec();
        let mut counted: Vec<Vec<u8>> = expansions.iter().map(word).collect();
        counted.sort_unstable();
        Ok(Some(Box::new(OftenWeight { field, matcher, counted, similarity, rest: REST_OF_PREFIX_SCORE })))
    }
}

impl Query for ScoredFuzzyQuery {
    fn weight(&self, enable_scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let (searcher, statistics) = match enable_scoring {
            EnableScoring::Enabled { searcher, statistics_provider } => (searcher, statistics_provider),
            // Counting and aggregating need no scores, but must match the
            // same documents as ranking does: the same expansions, which
            // are remembered, where walking the dictionary again is not.
            EnableScoring::Disabled { searcher_opt: Some(searcher), .. } => {
                let expansions = self.expansions(searcher)?;
                if let Some(all) = self.all_that_begin_so(&expansions, enable_scoring)? {
                    return Ok(all);
                }
                let (expansions, _) = &*expansions;
                let any: Vec<Box<dyn Query>> = expansions
                    .iter()
                    .map(|(term, _)| {
                        crate::term::CachedTermQuery::boxed(term.clone(), IndexRecordOption::Basic)
                    })
                    .collect();
                return match any.len() {
                    0 => EmptyQuery.weight(enable_scoring),
                    _ => BooleanQuery::union(any).weight(enable_scoring),
                };
            }
            EnableScoring::Disabled { .. } if self.near.reach.is_plain() => {
                return self.near.flat().weight(enable_scoring);
            }
            EnableScoring::Disabled { .. } => {
                return Err(TantivyError::InvalidArgument("the words near a word need a searcher".into()));
            }
        };
        let length = self.near.term.value().as_str().unwrap_or_default().chars().count().max(1);
        // Older indexes keep the scores they have always given.
        let old = searcher.schema().get_field("_field_names").is_err();
        let expansions = self.expansions(searcher)?;
        if let Some(all) = self.all_that_begin_so(&expansions, enable_scoring)? {
            return Ok(all);
        }
        let (expansions, doc_freq) = &*expansions;
        let blended = SameFrequency { inner: statistics, field: self.near.term.field(), doc_freq: *doc_freq };
        let enable_scoring = EnableScoring::Enabled { searcher, statistics_provider: &blended };
        let expanded: Vec<Box<dyn Query>> = expansions
            .iter()
            .map(|(term, edits)| {
                let found = term.value().as_str().unwrap_or_default().chars().count().max(1);
                let shorter = if old { length } else { length.min(found) };
                let exact = crate::term::CachedTermQuery::always(term.clone(), IndexRecordOption::WithFreqs);
                match edits {
                    0 => exact,
                    // As Elasticsearch weights them: a share lost per edit.
                    _ => {
                        let share = (1.0 - *edits as f32 / shorter as f32).max(0.0);
                        Box::new(BoostQuery::new(exact, share)) as Box<dyn Query>
                    }
                }
            })
            .collect();
        match expanded.len() {
            0 => EmptyQuery.weight(enable_scoring),
            _ => DisjunctionMaxQuery::new(expanded).weight(enable_scoring),
        }
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        visitor(&self.near.term, false);
    }
}

/// Index statistics in which every word of a field is as common as
/// `doc_freq`.
pub(crate) struct SameFrequency<'a> {
    pub inner: &'a dyn Bm25StatisticsProvider,
    pub field: Field,
    pub doc_freq: u64,
}

impl Bm25StatisticsProvider for SameFrequency<'_> {
    fn total_num_tokens(&self, field: Field) -> tantivy::Result<u64> {
        self.inner.total_num_tokens(field)
    }

    fn total_num_docs(&self) -> tantivy::Result<u64> {
        self.inner.total_num_docs()
    }

    fn doc_freq(&self, term: &Term) -> tantivy::Result<u64> {
        if term.field() == self.field { Ok(self.doc_freq) } else { self.inner.doc_freq(term) }
    }
}

/// `inner` scored as if its words were held by `doc_freq` documents.
#[derive(Debug, Clone)]
pub(crate) struct Blended {
    inner: Arc<dyn Query>,
    field: Field,
    doc_freq: u64,
}

impl Blended {
    pub(crate) fn boxed(field: Field, inner: Box<dyn Query>, doc_freq: u64) -> Box<dyn Query> {
        Box::new(Self { inner: inner.into(), field, doc_freq })
    }

    pub(crate) fn inner(&self) -> &dyn Query {
        &*self.inner
    }
}

impl Query for Blended {
    fn weight(&self, enable_scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let EnableScoring::Enabled { searcher, statistics_provider } = enable_scoring else {
            return self.inner.weight(enable_scoring);
        };
        let blended =
            SameFrequency { inner: statistics_provider, field: self.field, doc_freq: self.doc_freq };
        self.inner.weight(EnableScoring::Enabled { searcher, statistics_provider: &blended })
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.inner.query_terms(visitor);
    }
}

/// Edits from `a` to `b`, where swapping two neighbouring letters is one.
pub(crate) fn edit_distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut before: Vec<usize> = Vec::new();
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut current = vec![i; b.len() + 1];
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            current[j] = (previous[j] + 1).min(current[j - 1] + 1).min(previous[j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                current[j] = current[j].min(before[j - 2] + 1);
            }
        }
        before = previous;
        previous = current;
    }
    previous[b.len()]
}

/// Whether `b` is at most so many edits from `a`, where such a swap counts
/// as one only if `swaps` says so. Takes no longer than a comparison for
/// each edit and letter, and gives up on most words after a few letters.
pub(crate) fn is_near(a: &str, b: &str, edits: usize, swaps: bool) -> bool {
    type Letters = SmallVec<[char; 32]>;
    type Row = SmallVec<[usize; 34]>;
    let (a, b): (Letters, Letters) = (a.chars().collect(), b.chars().collect());
    if a.len().abs_diff(b.len()) > edits {
        return false;
    }
    let far = edits + 1;
    // Whatever is further from the diagonal is out of reach.
    let around = |i: usize| i.saturating_sub(edits)..=(i + edits).min(b.len());
    let mut before: Row = smallvec![far; b.len() + 2];
    let mut previous = before.clone();
    around(0).for_each(|j| previous[j] = j);
    let mut current = before.clone();
    let mut is_lost = false;
    for i in 1..=a.len() {
        let columns = around(i);
        let first = *columns.start();
        if first > 0 {
            current[first - 1] = far;
        }
        let mut least = far;
        for j in columns {
            current[j] = if j == 0 {
                i
            } else {
                let cost = usize::from(a[i - 1] != b[j - 1]);
                let one = (previous[j] + 1).min(current[j - 1] + 1).min(previous[j - 1] + cost);
                match swaps && i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                    true => one.min(before[j - 2] + 1),
                    false => one,
                }
            };
            least = least.min(current[j]);
            // The next row looks one further.
            current[j + 1] = far;
        }
        // A swap may still go on from the row before.
        if least >= far && is_lost {
            return false;
        }
        is_lost = least >= far;
        std::mem::swap(&mut before, &mut previous);
        std::mem::swap(&mut previous, &mut current);
    }
    previous[b.len()] <= edits
}

#[cfg(test)]
mod tests {
    use rand::Rng;

    use super::{edit_distance, is_near};

    #[test]
    fn nearness_agrees_with_the_distance() {
        let mut random = rand::rng();
        for _ in 0..20_000 {
            let mut word = || -> String {
                let letters = random.random_range(0..9);
                (0..letters).map(|_| ['a', 'b', '\u{e9}'][random.random_range(0..3)]).collect()
            };
            let (a, b) = (word(), word());
            for edits in 0..3 {
                assert_eq!(is_near(&a, &b, edits, true), edit_distance(&a, &b) <= edits, "{a} {b} {edits}");
            }
        }
        assert!(is_near("ab", "ba", 1, true) && !is_near("ab", "ba", 1, false));
        assert!(is_near("ab", "ba", 2, false));
        let long = "x".repeat(1_000_000);
        assert!(
            is_near(&long, &format!("{long}y"), 2, true) && !is_near(&long, &long.replace('x', "y"), 2, true)
        );
    }

    #[test]
    fn a_swap_is_one_edit() {
        assert_eq!(edit_distance("valve", "valve"), 0);
        assert_eq!(edit_distance("valve", "vlave"), 1);
        assert_eq!(edit_distance("valve", "valves"), 1);
        assert_eq!(edit_distance("copper", "cooper"), 1);
        assert_eq!(edit_distance("pipe", "pump"), 3);
        assert_eq!(edit_distance("", "abc"), 3);
    }
}
