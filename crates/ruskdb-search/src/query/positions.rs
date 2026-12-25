//! Queries on where words stand in a field: loose phrases, spans and
//! intervals.
//!
//! All of them work alike. A [`Pattern`] names the documents that hold the
//! words at all, and only in those are positions read, to see how often and
//! how closely the words stand as asked. That is the frequency a document
//! is scored by; where it is zero the document does not match.

use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap};
use std::fmt::Debug;
use std::ops::Bound;
use std::sync::Arc;

use tantivy::fieldnorm::FieldNormReader;
use tantivy::postings::{Postings, SegmentPostings};
use tantivy::query::{
    Bm25StatisticsProvider, EmptyScorer, EnableScoring, Explanation, Query, Scorer, Weight,
};
use tantivy::schema::{Field, FieldType, IndexRecordOption, Schema};
use tantivy::{DocId, DocSet, Score, SegmentReader, TERMINATED, TantivyError, Term};

use super::automaton::Matcher;
use super::constant::no_match;
use super::pattern::{most_common, words};
use super::similarity::{FieldStats, Similarity, lengths};
use crate::describe::value_of;
use crate::fuzzy::Near;
use crate::phrase::catch_up;
use crate::together::{Choice, Segments, Together};

/// Words that may stand in one place.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum Wanted {
    These(Vec<Term>),
    /// The words of the field that match, at most so many.
    Like {
        field: Field,
        matcher: Arc<Matcher>,
        most: usize,
        too_many: TooMany,
    },
    /// All words of the field that match, looked up as each segment is
    /// opened. If they are beginnings of words, `typed` are the ones that
    /// were asked for, each of which counts as one word.
    Every {
        field: Field,
        matcher: Arc<Matcher>,
        typed: Vec<Term>,
    },
    /// Those a few letters away from a word.
    Near(Near),
    /// Those from one word to another, at most so many.
    Between {
        field: Field,
        lower: Bound<String>,
        upper: Bound<String>,
        most: usize,
    },
}

/// One end of a range, and the bracket it has.
fn end<'a>(bound: &'a Bound<String>, brackets: [&'a str; 2]) -> (&'a str, &'a str) {
    match bound {
        Bound::Included(word) => (word, brackets[0]),
        Bound::Excluded(word) => (word, brackets[1]),
        Bound::Unbounded => ("*", brackets[0]),
    }
}

/// What to do about more words than there may be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum TooMany {
    Refuse,
    KeepFirst,
}

impl Wanted {
    /// The words or the pattern, as Lucene writes them.
    pub fn text(&self) -> String {
        match self {
            Self::These(terms) if terms.len() == 1 => value_of(&terms[0]),
            Self::These(terms) => {
                let words: Vec<String> = terms.iter().map(value_of).collect();
                format!("({})", words.join(" "))
            }
            Self::Like { matcher, .. } | Self::Every { matcher, .. } => matcher.text.clone(),
            Self::Near(near) => value_of(&near.term) + if near.reach.prefix { "*" } else { "~" },
            Self::Between { lower, upper, .. } => {
                let (from, open) = end(lower, ["[", "{"]);
                let (to, close) = end(upper, ["]", "}"]);
                format!("{open}{from} TO {to}{close}")
            }
        }
    }

