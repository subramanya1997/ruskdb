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

use tantivy::index::SegmentId;
use tantivy::query::{
    Bm25StatisticsProvider, BooleanQuery, BooleanWeight, BoostQuery, DisjunctionMaxCombiner,
    DisjunctionMaxQuery, EmptyQuery, EnableScoring, FuzzyTermQuery, Occur, Query, Weight,
};
use tantivy::schema::Field;
use tantivy::schema::IndexRecordOption;
use tantivy::{Searcher, SegmentReader, Term};

/// At most this many indexed words stand in for one typed word, closest
/// first and then most common first. Elasticsearch's default is the same.
const MAX_EXPANSIONS: usize = 50;
/// What a word scores for starting with the typed text when it is not one
/// of the most common words that do.
const REST_OF_PREFIX_SCORE: f32 = 0.1;

/// Stop reading a segment's dictionary after this many matching words. It
/// has to be generous: a six-digit number has thousands of neighbours in a
/// catalogue of part numbers, and the typed one must not be cut off.
const MAX_CANDIDATES: usize = 200_000;

type SegmentWord = (SegmentId, Field, String, u8, bool);
type Words = Vec<Word>;

/// An indexed word near a typed one.
struct Word {
    text: String,
    edits: usize,
    doc_freq: u64,
}

/// The closest indexed words to a typed word, per segment.
static SEGMENT_WORDS: LazyLock<moka::sync::Cache<SegmentWord, Arc<Words>>> =
    LazyLock::new(|| moka::sync::Cache::builder().max_capacity(100_000).build());

#[derive(Debug, Clone)]
pub(crate) struct ScoredFuzzyQuery {
    term: Term,
    edits: u8,
    /// Match words that start with the term instead of words near it.
    prefix: bool,
}

impl ScoredFuzzyQuery {
    pub(crate) fn new(term: Term, edits: u8) -> Self {
        Self { term, edits, prefix: false }
    }

    /// Words that start with `term`, scored like the words they are.
    pub(crate) fn prefix(term: Term) -> Self {
        Self { term, edits: 0, prefix: true }
    }

    fn flat(&self) -> FuzzyTermQuery {
        match self.prefix {
            true => FuzzyTermQuery::new_prefix(self.term.clone(), 0, true),
            false => FuzzyTermQuery::new(self.term.clone(), self.edits, true),
        }
    }

