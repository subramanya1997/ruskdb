//! Fields whose documents are indexed with their shingles: the phrases of a
//! few neighbouring words, beside the words themselves.
//!
//! The index holds only the words and where they stand. What the shingles
//! would add to a score is worked out from these: a word occurs once more
//! for each shingle that begins with it, a phrase is as rare as all of its
//! words and shingles together, and the average field is longer by them.

use std::sync::{Arc, LazyLock};

use tantivy::index::SegmentId;
use tantivy::postings::{Postings, SegmentPostings};
use tantivy::query::{Bm25StatisticsProvider, EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::schema::{Field, IndexRecordOption, Schema};
use tantivy::{DocId, DocSet, Score, Searcher, SegmentReader, TERMINATED, Term};

use super::positions::{Pattern, Shape, seek_all};
use super::similarity::FieldStats;
use crate::describe::value_of;
use crate::phrase::{PrunedPhraseQuery, catch_up};
use crate::term::postings;
use crate::together::{Choice, Segments, Together};

/// How many words the shingles of a field have.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Sizes {
    pub min: usize,
    pub max: usize,
}

impl Sizes {
    /// Those that both have.
    pub fn shared(self, other: Self) -> Self {
        Self { min: self.min.max(other.min), max: self.max.min(other.max) }
    }

    /// How many shingles begin with the first of so many words.
    pub fn within(self, words: usize) -> usize {
        (words.min(self.max) + 1).saturating_sub(self.min)
    }

    /// How many there are in so many words, fewer than the longest has.
    fn made_of(self, words: usize) -> u64 {
        let begin = self.within(words) as u64;
        begin * (begin + 1) / 2
    }
}

/// A query on a field with shingles.
#[derive(Debug, Clone)]
pub(crate) struct ShingledQuery {
    field: Field,
    sizes: Sizes,
    tokens: Choice<Tokens>,
    inner: Arc<dyn Query>,
}

impl ShingledQuery {
    pub fn boxed(
        field: Field,
        sizes: Sizes,
        inner: Box<dyn Query>,
        splits: &Arc<Together>,
    ) -> Box<dyn Query> {
        Box::new(Self { field, sizes, tokens: splits.for_scores(), inner: inner.into() })
    }

    pub fn inner(&self) -> &dyn Query {
        &*self.inner
    }
}

impl Query for ShingledQuery {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let EnableScoring::Enabled { searcher, statistics_provider } = scoring else {
            return self.inner.weight(scoring);
        };
        let stats = Longer { inner: statistics_provider, searcher, query: self };
        self.inner.weight(EnableScoring::Enabled { searcher, statistics_provider: &stats })
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.inner.query_terms(visitor);
    }
}

/// Statistics in which the shingles of a field count as tokens.
struct Longer<'a> {
    inner: &'a dyn Bm25StatisticsProvider,
    searcher: &'a Searcher,
    query: &'a ShingledQuery,
}

impl Bm25StatisticsProvider for Longer<'_> {
    fn total_num_tokens(&self, field: Field) -> tantivy::Result<u64> {
        let tokens = self.inner.total_num_tokens(field)?;
        if field != self.query.field {
            return Ok(tokens);
        }
        let count = |segments: &Segments<'_>| tokens_in(segments, field, self.query.sizes);
        let Tokens { words, shingles } = *self.query.tokens.of(self.searcher, count)?;
        // They may be those of other indexes too, which are not looked at.
        Ok(tokens + (tokens as f64 * shingles as f64 / words.max(1) as f64).round() as u64)
    }

    fn total_num_docs(&self) -> tantivy::Result<u64> {
        self.inner.total_num_docs()
    }

    fn doc_freq(&self, term: &Term) -> tantivy::Result<u64> {
        self.inner.doc_freq(term)
    }
}

/// How many tokens a field has.
#[derive(Debug)]
struct Tokens {
    words: u64,
    shingles: u64,
}

fn tokens_in(segments: &Segments<'_>, field: Field, sizes: Sizes) -> tantivy::Result<Tokens> {
    let known = |segment: &SegmentReader| SHINGLES.get(&(segment.segment_id(), field, sizes));
    let shingles = segments.recall(known, |segment| shingles_of(segment, field, sizes))?.iter().sum();
    let words = segments.iter().map(|segment| Ok(segment.inverted_index(field)?.total_num_tokens()));
    Ok(Tokens { words: words.sum::<tantivy::Result<_>>()?, shingles })
}