    /// Shows the words, if no pattern stands for them.
    pub fn typed<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        if let Self::These(terms) = self {
            terms.iter().for_each(|term| visitor(term, true));
        }
    }

    /// The words there are.
    pub fn resolve(&self, segments: &Segments<'_>) -> tantivy::Result<Self> {
        let (mut found, most, too_many): (Vec<Term>, usize, TooMany) = match self {
            Self::These(_) | Self::Every { .. } => return Ok(self.clone()),
            Self::Near(near) => {
                let (found, _) = near.expansions(segments)?;
                return Ok(Self::These(found.into_iter().map(|(term, _)| term).collect()));
            }
            Self::Like { field, matcher, most, too_many } => {
                let found = words(segments, *field, matcher, most + 1)?;
                (found.into_iter().map(|(term, _)| term).collect(), *most, *too_many)
            }
            Self::Between { field, lower, upper, most } => {
                (between(segments, *field, lower, upper, most + 1)?, *most, TooMany::Refuse)
            }
        };
        if found.len() > most && too_many == TooMany::Refuse {
            let why = format!("a pattern stands for too many words, more than {most}");
            return Err(TantivyError::InvalidArgument(why));
        }
        found.truncate(most);
        Ok(Self::These(found))
    }

    pub fn is_open(&self) -> bool {
        !matches!(self, Self::These(_) | Self::Every { .. })
    }

    pub fn field(&self) -> Option<Field> {
        match self {
            Self::These(terms) => terms.first().map(Term::field),
            Self::Like { field, .. } | Self::Every { field, .. } | Self::Between { field, .. } => {
                Some(*field)
            }
            Self::Near(near) => Some(near.term.field()),
        }
    }

    pub fn terms(&self) -> &[Term] {
        match self {
            Self::These(terms) | Self::Every { typed: terms, .. } => terms,
            _ => &[],
        }
    }

    /// How many documents each of the words is in.
    fn held(&self, segments: &Segments<'_>, stats: &FieldStats<'_>) -> tantivy::Result<Vec<u64>> {
        match self {
            // The most common word with a beginning stands for all of them.
            Self::Every { typed, .. } if !typed.is_empty() => {
                let held = |term: &Term| Ok(Near::prefix(term.clone()).expansions(segments)?.1);
                typed.iter().map(held).collect()
            }
            Self::Every { field, matcher, .. } => Ok(vec![most_common(segments, *field, matcher)?]),
            words => words.terms().iter().map(|term| stats.doc_freq(term)).collect(),
        }
    }
}

/// What words are worth together, or nothing if their terms say that. Those
/// for one place are the same word.
pub(super) fn worth(
    segments: &Segments<'_>,
    field: Field,
    places: &[&Wanted],
) -> tantivy::Result<Option<Similarity>> {
    if !places.iter().any(|words| matches!(words, Wanted::Every { .. })) {
        return Ok(None);
    }
    let stats = FieldStats::new(segments.searcher(), segments.statistics(), field)?;
    let mut worth = 0.0;
    for words in places {
        let held = words.held(segments, &stats)?.into_iter().filter(|held| *held > 0);
        worth += match places.len() {
            1 => held.max().map_or(0.0, |held| stats.idf(held)),
            _ => held.map(|held| stats.idf(held)).sum(),
        };
    }
    Ok(Some(Similarity::new(worth, stats.average())))
}

/// The first words of a field from `lower` to `upper`.
fn between(
    segments: &Segments<'_>,
    field: Field,
    lower: &Bound<String>,
    upper: &Bound<String>,
    limit: usize,
) -> tantivy::Result<Vec<Term>> {
    let mut found = BTreeSet::new();
    for segment in segments.iter() {
        let inverted = segment.inverted_index(field)?;
        let range = inverted.terms().range();
        let range = match lower {
            Bound::Included(from) => range.ge(from),
            Bound::Excluded(after) => range.gt(after),
            Bound::Unbounded => range,
        };
        let mut stream = match upper {
            Bound::Included(to) => range.le(to),
            Bound::Excluded(before) => range.lt(before),
            Bound::Unbounded => range,
        }
        .into_stream()?;
        for _ in 0..limit {
            if !stream.advance() {
                break;
            }
            found.extend(std::str::from_utf8(stream.key()).map(str::to_string));
        }
    }
    Ok(found.into_iter().take(limit).map(|word| Term::from_field_text(field, &word)).collect())
}

/// Where any of some words stand in the documents of a segment.
pub(super) struct Words {
    postings: Vec<SegmentPostings>,
    /// Those that are at the current document.
    here: Vec<usize>,
    /// The others, by the document they are at.
    ahead: BinaryHeap<Reverse<(DocId, usize)>>,
    doc: DocId,
    /// All words of a value are in the first place there is.
    placeless: bool,
}

