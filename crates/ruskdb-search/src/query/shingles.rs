//! Fields whose documents are indexed with their shingles: the phrases of a
//! few neighbouring words, beside the words themselves.
//!
//! The index holds only the words and where they stand. What the shingles
//! would add to a score is worked out from these: a word occurs once more
//! for each shingle that begins with it, a phrase is as rare as all of its
//! words and shingles together, and the average field is longer by them.

use std::sync::{Arc, LazyLock};

use tantivy::fieldnorm::FieldNormReader;
use tantivy::index::SegmentId;
use tantivy::postings::{Postings, SegmentPostings};
use tantivy::query::{
    Bm25StatisticsProvider, EmptyScorer, EnableScoring, Explanation, Query, Scorer, Weight,
};
use tantivy::schema::{Field, IndexRecordOption, Schema};
use tantivy::{DocId, DocSet, Score, Searcher, SegmentReader, TERMINATED, Term};

use super::constant::no_match;
use super::positions::seek_all;
use super::similarity::{FieldStats, Similarity, lengths};
use crate::describe::value_of;
use crate::phrase::{PrunedPhraseQuery, catch_up};
use crate::term::{CachedTermQuery, postings};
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

/// A field with shingles, whose documents are longer for them.
#[derive(Debug, Clone)]
struct Shingled {
    field: Field,
    sizes: Sizes,
    tokens: Choice<Tokens>,
}

impl Shingled {
    fn new(field: Field, sizes: Sizes, splits: &Arc<Together>) -> Self {
        Self { field, sizes, tokens: splits.for_scores() }
    }

    fn statistics<'a>(&'a self, searcher: &'a Searcher, inner: &'a dyn Bm25StatisticsProvider) -> Longer<'a> {
        Longer { inner, searcher, of: self }
    }
}

/// A query on a field with shingles.
#[derive(Debug, Clone)]
pub(crate) struct ShingledQuery {
    of: Shingled,
    inner: Arc<dyn Query>,
}