static SHINGLES: LazyLock<moka::sync::Cache<(SegmentId, Field, Sizes), u64>> =
    LazyLock::new(|| moka::sync::Cache::builder().max_capacity(100_000).build());

/// How many shingles all documents of a segment have in a field.
fn shingles_of(segment: &SegmentReader, field: Field, sizes: Sizes) -> tantivy::Result<u64> {
    // Documents with more words than a shingle have so many of each size
    // less a few, so the sum of their lengths is enough. Short lengths are
    // kept as they are, long ones only nearly.
    let lengths = segment.get_fieldnorms_reader(field)?;
    let mut words = segment.inverted_index(field)?.total_num_tokens();
    let (mut long, mut count) = (0u64, 0u64);
    for doc in 0..segment.max_doc() {
        match u64::from(lengths.fieldnorm(doc)) {
            0 => {}
            length if length < sizes.max as u64 => {
                words = words.saturating_sub(length);
                count = sizes.made_of(length as usize).saturating_add(count);
            }
            _ => long += 1,
        }
    }
    let kinds = (sizes.max - sizes.min + 1) as f64;
    let less = (sizes.min as f64 + sizes.max as f64 - 2.0) / 2.0;
    let of_long = kinds * (words as f64 - less * long as f64);
    let count = count.saturating_add(of_long.max(0.0) as u64);
    SHINGLES.insert((segment.segment_id(), field, sizes), count);
    Ok(count)
}

/// A word that counts once more for each shingle it begins that was typed.
#[derive(Debug, Clone)]
pub(super) struct ShingledWord {
    pub word: Term,
    /// The words typed after it.
    pub next: Vec<Term>,
    pub min: usize,
}

impl Shape for ShingledWord {
    fn field(&self) -> Option<Field> {
        Some(self.word.field())
    }

    fn resolve(&self, _: &Segments<'_>) -> tantivy::Result<Self> {
        Ok(self.clone())
    }

    fn is_open(&self) -> bool {
        false
    }

    fn text(&self, schema: &Schema) -> String {
        let field = schema.get_field_name(self.word.field());
        let mut words = value_of(&self.word);
        let mut all = vec![format!("{field}:{words}")];
        for (n, next) in self.next.iter().enumerate() {
            words = format!("{words} {}", value_of(next));
            if n + 2 >= self.min {
                all.push(format!("{field}:{words}"));
            }
        }
        format!("Synonym({})", all.join(" "))
    }

    /// A shingle is never in more documents than its first word.
    fn terms(&self) -> Vec<Term> {
        vec![self.word.clone()]
    }

    fn typed<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        visitor(&self.word, true);
        self.next.iter().for_each(|term| visitor(term, true));
    }

    fn open(&self, segment: &SegmentReader) -> tantivy::Result<Box<dyn Pattern>> {
        let read = |term: &Term| postings(segment, term, IndexRecordOption::WithFreqsAndPositions);
        let mut next = Vec::with_capacity(self.next.len());
        for term in &self.next {
            match read(term)? {
                Some(postings) => next.push(postings),
                None => break,
            }
        }
        let at = vec![Vec::new(); next.len()];
        Ok(Box::new(ShinglePattern { word: read(&self.word)?, next, min: self.min, own: Vec::new(), at }))
    }
}

struct ShinglePattern {
    word: Option<SegmentPostings>,
    next: Vec<SegmentPostings>,
    min: usize,
    /// Where the word stands, and where those after it.
    own: Vec<u32>,
    at: Vec<Vec<u32>>,
}

impl Pattern for ShinglePattern {
    fn seek_to(&mut self, target: DocId) -> DocId {
        self.word.as_mut().map_or(TERMINATED, |word| catch_up(word, target))
    }

    fn size(&self) -> u32 {
        self.word.as_ref().map_or(0, SegmentPostings::doc_freq)
    }

    fn at_most(&self) -> Score {
        let shingles = (self.next.len() + 2).saturating_sub(self.min);
        self.word.as_ref().map_or(0.0, |word| word.term_freq() as Score * (1 + shingles) as Score)
    }