impl Words {
    pub fn open(segment: &SegmentReader, words: &Wanted) -> tantivy::Result<Self> {
        let option = IndexRecordOption::WithFreqsAndPositions;
        let mut postings = Vec::new();
        let field = words.field().map(|field| segment.schema().get_field_entry(field).field_type());
        let kept = field.and_then(FieldType::get_index_record_option);
        let placeless = kept.is_some_and(|kept| !kept.has_positions());
        if let Wanted::Every { field, matcher, .. } = words {
            let inverted = segment.inverted_index(*field)?;
            let mut stream = inverted.terms().search(&**matcher).into_stream()?;
            while stream.advance() {
                postings.push(inverted.read_postings_from_terminfo(stream.value(), option)?);
            }
        } else {
            for term in words.terms() {
                let inverted = segment.inverted_index(term.field())?;
                postings.extend(inverted.read_postings(term, option)?);
            }
        }
        let ahead = postings.iter().enumerate().map(|(n, postings)| Reverse((postings.doc(), n)));
        let mut words = Self { ahead: ahead.collect(), postings, here: Vec::new(), doc: 0, placeless };
        words.settle();
        Ok(words)
    }

    /// How many documents hold any of the words, at most.
    pub fn size(&self) -> u32 {
        self.postings.iter().fold(0, |sum, postings| sum.saturating_add(postings.doc_freq()))
    }

    /// The first document at or after `target`, never one before the
    /// current one.
    pub fn seek_to(&mut self, target: DocId) -> DocId {
        if self.doc >= target {
            return self.doc;
        }
        if let [only] = &mut self.postings[..] {
            self.doc = catch_up(only, target);
            return self.doc;
        }
        while let Some(n) = self.here.pop() {
            self.move_to(n, target);
        }
        while let Some(&Reverse((doc, n))) = self.ahead.peek()
            && doc < target
        {
            self.ahead.pop();
            self.move_to(n, target);
        }
        self.settle();
        self.doc
    }

    fn move_to(&mut self, n: usize, target: DocId) {
        let doc = catch_up(&mut self.postings[n], target);
        if doc != TERMINATED {
            self.ahead.push(Reverse((doc, n)));
        }
    }

    fn settle(&mut self) {
        self.doc = self.ahead.peek().map_or(TERMINATED, |Reverse((doc, _))| *doc);
        while let Some(&Reverse((doc, n))) = self.ahead.peek()
            && doc == self.doc
        {
            self.ahead.pop();
            self.here.push(n);
        }
    }

    /// How often the words occur in the current document.
    pub fn frequency(&self) -> u32 {
        self.here.iter().map(|n| self.postings[*n].term_freq()).sum()
    }

    /// Where, in order.
    pub fn positions(&mut self, out: &mut Vec<u32>) {
        out.clear();
        if self.placeless {
            out.extend((!self.here.is_empty()).then_some(0));
            return;
        }
        for n in &self.here {
            self.postings[*n].append_positions_with_offset(0, out);
        }
        if self.here.len() > 1 {
            out.sort_unstable();
        }
    }
}

/// The first document at or after `target` that all have.
pub(super) fn seek_all<T>(all: &mut [T], mut target: DocId, seek: impl Fn(&mut T, DocId) -> DocId) -> DocId {
    if all.is_empty() {
        return TERMINATED;
    }
    'from: loop {
        for one in all.iter_mut() {
            let at = seek(one, target);
            if at == TERMINATED {
                return TERMINATED;
            }
            if at > target {
                target = at;
                continue 'from;
            }
        }
        return target;
    }
}