    /// The closest and most common words of one segment within reach, each
    /// with its number of edits and of documents. The rest can never be
    /// among the expansions.
    fn closest(&self, segment: &SegmentReader, typed: &str) -> tantivy::Result<Words> {
        let field = self.term.field();
        if !self.prefix
            && let Some(words) = crate::words::Words::of(segment, field)?
        {
            let mut near = words.near(typed, self.edits, MAX_CANDIDATES);
            let rank =
                |near: &crate::words::Near| (near.edits, Reverse(words.doc_freq(near.word)), near.word);
            if near.len() > MAX_EXPANSIONS {
                near.select_nth_unstable_by_key(MAX_EXPANSIONS, rank);
                near.truncate(MAX_EXPANSIONS);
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
            if let Ok(text) = std::str::from_utf8(stream.key()) {
                // A word that starts with the typed text is as good as the text.
                let edits = if self.prefix { 0 } else { edit_distance(typed, text) };
                let doc_freq = u64::from(stream.value().doc_freq);
                words.push(Word { text: text.to_string(), edits, doc_freq });
            }
        }
        words.sort_by_key(|word| (word.edits, Reverse(word.doc_freq)));
        words.truncate(MAX_EXPANSIONS);
        Ok(words)
    }

    /// The indexed words within reach, with how many edits away each is,
    /// and the number of documents holding the most common of them.
    fn expansions(&self, searcher: &Searcher) -> tantivy::Result<(Vec<(Term, usize)>, u64)> {
        let field = self.term.field();
        let typed = self.term.value().as_str().unwrap_or_default().to_string();
        // Word to (edits, documents holding it).
        let mut found: HashMap<String, (usize, u64)> = HashMap::new();
        for segment in searcher.segment_readers() {
            // Segments never change, so what a word expands to in one is
            // worked out once and remembered.
            let key = (segment.segment_id(), field, typed.clone(), self.edits, self.prefix);
            let words = match SEGMENT_WORDS.get(&key) {
                Some(words) => words,
                None => {
                    let words = Arc::new(self.closest(segment, &typed)?);
                    SEGMENT_WORDS.insert(key, words.clone());
                    words
                }
            };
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
        ranked.truncate(MAX_EXPANSIONS);
        let most_common = ranked.iter().map(|(_, (_, doc_freq))| *doc_freq).max().unwrap_or(0);
        let terms = ranked.into_iter().map(|(word, (edits, _))| (Term::from_field_text(field, &word), edits));
        Ok((terms.collect(), most_common))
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
                let (expansions, _) = self.expansions(searcher)?;
                if self.prefix && expansions.len() == MAX_EXPANSIONS {
                    // Ranking also matches the words beyond these.
                    return self.flat().weight(enable_scoring);
                }
                let any: Vec<Box<dyn Query>> = expansions
                    .into_iter()
                    .map(|(term, _)| crate::term::CachedTermQuery::boxed(term, IndexRecordOption::Basic))
                    .collect();
                return match any.len() {
                    0 => EmptyQuery.weight(enable_scoring),
                    _ => BooleanQuery::union(any).weight(enable_scoring),
                };
            }
            EnableScoring::Disabled { .. } => return self.flat().weight(enable_scoring),
        };
        let length = self.term.value().as_str().unwrap_or_default().chars().count().max(1);
        let (expansions, doc_freq) = self.expansions(searcher)?;
        let blended = Blended { inner: statistics, doc_freq };
        let enable_scoring = EnableScoring::Enabled { searcher, statistics_provider: &blended };
        let expanded: Vec<Box<dyn Query>> = expansions
            .into_iter()
            .map(|(term, edits)| {
                let exact = crate::term::CachedTermQuery::always(term, IndexRecordOption::WithFreqs);
                match edits {
                    0 => exact,
                    // As Elasticsearch weights them: a share lost per edit.
                    _ => {
                        Box::new(BoostQuery::new(exact, 1.0 - edits as f32 / length as f32)) as Box<dyn Query>
                    }
                }
            })
            .collect();
        if self.prefix && expanded.len() == MAX_EXPANSIONS {
            // More words start this way than are scored one by one; the
            // rest still match, below any of those.
            let rest = BoostQuery::new(Box::new(self.flat()), REST_OF_PREFIX_SCORE);
            let scored = DisjunctionMaxQuery::new(expanded).weight(enable_scoring)?;
            let rest = rest.weight(enable_scoring)?;
            return Ok(Box::new(BooleanWeight::with_minimum_number_should_match(
                vec![(Occur::Should, scored), (Occur::Should, rest)],
                1,
                true,
                Box::new(|| DisjunctionMaxCombiner::with_tie_breaker(0.0)),
            )));
        }
        match expanded.len() {
            0 => EmptyQuery.weight(enable_scoring),
            _ => DisjunctionMaxQuery::new(expanded).weight(enable_scoring),
        }
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        visitor(&self.term, false);
    }
}

/// Several tokens that stand for the same word of a query: a word and the
/// phrases or prefixes an analyzer emits in its place. A document scores by
/// the best of them, each scored as if it were as common as the most common
/// one, as Elasticsearch does for tokens at one position.
#[derive(Debug, Clone)]
pub(crate) struct SameWordQuery {
    terms: Vec<Term>,
}

impl SameWordQuery {
    pub(crate) fn new(terms: Vec<Term>) -> Self {
        Self { terms }
    }

    fn any(&self) -> Vec<Box<dyn Query>> {
        let exact =
            |term: &Term| crate::term::CachedTermQuery::boxed(term.clone(), IndexRecordOption::WithFreqs);
        self.terms.iter().map(exact).collect()
    }
}

impl Query for SameWordQuery {
    fn weight(&self, enable_scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let EnableScoring::Enabled { searcher, statistics_provider } = enable_scoring else {
            return DisjunctionMaxQuery::new(self.any()).weight(enable_scoring);
        };
        let mut doc_freq = 0;
        for term in &self.terms {
            doc_freq = doc_freq.max(statistics_provider.doc_freq(term)?);
        }
        let blended = Blended { inner: statistics_provider, doc_freq };
        let enable_scoring = EnableScoring::Enabled { searcher, statistics_provider: &blended };
        DisjunctionMaxQuery::new(self.any()).weight(enable_scoring)
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        for term in &self.terms {
            visitor(term, false);
        }
    }
}

/// Index statistics in which every word is as common as `doc_freq`.
struct Blended<'a> {
    inner: &'a dyn Bm25StatisticsProvider,
    doc_freq: u64,
}

impl Bm25StatisticsProvider for Blended<'_> {
    fn total_num_tokens(&self, field: Field) -> tantivy::Result<u64> {
        self.inner.total_num_tokens(field)
    }

    fn total_num_docs(&self) -> tantivy::Result<u64> {
        self.inner.total_num_docs()
    }

    fn doc_freq(&self, _term: &Term) -> tantivy::Result<u64> {
        Ok(self.doc_freq)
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

#[cfg(test)]
mod tests {
    use super::edit_distance;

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