impl ShingledQuery {
    pub fn boxed(
        field: Field,
        sizes: Sizes,
        inner: Box<dyn Query>,
        splits: &Arc<Together>,
    ) -> Box<dyn Query> {
        Box::new(Self { of: Shingled::new(field, sizes, splits), inner: inner.into() })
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
        let stats = self.of.statistics(searcher, statistics_provider);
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
    of: &'a Shingled,
}

impl Bm25StatisticsProvider for Longer<'_> {
    fn total_num_tokens(&self, field: Field) -> tantivy::Result<u64> {
        let tokens = self.inner.total_num_tokens(field)?;
        if field != self.of.field {
            return Ok(tokens);
        }
        let count = |segments: &Segments<'_>| tokens_in(segments, field, self.of.sizes);
        let Tokens { words, shingles } = *self.of.tokens.of(self.searcher, count)?;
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

/// How much two or more typed words that stand side by side in a document add
/// to its score, as a share of the score of their phrase.
pub(super) const ADJACENT_WORDS_BOOST: Score = 0.2;

/// A word that counts once more for each shingle it begins that was typed.
///
/// Elasticsearch leaves it at that. Here such words count for more still, by
/// a share of the score of each phrase: this finds more of what was meant.
#[derive(Debug, Clone)]
pub(crate) struct ShingledWord {
    of: Shingled,
    /// The word and those typed after it.
    words: Arc<[Term]>,
    /// How many words the shortest typed shingle has.
    min: usize,
}

impl ShingledWord {
    /// For more than one word.
    pub fn boxed(words: Vec<Term>, min: usize, sizes: Sizes, splits: &Arc<Together>) -> Box<dyn Query> {
        Box::new(Self { of: Shingled::new(words[0].field(), sizes, splits), words: words.into(), min })
    }

    pub fn word(&self) -> &Term {
        &self.words[0]
    }

    /// The typed shingles that begin with the word.
    fn shingles(&self) -> impl Iterator<Item = &[Term]> {
        (self.min..=self.words.len()).map(|size| &self.words[..size])
    }

    /// The way Lucene writes it.
    pub fn text(&self, schema: &Schema) -> String {
        let field = schema.get_field_name(self.words[0].field());
        let text = |words: &[Term]| {
            let words: Vec<String> = words.iter().map(value_of).collect();
            format!("{field}:{}", words.join(" "))
        };
        let all: Vec<String> = std::iter::once(&self.words[..1]).chain(self.shingles()).map(text).collect();
        format!("Synonym({})", all.join(" "))
    }
}

impl Query for ShingledWord {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let EnableScoring::Enabled { searcher, statistics_provider } = scoring else {
            return CachedTermQuery::boxed(self.words[0].clone(), IndexRecordOption::Basic).weight(scoring);
        };
        let longer = self.of.statistics(searcher, statistics_provider);
        let with_shingles = FieldStats::new(searcher, &longer, self.of.field)?;
        // A shingle is never in more documents than its first word.
        let word = Similarity::for_same(&with_shingles, &self.words[..1])?;
        let stats = FieldStats::new(searcher, statistics_provider, self.of.field)?;
        let phrases = self.shingles().map(|words| Similarity::for_terms(&stats, words));
        let phrases = phrases.collect::<tantivy::Result<Vec<_>>>()?;
        Ok(Box::new(ShingledWordWeight { words: self.words.clone(), min: self.min, word, phrases }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.words.iter().for_each(|term| visitor(term, true));
    }
}

struct ShingledWordWeight {
    words: Arc<[Term]>,
    min: usize,
    word: Similarity,
    /// Those of the shingles, by their size.
    phrases: Vec<Similarity>,
}

impl ShingledWordWeight {
    fn open(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Option<ShingledWordScorer>> {
        let read = |term: &Term| postings(segment, term, IndexRecordOption::WithFreqsAndPositions);
        let Some(word) = read(&self.words[0])? else { return Ok(None) };
        let mut next = Vec::with_capacity(self.words.len() - 1);
        for term in &self.words[1..] {
            match read(term)? {
                Some(postings) => next.push((postings, Vec::new())),
                None => break,
            }
        }
        Ok(Some(ShingledWordScorer {
            word,
            next,
            min: self.min,
            own: Vec::new(),
            found: vec![0; self.phrases.len()],
            lengths: lengths(segment, self.words[0].field())?,
            similarity: self.word.clone(),
            phrases: self.phrases.clone(),
            boost,
        }))
    }
}

impl Weight for ShingledWordWeight {
    fn scorer(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        Ok(match self.open(segment, boost)? {
            Some(scorer) => Box::new(scorer),
            None => Box::new(EmptyScorer),
        })
    }

    fn explain(&self, segment: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let Some(mut scorer) = self.open(segment, 1.0)? else { return Err(no_match(doc)) };
        if scorer.doc() > doc || scorer.seek(doc) != doc {
            return Err(no_match(doc));
        }
        let mut out = Explanation::new("a word and the typed shingles it begins, sum of:", scorer.score());
        let (length, found) = (scorer.lengths.fieldnorm_id(doc), scorer.found.iter().sum::<u32>());
        out.add_detail(self.word.explain(length, (scorer.word.term_freq() + found) as Score));
        for (similarity, found) in self.phrases.iter().zip(&scorer.found).filter(|(_, found)| **found > 0) {
            let phrase = similarity.explain(length, *found as Score);
            let mut share =
                Explanation::new("words side by side, product of:", phrase.value() * ADJACENT_WORDS_BOOST);
            share.add_const("share", ADJACENT_WORDS_BOOST);
            share.add_detail(phrase);
            out.add_detail(share);
        }
        Ok(out)
    }
}

struct ShingledWordScorer {
    word: SegmentPostings,
    /// The words after it, and where they stand.
    next: Vec<(SegmentPostings, Vec<u32>)>,
    min: usize,
    own: Vec<u32>,
    /// How often each shingle is in the document scored last, by its size.
    found: Vec<u32>,
    lengths: FieldNormReader,
    similarity: Similarity,
    phrases: Vec<Similarity>,
    boost: Score,
}

impl ShingledWordScorer {
    fn count(&mut self) {
        self.found.fill(0);
        let doc = self.word.doc();
        let here =
            self.next.iter_mut().map_while(|(next, _)| (catch_up(next, doc) == doc).then_some(())).count();
        if here + 1 < self.min {
            return;
        }
        self.word.positions(&mut self.own);
        for (next, at) in &mut self.next[..here] {
            next.positions(at);
        }
        for start in &self.own {
            let follows =
                |(n, (_, at)): &(usize, &(_, Vec<u32>))| at.binary_search(&(start + *n as u32 + 1)).is_ok();
            let words = 1 + self.next[..here].iter().enumerate().take_while(follows).count();
            for found in self.found.iter_mut().take((words + 1).saturating_sub(self.min)) {
                *found += 1;
            }
        }
    }
}

impl DocSet for ShingledWordScorer {
    fn advance(&mut self) -> DocId {
        self.word.advance()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if target <= self.word.doc() { self.word.doc() } else { self.word.seek(target) }
    }

    fn doc(&self) -> DocId {
        self.word.doc()
    }

    fn size_hint(&self) -> u32 {
        self.word.size_hint()
    }
}

impl Scorer for ShingledWordScorer {
    fn score(&mut self) -> Score {
        self.count();
        let length = self.lengths.fieldnorm_id(self.word.doc());
        let shingles: u32 = self.found.iter().sum();
        let mut score = self.similarity.score(length, (self.word.term_freq() + shingles) as Score);
        if shingles > 0 {
            let phrases = self.phrases.iter().zip(&self.found).filter(|(_, found)| **found > 0);
            let adjacent = phrases.map(|(similarity, found)| similarity.score(length, *found as Score));
            score += ADJACENT_WORDS_BOOST * adjacent.sum::<Score>();
        }
        self.boost * score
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