/// Some words in one segment, and how they have to stand.
pub(super) trait Pattern: Send + 'static {
    /// The first document at or after `target` that may match. Never goes
    /// back.
    fn seek_to(&mut self, target: DocId) -> DocId;

    /// How many documents may match, at most.
    fn size(&self) -> u32;

    /// What [`frequency`](Self::frequency) cannot exceed in the document
    /// it is at, known without reading positions.
    fn at_most(&self) -> Score {
        Score::INFINITY
    }

    /// How often and how closely the words stand as asked in the document
    /// it is at. Zero if they never do.
    fn frequency(&mut self) -> Score;

    /// Whether they ever do, which may be quicker to say.
    fn matches(&mut self) -> bool {
        self.frequency() > 0.0
    }
}

/// What words are looked for and how they have to stand.
pub(super) trait Shape: Debug + Clone + Send + Sync + 'static {
    /// The field whose words and lengths a score depends on, or none if it
    /// only depends on how close the words are.
    fn field(&self) -> Option<Field>;

    /// The same with every pattern replaced by the words it stands for.
    fn resolve(&self, segments: &Segments<'_>) -> tantivy::Result<Self>;

    /// Whether there are patterns in it.
    fn is_open(&self) -> bool;

    /// What it asks for, as Lucene writes it.
    fn text(&self, schema: &Schema) -> String;

    /// The words of a resolved shape, each as often as it counts.
    fn terms(&self) -> Vec<Term>;

    /// Shows the words that were asked for as they are.
    fn typed<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool));

    fn open(&self, segment: &SegmentReader) -> tantivy::Result<Box<dyn Pattern>>;

    /// How long the documents are.
    fn lengths(&self, segment: &SegmentReader, field: Field) -> tantivy::Result<FieldNormReader> {
        lengths(segment, field)
    }

    /// What a resolved shape is worth, if not as much as all its words.
    fn similarity(&self, _: &Segments<'_>) -> tantivy::Result<Option<Similarity>> {
        Ok(None)
    }
}

#[derive(Debug, Clone)]
pub(super) struct PositionalQuery<S> {
    shape: S,
    resolved: Choice<S>,
    similarity: Choice<Option<Similarity>>,
}

impl<S: Shape> PositionalQuery<S> {
    pub fn boxed(shape: S, splits: &Arc<Together>) -> Box<dyn Query> {
        // Where every word is known there is nothing to choose.
        let resolved = if shape.is_open() { splits.choice() } else { Choice::default() };
        Box::new(Self { shape, resolved, similarity: splits.for_scores() })
    }

    pub fn shape(&self) -> &S {
        &self.shape
    }
}

enum Rank {
    /// As a word that occurs so often.
    Words(Field, Similarity),
    /// Nearer to one the more there is.
    Closeness,
}

struct PositionalWeight<S> {
    shape: S,
    rank: Option<Rank>,
}

impl<S: Shape> Query for PositionalQuery<S> {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let Some(searcher) = scoring.searcher() else {
            return Err(TantivyError::InvalidArgument("where words stand needs a searcher".into()));
        };
        let shape = S::clone(&*self.resolved.of(searcher, |segments| self.shape.resolve(segments))?);
        let rank = match (&scoring, shape.field()) {
            (EnableScoring::Disabled { .. }, _) => None,
            (_, None) => Some(Rank::Closeness),
            (EnableScoring::Enabled { statistics_provider, .. }, Some(field)) => {
                let own = self.similarity.of(searcher, |segments| shape.similarity(segments))?;
                let similarity = match &*own {
                    Some(own) => own.clone(),
                    None => {
                        let stats = FieldStats::new(searcher, *statistics_provider, field)?;
                        Similarity::for_terms(&stats, &shape.terms())?
                    }
                };
                Some(Rank::Words(field, similarity))
            }
        };
        Ok(Box::new(PositionalWeight { shape, rank }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.shape.typed(visitor);
    }
}

impl<S: Shape> PositionalWeight<S> {
    /// At the first document that may match.
    fn open(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<PositionalScorer> {
        let ranked = match &self.rank {
            None => Ranked::Same(boost),
            Some(Rank::Closeness) => Ranked::Closeness(boost),
            Some(Rank::Words(field, similarity)) => {
                Ranked::Words(similarity.clone(), self.shape.lengths(segment, *field)?, boost)
            }
        };
        let mut pattern = self.shape.open(segment)?;
        let doc = pattern.seek_to(0);
        Ok(PositionalScorer { pattern, ranked, doc, frequency: 0.0 })
    }
}

impl<S: Shape> Weight for PositionalWeight<S> {
    fn scorer(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let mut scorer = self.open(segment, boost)?;
        match scorer.settle() {
            TERMINATED => Ok(Box::new(EmptyScorer)),
            _ => Ok(Box::new(scorer)),
        }
    }