    fn frequency(&mut self) -> Score {
        let Some(word) = &mut self.word else { return 0.0 };
        let (doc, mut frequency) = (word.doc(), word.term_freq());
        let present =
            self.next.iter_mut().map_while(|next| (catch_up(next, doc) == doc).then_some(())).count();
        if present + 1 >= self.min {
            word.positions(&mut self.own);
            for (next, at) in self.next[..present].iter_mut().zip(&mut self.at) {
                next.positions(at);
            }
            for start in &self.own {
                let follows =
                    |(n, at): &(usize, &Vec<u32>)| at.binary_search(&(start + *n as u32 + 1)).is_ok();
                let words = 1 + self.at[..present].iter().enumerate().take_while(follows).count();
                frequency += (words + 1).saturating_sub(self.min) as u32;
            }
        }
        frequency as Score
    }

    fn matches(&mut self) -> bool {
        self.word.is_some()
    }
}

/// A phrase that was typed on a field with shingles.
#[derive(Debug, Clone)]
pub(crate) struct ShingledPhrase {
    /// Whether it counts as one shingle, and not as its words and all
    /// shingles in it.
    single: bool,
    /// Its words, by where they stand in it.
    words: Vec<(usize, Term)>,
    sizes: Sizes,
    /// How much rarer it is for its shingles.
    factor: Choice<Score>,
    inner: Arc<dyn Query>,
}

impl ShingledPhrase {
    pub fn boxed(
        words: Vec<(usize, Term)>,
        sizes: Sizes,
        inner: Box<dyn Query>,
        splits: &Arc<Together>,
    ) -> Box<dyn Query> {
        Box::new(Self { single: false, words, sizes, factor: splits.for_scores(), inner: inner.into() })
    }

    /// One shingle, which is as rare as it is and not as its words are.
    pub fn single(words: Vec<(usize, Term)>, splits: &Arc<Together>) -> Box<dyn Query> {
        let sizes = Sizes { min: words.len(), max: words.len() };
        let inner = Arc::new(PrunedPhraseQuery::new(words.clone()));
        Box::new(Self { single: true, words, sizes, factor: splits.for_scores(), inner })
    }

    pub fn inner(&self) -> &dyn Query {
        &*self.inner
    }

    /// How much rarer the phrase is for its shingles, among the documents
    /// of its own index.
    fn worked_out(&self, segments: &Segments<'_>) -> tantivy::Result<Score> {
        let Some((_, first)) = self.words.first() else { return Ok(1.0) };
        let stats = FieldStats::new(segments.searcher(), segments.statistics(), first.field())?;
        let mut words = 0.0;
        for (_, word) in &self.words {
            words += stats.idf(stats.doc_freq(word)?);
        }
        let all: usize = runs(&self.words).into_iter().map(|run| self.sizes.within(run)).sum();
        let held = doc_freqs_in(segments, &self.words, self.sizes)?;
        // What occurs nowhere counts nothing, as for words. The rest of a
        // very long phrase is taken to be like its beginning.
        let each = held.iter().filter(|held| **held > 0).map(|held| stats.idf(*held));
        let shingles = each.sum::<Score>() * all as Score / held.len().max(1) as Score;
        let words_too = if self.single { 0.0 } else { 1.0 };
        Ok(if words > 0.0 { words_too + shingles / words } else { 1.0 })
    }
}

/// How many words stand side by side from each one on.
pub(super) fn runs(words: &[(usize, Term)]) -> Vec<usize> {
    let mut runs = vec![1; words.len()];
    for at in (1..words.len()).rev() {
        if words[at].0 == words[at - 1].0 + 1 {
            runs[at - 1] = runs[at] + 1;
        }
    }
    runs
}

/// Shingles of a phrase that are looked up.
const MOST_ASKED: usize = 64;

/// Documents of a segment that are looked at to tell how common a shingle
/// is, and those after which no other shingle of the phrase is looked up,
/// where most had to be.
const LOOKED_AT: u32 = 4096;
const ENOUGH_LOOKED_AT: u64 = 16 * LOOKED_AT as u64;

