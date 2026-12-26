//! A query that matches fewer documents than the one it wraps: those within
//! certain ranges, those that score high enough, or a share of all.

use std::collections::HashMap;
use std::fmt;
use std::ops::Range;
use std::sync::Arc;

use ruskdb_split::ID_FIELD;
use tantivy::columnar::Column;
use tantivy::index::SegmentId;
use tantivy::query::{EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::schema::IndexRecordOption;
use tantivy::{DocId, DocSet, Score, SegmentReader, TERMINATED, TantivyError, Term};

use crate::leaf::SplitStats;
use crate::query::scripts::asks_script;
use crate::query::two_steps::{TwoSteps, in_steps, steps_of};

/// The documents of each segment that count. Segments left out have none.
pub(crate) type Ranges = HashMap<SegmentId, Range<DocId>>;

/// Memory for the hashes of ids.
const HASH_BYTES: u64 = 64 << 20;

/// A hash of the `_id` of every document, by segment. Nothing but the
/// dictionary of ids has them, which takes a while to read.
#[derive(Clone)]
pub(crate) struct IdHashes(moka::sync::Cache<SegmentId, Arc<Vec<u32>>>);

impl Default for IdHashes {
    fn default() -> Self {
        let weight = |hashes: &Arc<Vec<u32>>| (hashes.len() * 4 + 64).min(u32::MAX as usize) as u32;
        let cache = moka::sync::Cache::builder().max_capacity(HASH_BYTES);
        Self(cache.weigher(move |_, hashes| weight(hashes)).build())
    }
}

/// The same everywhere and always: shares that are asked for one at a time
/// have to go together, whichever node they are asked of.
fn hash_of(id: &[u8]) -> u32 {
    let hash = id.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    });
    (hash ^ (hash >> 32)) as u32
}

impl IdHashes {
    fn of(&self, reader: &SegmentReader) -> tantivy::Result<Arc<Vec<u32>>> {
        let read = || {
            let mut hashes = vec![0; reader.max_doc() as usize];
            let ids = reader.inverted_index(reader.schema().get_field(ID_FIELD)?)?;
            let mut terms = ids.terms().stream()?;
            while terms.advance() {
                let hash = hash_of(terms.key());
                let mut docs = ids.read_postings_from_terminfo(terms.value(), IndexRecordOption::Basic)?;
                while docs.doc() != TERMINATED {
                    hashes[docs.doc() as usize] = hash;
                    docs.advance();
                }
            }
            Ok(Arc::new(hashes))
        };
        self.0.try_get_with(reader.segment_id(), read).map_err(|e: Arc<TantivyError>| (*e).clone())
    }
}

/// What documents are told apart by.
#[derive(Clone)]
pub(crate) enum ShareBy {
    /// A number they hold. The least counts where there are several, so that
    /// no document is in two shares. Those without one are in the first.
    Column(String),
    Id(IdHashes),
}

/// One of `max` shares of the documents.
#[derive(Clone)]
pub(crate) struct Share {
    pub by: ShareBy,
    pub id: u32,
    pub max: u32,
}

impl fmt::Debug for Share {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let by = match &self.by {
            ShareBy::Column(name) => name,
            ShareBy::Id(_) => ID_FIELD,
        };
        write!(f, "{} of {} by {by}", self.id, self.max)
    }
}

/// The numbers that tell the documents of a segment apart.
enum Numbers {
    Column(Option<Column<u64>>),
    Hashes(Arc<Vec<u32>>),
}

impl Numbers {
    fn of(&self, doc: DocId) -> Option<u64> {
        match self {
            Self::Column(column) => column.as_ref().and_then(|column| column.values_for_doc(doc).min()),
            Self::Hashes(hashes) => hashes.get(doc as usize).map(|hash| u64::from(*hash)),
        }
    }
}

impl Share {
    fn has(&self, number: Option<u64>) -> bool {
        // Spreads numbers that have much in common.
        let mixed = number.map_or(0, |number| {
            let mixed = (number ^ (number >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            let mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            mixed ^ (mixed >> 31)
        });
        mixed % u64::from(self.max) == u64::from(self.id)
    }
}

pub(crate) struct Restricted {
    query: Box<dyn Query>,
    docs: Option<Arc<Ranges>>,
    /// The least score, and the statistics to score with even where nobody
    /// asks for scores.
    min_score: Option<(Score, Arc<SplitStats>)>,
    share: Option<Share>,
}

impl Restricted {
    pub(crate) fn to_docs(query: Box<dyn Query>, docs: Ranges) -> Self {
        Self { query, docs: Some(Arc::new(docs)), min_score: None, share: None }
    }

    pub(crate) fn to_share(query: Box<dyn Query>, share: Share) -> Self {
        Self { query, docs: None, min_score: None, share: Some(share) }
    }

    pub(crate) fn to_scores(query: Box<dyn Query>, least: Score, stats: Arc<SplitStats>) -> Self {
        Self { query, docs: None, min_score: Some((least, stats)), share: None }
    }
}

impl Restricted {
    pub fn inner(&self) -> &dyn Query {
        &*self.query
    }
}

impl Clone for Restricted {
    fn clone(&self) -> Self {
        Self {
            query: self.query.box_clone(),
            docs: self.docs.clone(),
            min_score: self.min_score.clone(),
            share: self.share.clone(),
        }
    }
}

impl fmt::Debug for Restricted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let least = self.min_score.as_ref().map(|(least, _)| least);
        f.debug_struct("Restricted")
            .field("query", &self.query)
            .field("docs", &self.docs)
            .field("min_score", &least)
            .field("share", &self.share)
            .finish()
    }
}