    fn explain(&self, segment: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let PositionalScorer { mut pattern, ranked, doc: first, .. } = self.open(segment, 1.0)?;
        let frequency = if first <= doc && pattern.seek_to(doc) == doc { pattern.frequency() } else { 0.0 };
        if frequency <= 0.0 {
            return Err(no_match(doc));
        }
        if let Ranked::Words(similarity, lengths, _) = &ranked {
            return Ok(similarity.explain(lengths.fieldnorm_id(doc), frequency));
        }
        let mut out = Explanation::new("score, computed as freq / (freq + 1)", ranked.score(doc, frequency));
        out.add_const("freq, how often the words stand as asked, less for loose matches", frequency);
        Ok(out)
    }

    fn for_each_pruning(
        &self,
        mut threshold: Score,
        segment: &SegmentReader,
        callback: &mut dyn FnMut(DocId, Score) -> Score,
    ) -> tantivy::Result<()> {
        let PositionalScorer { mut pattern, ranked, mut doc, .. } = self.open(segment, 1.0)?;
        while doc != TERMINATED {
            // Reading positions is what costs, so not for a document that
            // cannot be among the best however its words stand.
            if ranked.score(doc, pattern.at_most()) > threshold {
                let frequency = pattern.frequency();
                let score = ranked.score(doc, frequency);
                if frequency > 0.0 && score > threshold {
                    threshold = callback(doc, score);
                }
            }
            doc = pattern.seek_to(doc + 1);
        }
        Ok(())
    }
}

enum Ranked {
    Same(Score),
    Closeness(Score),
    Words(Similarity, FieldNormReader, Score),
}

impl Ranked {
    fn score(&self, doc: DocId, frequency: Score) -> Score {
        match self {
            Self::Same(boost) => *boost,
            Self::Closeness(boost) if frequency.is_infinite() => *boost,
            Self::Closeness(boost) => boost * (frequency / (frequency + 1.0)),
            Self::Words(similarity, lengths, boost) => {
                boost * similarity.score(lengths.fieldnorm_id(doc), frequency)
            }
        }
    }
}

struct PositionalScorer {
    pattern: Box<dyn Pattern>,
    ranked: Ranked,
    doc: DocId,
    frequency: Score,
}

impl PositionalScorer {
    /// Goes on to a document that does match, unless this one does.
    fn settle(&mut self) -> DocId {
        while self.doc != TERMINATED {
            self.frequency = match self.ranked {
                Ranked::Same(_) => f32::from(self.pattern.matches()),
                _ => self.pattern.frequency(),
            };
            if self.frequency > 0.0 {
                break;
            }
            self.doc = self.pattern.seek_to(self.doc + 1);
        }
        self.doc
    }
}

impl DocSet for PositionalScorer {
    fn advance(&mut self) -> DocId {
        if self.doc == TERMINATED {
            return TERMINATED;
        }
        self.doc = self.pattern.seek_to(self.doc + 1);
        self.settle()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.doc >= target {
            return self.doc;
        }
        self.doc = self.pattern.seek_to(target);
        self.settle()
    }

    fn doc(&self) -> DocId {
        self.doc
    }

    fn size_hint(&self) -> u32 {
        self.pattern.size()
    }
}

impl Scorer for PositionalScorer {
    fn score(&mut self) -> Score {
        self.ranked.score(self.doc, self.frequency)
    }
}