/// In how many documents each shingle of a phrase is, for the first of them.
fn doc_freqs_in(segments: &Segments<'_>, words: &[(usize, Term)], sizes: Sizes) -> tantivy::Result<Vec<u64>> {
    let runs = runs(words);
    let each = runs.iter().enumerate().flat_map(|(start, run)| {
        (sizes.min..=sizes.max.min(*run)).map(move |size| &words[start..start + size])
    });
    let (mut found, mut looked_at) = (Vec::new(), 0);
    for shingle in each.take(MOST_ASKED) {
        if looked_at >= ENOUGH_LOOKED_AT {
            break;
        }
        let words: Vec<Term> = shingle.iter().map(|(_, term)| term.clone()).collect();
        let known = |segment: &SegmentReader| HELD.get(&(segment.segment_id(), words.clone()));
        let each = segments.recall(known, |segment| {
            let held = held_by(segment, &words)?;
            HELD.insert((segment.segment_id(), words.clone()), held);
            Ok(held)
        })?;
        found.push(each.iter().map(|here| u64::from(here.documents)).sum());
        looked_at += each.iter().map(|here| u64::from(here.looked_at)).max().unwrap_or(0);
    }
    Ok(found)
}

static HELD: LazyLock<moka::sync::Cache<(SegmentId, Vec<Term>), Held>> =
    LazyLock::new(|| moka::sync::Cache::builder().max_capacity(200_000).build());

#[derive(Debug, Clone, Copy, Default)]
struct Held {
    documents: u32,
    looked_at: u32,
}

/// How many documents of a segment hold some words side by side. Where many
/// hold all the words it is an estimate from the first of these.
fn held_by(segment: &SegmentReader, words: &[Term]) -> tantivy::Result<Held> {
    let mut all = Vec::with_capacity(words.len());
    for term in words {
        match postings(segment, term, IndexRecordOption::WithFreqsAndPositions)? {
            Some(postings) => all.push(postings),
            None => return Ok(Held::default()),
        }
    }
    // The rarest first, which leaves out most documents.
    let mut by_rarity: Vec<(usize, SegmentPostings)> = all.into_iter().enumerate().collect();
    by_rarity.sort_by_key(|(_, postings)| postings.doc_freq());
    let mut at = vec![Vec::new(); by_rarity.len()];
    let (mut held, mut doc) = (Held::default(), 0);
    loop {
        doc = seek_all(&mut by_rarity, doc, |(_, postings), target| catch_up(postings, target));
        if doc == TERMINATED {
            break;
        }
        if held.looked_at == LOOKED_AT {
            let share = f64::from(segment.max_doc()) / f64::from(doc);
            held.documents = (f64::from(held.documents) * share) as u32;
            break;
        }
        held.looked_at += 1;
        for (n, postings) in &mut by_rarity {
            postings.positions(&mut at[*n]);
        }
        let (first, rest) = at.split_first().expect("a shingle has words");
        let side_by_side = |start: &u32| {
            let mut rest = rest.iter().enumerate();
            rest.all(|(n, at)| at.binary_search(&(start + n as u32 + 1)).is_ok())
        };
        held.documents += u32::from(first.iter().any(side_by_side));
        doc += 1;
    }
    Ok(held)
}

impl Query for ShingledPhrase {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let factor = match &scoring {
            EnableScoring::Enabled { searcher, .. } => {
                *self.factor.of(searcher, |segments| self.worked_out(segments))?
            }
            EnableScoring::Disabled { .. } => 1.0,
        };
        Ok(Box::new(ShingledPhraseWeight { factor, inner: self.inner.weight(scoring)? }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.inner.query_terms(visitor);
    }
}

struct ShingledPhraseWeight {
    factor: Score,
    inner: Box<dyn Weight>,
}

impl Weight for ShingledPhraseWeight {
    fn scorer(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        self.inner.scorer(segment, boost * self.factor)
    }

    fn explain(&self, segment: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let inner = self.inner.explain(segment, doc)?;
        let mut out = Explanation::new("weight of a phrase, product of:", inner.value() * self.factor);
        out.add_detail(inner);
        out.add_const("how much rarer it is for its shingles", self.factor);
        Ok(out)
    }

    fn count(&self, segment: &SegmentReader) -> tantivy::Result<u32> {
        self.inner.count(segment)
    }

    fn for_each_pruning(
        &self,
        mut threshold: Score,
        segment: &SegmentReader,
        callback: &mut dyn FnMut(DocId, Score) -> Score,
    ) -> tantivy::Result<()> {
        // A little lower, so that nothing is lost by rounding.
        let lower = |threshold: Score| threshold / self.factor * (1.0 - 1e-6);
        self.inner.for_each_pruning(lower(threshold), segment, &mut |doc, score| {
            let score = score * self.factor;
            if score > threshold {
                threshold = callback(doc, score);
            }
            lower(threshold)
        })
    }
}