impl Query for Restricted {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let weight = match &self.min_score {
            Some((_, stats)) => {
                let stats: &SplitStats = stats;
                self.query.weight(EnableScoring::enabled_from_statistics_provider(stats, stats.searcher()))?
            }
            None => self.query.weight(scoring)?,
        };
        let min_score = self.min_score.as_ref().map(|(least, _)| *least);
        Ok(Box::new(RestrictedWeight {
            weight,
            asks_script: asks_script(&*self.query),
            docs: self.docs.clone(),
            min_score,
            share: self.share.clone(),
        }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.query.query_terms(visitor);
    }
}

struct RestrictedWeight {
    weight: Box<dyn Weight>,
    /// Whether a script has a say in what matches.
    asks_script: bool,
    docs: Option<Arc<Ranges>>,
    min_score: Option<Score>,
    share: Option<Share>,
}

impl Weight for RestrictedWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let docs = match &self.docs {
            Some(docs) => docs.get(&reader.segment_id()).cloned().unwrap_or(0..0),
            None => 0..TERMINATED,
        };
        let share = match &self.share {
            Some(share) => {
                let numbers = match &share.by {
                    ShareBy::Column(name) => {
                        Numbers::Column(reader.fast_fields().u64_lenient(name)?.map(|(column, _)| column))
                    }
                    ShareBy::Id(hashes) => Numbers::Hashes(hashes.of(reader)?),
                };
                Some((share.clone(), numbers))
            }
            None => None,
        };
        let (inner, min_score) = (self.weight.scorer(reader, boost)?, self.min_score);
        if self.asks_script {
            return Ok(in_steps(RestrictedSteps { inner: steps_of(inner), docs, min_score, share }, reader));
        }
        let mut scorer = RestrictedScorer { inner, end: docs.end, min_score, share };
        if scorer.inner.doc() < docs.start {
            scorer.inner.seek(docs.start);
        }
        scorer.settle();
        Ok(Box::new(scorer))
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        if steps_of(self.scorer(reader, 1.0)?).first_within(doc..doc + 1).is_none() {
            return Err(TantivyError::InvalidArgument(format!("Document #({doc}) does not match")));
        }
        self.weight.explain(reader, doc)
    }
}

/// The same for a query that asks a script, which sees nothing of what is
/// left out here.
struct RestrictedSteps {
    inner: Box<dyn TwoSteps>,
    docs: Range<DocId>,
    min_score: Option<Score>,
    share: Option<(Share, Numbers)>,
}

impl TwoSteps for RestrictedSteps {
    fn propose(&mut self, target: DocId) -> DocId {
        let mut target = target.max(self.docs.start);
        while target < self.docs.end {
            let doc = self.inner.propose(target);
            if doc < self.docs.end
                && self.share.as_ref().is_some_and(|(share, numbers)| !share.has(numbers.of(doc)))
            {
                target = doc + 1;
                continue;
            }
            return if doc < self.docs.end { doc } else { TERMINATED };
        }
        TERMINATED
    }

    fn follow(&mut self) {
        self.inner.follow();
    }

    fn confirm(&mut self) -> bool {
        self.inner.confirm() && self.min_score.is_none_or(|least| self.inner.score() >= least)
    }

    fn score(&mut self) -> Score {
        self.inner.score()
    }

    fn size_hint(&self) -> u32 {
        self.inner.size_hint()
    }

    fn cost(&self) -> u64 {
        self.inner.cost()
    }
}

struct RestrictedScorer {
    inner: Box<dyn Scorer>,
    end: DocId,
    min_score: Option<Score>,
    share: Option<(Share, Numbers)>,
}

impl RestrictedScorer {
    /// Moves on to the next document that counts, if this one does not.
    fn settle(&mut self) -> DocId {
        if let Some(least) = self.min_score {
            while self.inner.doc() < self.end && self.inner.score() < least {
                self.inner.advance();
            }
        }
        if let Some((share, numbers)) = &self.share {
            while self.inner.doc() < self.end && !share.has(numbers.of(self.inner.doc())) {
                self.inner.advance();
            }
        }
        self.doc()
    }
}

impl DocSet for RestrictedScorer {
    fn advance(&mut self) -> DocId {
        if self.doc() == TERMINATED {
            return TERMINATED;
        }
        self.inner.advance();
        self.settle()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.doc() >= target {
            return self.doc();
        }
        if target >= self.end {
            // Nothing after it is of interest, so it need not get there.
            self.end = 0;
            return TERMINATED;
        }
        self.inner.seek(target);
        self.settle()
    }

    fn doc(&self) -> DocId {
        let doc = self.inner.doc();
        if doc < self.end { doc } else { TERMINATED }
    }

    fn size_hint(&self) -> u32 {
        self.inner.size_hint()
    }

    fn cost(&self) -> u64 {
        self.inner.cost()
    }
}

impl Scorer for RestrictedScorer {
    fn score(&mut self) -> Score {
        self.inner.score()
    }
}
