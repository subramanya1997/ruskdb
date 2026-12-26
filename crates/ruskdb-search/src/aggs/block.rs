//! How documents travel down the tree of collectors: in blocks, each
//! document with the bucket of the parent it is in.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use ruskdb_common::{Problem, Result};
use serde_json::Value;
use tantivy::DocId;

use super::partial::Partial;

/// Documents handed on at once. Their values fit in the first level cache.
pub(crate) const BLOCK: usize = 1024;

/// Buckets one request may return, unless `search.max_buckets` says less.
/// This is also what splits may tell of at once.
pub const MAX_BUCKETS: usize = 65_536;

/// What the settings of the cluster say about aggregations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AggregationRules {
    /// How many buckets an answer may have. There are never more than
    /// [`MAX_BUCKETS`].
    pub most_buckets: usize,
    /// Whether the dictionary of a field may tell how many documents have
    /// each of its words, so that none of these is looked at.
    pub reads_counts: bool,
}

impl Default for AggregationRules {
    fn default() -> Self {
        Self { most_buckets: MAX_BUCKETS, reads_counts: true }
    }
}

/// Memory the collectors of one request may hold at a time.
const MAX_BYTES: u64 = 500 << 20;

/// The bucket of a document that is in none of them, and the number of a
/// bucket that no document is in.
pub(crate) const NOWHERE: u32 = u32::MAX;

/// Which bucket of the parent the documents of a block are in.
#[derive(Clone, Copy)]
pub(crate) enum Owners<'a> {
    All(u32),
    Each(&'a [u32]),
}

impl Owners<'_> {
    #[inline(always)]
    pub fn of(&self, at: usize) -> u32 {
        match self {
            Owners::All(owner) => *owner,
            Owners::Each(owners) => owners[at],
        }
    }
}

/// Documents in ascending order. One that is in several buckets of the
/// parent occurs once for each.
#[derive(Clone, Copy)]
pub(crate) struct Block<'a> {
    pub docs: &'a [DocId],
    pub owners: Owners<'a>,
    /// Buckets the parent has so far. All owners are less than this.
    pub buckets: u32,
    /// For collectors that asked for scores.
    pub scores: Option<&'a [f32]>,
    /// How many documents each one stands for, if not one.
    pub weights: Option<&'a [u32]>,
}

impl Block<'_> {
    #[inline(always)]
    pub fn weight(&self, at: usize) -> u64 {
        self.weights.map_or(1, |weights| u64::from(weights[at]))
    }
}

/// Gathers what one aggregation needs from the documents of a segment,
/// apart for each bucket of the aggregation above it.
pub(crate) trait Collector {
    fn collect(&mut self, block: &Block<'_>) -> Result<()>;

    /// Does what has to be done with what was gathered before there can be
    /// answers for these buckets. [`finish`](Self::finish) sees to it by
    /// itself: this is for those who want to know how long it takes.
    fn settle(&mut self, _owners: &[u32]) -> Result<()> {
        Ok(())
    }

    /// What was gathered for each of these buckets of the parent, some of
    /// which may not have got any document. Several of them may be
    /// [`NOWHERE`]. Called once.
    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>>;

    /// A number of each of the answers as they stand, to order the parent's
    /// buckets by: this one's own, or that of the aggregation `steps` lead
    /// to.
    fn peek(&mut self, owners: &[u32], _steps: &[usize], _property: Option<&str>) -> Result<Vec<f64>> {
        Ok(vec![f64::NAN; owners.len()])
    }

    /// What there is to say about its work besides how long it took.
    fn details(&self) -> Vec<(&'static str, Value)> {
        Vec::new()
    }
}

/// Combinations of values the documents of a request may have.
const MAX_WORK: u64 = 1 << 32;

/// Bytes of documents the collectors of a request may take apart.
const MAX_READ: u64 = 1 << 30;

/// What all collectors of a request may take together.
pub(crate) struct Budget {
    bytes: AtomicU64,
    work: AtomicU64,
    read: AtomicU64,
}

impl Budget {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { bytes: AtomicU64::new(0), work: AtomicU64::new(0), read: AtomicU64::new(0) })
    }

    /// Takes note of as many combinations of values, which a few documents
    /// can have very many of.
    pub fn work(&self, count: usize) -> Result<()> {
        if self.work.fetch_add(count as u64, Relaxed) <= MAX_WORK {
            return Ok(());
        }
        let reason = format!("The documents have more than [{MAX_WORK}] combinations of values");
        Err(Problem::bad("illegal_argument_exception", reason).into())
    }

    /// Takes note of as many bytes of documents that are parsed.
    pub fn read(&self, bytes: usize) -> Result<()> {
        if self.read.fetch_add(bytes as u64, Relaxed) <= MAX_READ {
            return Ok(());
        }
        let reason = format!(
            "The documents an aggregation has to parse have more than [{MAX_READ}] bytes. A [sampler] around \
             it has it look at the best ones only"
        );
        Err(Problem::bad("illegal_argument_exception", reason).into())
    }
}

/// Memory a collector accounts for until it is dropped.
pub(crate) struct Lease {
    budget: Arc<Budget>,
    bytes: u64,
}

impl Lease {
    pub fn new(budget: &Arc<Budget>) -> Self {
        Self { budget: budget.clone(), bytes: 0 }
    }

    /// Accounts for `bytes` more.
    pub fn more(&mut self, bytes: usize) -> Result<()> {
        match bytes {
            0 => Ok(()),
            bytes => self.hold(self.bytes as usize + bytes),
        }
    }

    /// Accounts for `bytes` in total from now on.
    pub fn hold(&mut self, bytes: usize) -> Result<()> {
        let bytes = bytes as u64;
        if bytes <= self.bytes {
            return Ok(());
        }
        let more = bytes - self.bytes;
        self.bytes = bytes;
        let held = self.budget.bytes.fetch_add(more, Relaxed) + more;
        too_large(held)
    }
}

/// Fails if `held` bytes are more than a request may have.
pub(crate) fn too_large(held: u64) -> Result<()> {
    if held <= MAX_BYTES {
        return Ok(());
    }
    let reason = format!(
        "[request] Data too large, the aggregations of this request would hold [{held}] bytes, which is more \
         than the limit of [{MAX_BYTES}]"
    );
    Err(Problem::new(429, "circuit_breaking_exception", reason)
        .with("bytes_wanted", held)
        .with("bytes_limit", MAX_BYTES)
        .with("durability", "TRANSIENT")
        .into())
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.budget.bytes.fetch_sub(self.bytes, Relaxed);
    }
}

/// The collectors below an aggregation, or the ones at the top.
pub(crate) struct Subs {
    list: Vec<Box<dyn Collector>>,
    heavy: bool,
    /// Whether any here, or inside of them, tells of terms without documents.
    pub lists_zeros: bool,
    docs: Vec<DocId>,
    owners: Vec<u32>,
    scores: Vec<f32>,
    weights: Vec<u32>,
    later: Option<Later>,
}

/// Documents kept until it is known which buckets are worth the work.
struct Later {
    docs: Vec<DocId>,
    owners: Vec<u32>,
    scores: Vec<f32>,
    weights: Vec<u32>,
    lease: Lease,
}

impl Subs {
    /// `heavy` if it is worth to [`defer`](Self::defer) them.
    pub fn new(list: Vec<Box<dyn Collector>>, heavy: bool) -> Self {
        Self {
            list,
            heavy,
            lists_zeros: false,
            docs: Vec::new(),
            owners: Vec::new(),
            scores: Vec::new(),
            weights: Vec::new(),
            later: None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    pub fn is_heavy(&self) -> bool {
        self.heavy
    }

    /// Has the collectors see only the documents of buckets that
    /// [`finish`](Self::finish) is called for.
    pub fn defer(&mut self, budget: &Arc<Budget>) {
        self.later = Some(Later {
            docs: Vec::new(),
            owners: Vec::new(),
            scores: Vec::new(),
            weights: Vec::new(),
            lease: Lease::new(budget),
        });
    }

    /// Hands a block to every collector as it is.
    pub fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        if let Some(later) = &mut self.later {
            return later.keep(block);
        }
        self.list.iter_mut().try_for_each(|collector| collector.collect(block))
    }

    /// Hands on documents of `block` with the buckets they are in now, of
    /// which there are `count`. `at` says which document of the block each
    /// bucket is for; without it there is one for each. Those that are
    /// [`NOWHERE`] go no further.
    pub fn pass(&mut self, block: &Block<'_>, at: Option<&[u32]>, buckets: &[u32], count: u32) -> Result<()> {
        if self.list.is_empty() || buckets.is_empty() {
            return Ok(());
        }
        // Checked at once, which is cheap, as most often all go somewhere.
        let all = !buckets.contains(&NOWHERE);
        if let (None, true) = (at, all) {
            let block = Block { owners: Owners::Each(buckets), buckets: count, ..*block };
            return self.collect(&block);
        }
        let (mut docs, mut owners) = (std::mem::take(&mut self.docs), std::mem::take(&mut self.owners));
        let (mut scores, mut weights) = (std::mem::take(&mut self.scores), std::mem::take(&mut self.weights));
        docs.clear();
        owners.clear();
        scores.clear();
        weights.clear();
        let mut push = |at: usize, bucket: u32| {
            docs.push(block.docs[at]);
            owners.push(bucket);
            if let Some(given) = block.scores {
                scores.push(given[at]);
            }
            if let Some(given) = block.weights {
                weights.push(given[at]);
            }
        };
        match at {
            Some(at) => {
                for (&at, &bucket) in at.iter().zip(buckets) {
                    if bucket != NOWHERE {
                        push(at as usize, bucket);
                    }
                }
            }
            None => {
                for (at, &bucket) in buckets.iter().enumerate() {
                    if bucket != NOWHERE {
                        push(at, bucket);
                    }
                }
            }
        }
        let result = if docs.is_empty() {
            Ok(())
        } else {
            self.collect(&Block {
                docs: &docs,
                owners: Owners::Each(&owners),
                buckets: count,
                scores: block.scores.map(|_| &scores[..]),
                weights: block.weights.map(|_| &weights[..]),
            })
        };
        (self.docs, self.owners, self.scores, self.weights) = (docs, owners, scores, weights);
        result
    }

    /// What was gathered for each of these buckets, by collector.
    pub fn finish(&mut self, buckets: &[u32]) -> Result<Vec<Vec<Partial>>> {
        if std::mem::take(&mut self.lists_zeros) {
            // Has them tell even if there is no bucket.
            let mut parts = self.finish(&[buckets, &[NOWHERE]].concat())?;
            parts.pop();
            return Ok(parts);
        }
        let mut out: Vec<Vec<Partial>> =
            buckets.iter().map(|_| Vec::with_capacity(self.list.len())).collect();
        if self.list.is_empty() || buckets.is_empty() {
            return Ok(out);
        }
        let renamed: Vec<u32>;
        let buckets = match self.later.take() {
            Some(later) => {
                later.replay(buckets.chunks(1), &mut self.list)?;
                renamed = (0..buckets.len() as u32).collect();
                &renamed[..]
            }
            None => buckets,
        };
        for collector in &mut self.list {
            let partials = collector.finish(buckets)?;
            debug_assert_eq!(partials.len(), buckets.len());
            for (all, partial) in out.iter_mut().zip(partials) {
                all.push(partial);
            }
        }
        Ok(out)
    }

    /// The same for sets of buckets that turned out to belong together. Only
    /// after [`defer`](Self::defer).
    pub fn finish_sets(&mut self, sets: &[Vec<u32>]) -> Result<Vec<Vec<Partial>>> {
        if let Some(later) = self.later.take()
            && !self.list.is_empty()
        {
            later.replay(sets.iter().map(Vec::as_slice), &mut self.list)?;
        }
        self.finish(&(0..sets.len() as u32).collect::<Vec<_>>())
    }

    /// See [`Collector::peek`].
    pub fn peek(&mut self, buckets: &[u32], steps: &[usize], property: Option<&str>) -> Result<Vec<f64>> {
        match steps.split_first() {
            Some((first, rest)) => self.list[*first].peek(buckets, rest, property),
            None => Ok(vec![f64::NAN; buckets.len()]),
        }
    }
}

impl Later {
    fn keep(&mut self, block: &Block<'_>) -> Result<()> {
        self.docs.extend_from_slice(block.docs);
        match block.owners {
            Owners::All(owner) => self.owners.resize(self.docs.len(), owner),
            Owners::Each(owners) => self.owners.extend_from_slice(owners),
        }
        self.scores.extend_from_slice(block.scores.unwrap_or_default());
        self.weights.extend_from_slice(block.weights.unwrap_or_default());
        self.lease.hold(4 * (self.docs.capacity() + self.owners.capacity() + self.scores.capacity()))
    }

    /// Shows the collectors the documents of these sets of buckets, each of
    /// which is one bucket to them, numbered in the order they come.
    fn replay<'a>(
        self,
        wanted: impl ExactSizeIterator<Item = &'a [u32]>,
        list: &mut [Box<dyn Collector>],
    ) -> Result<()> {
        let buckets = wanted.len() as u32;
        let known = self.owners.iter().copied().max().map_or(0, |last| last as usize + 1);
        let mut number = vec![NOWHERE; known];
        for (n, set) in (0..).zip(wanted) {
            for &bucket in set {
                if let Some(slot) = number.get_mut(bucket as usize) {
                    *slot = n;
                }
            }
        }
        let (mut docs, mut owners) = (Vec::with_capacity(BLOCK), Vec::with_capacity(BLOCK));
        let (mut scores, mut weights) = (Vec::new(), Vec::new());
        let mut from = 0;
        while from < self.docs.len() {
            docs.clear();
            owners.clear();
            scores.clear();
            weights.clear();
            while from < self.docs.len() && docs.len() < BLOCK {
                let owner = number[self.owners[from] as usize];
                if owner != NOWHERE {
                    docs.push(self.docs[from]);
                    owners.push(owner);
                    if let Some(score) = self.scores.get(from) {
                        scores.push(*score);
                    }
                    if let Some(weight) = self.weights.get(from) {
                        weights.push(*weight);
                    }
                }
                from += 1;
            }
            if docs.is_empty() {
                break;
            }
            let block = Block {
                docs: &docs,
                owners: Owners::Each(&owners),
                buckets,
                scores: (!self.scores.is_empty()).then_some(&scores[..]),
                weights: (!self.weights.is_empty()).then_some(&weights[..]),
            };
            list.iter_mut().try_for_each(|collector| collector.collect(&block))?;
        }
        Ok(())
    }
}

/// The numbers of the buckets inside of these, where each has `width` of them
/// one after the other. What is inside of [`NOWHERE`] is nowhere as well.
pub(crate) fn inside_of(owners: &[u32], width: usize) -> Vec<u32> {
    let number = |owner: u32, place: usize| {
        u32::try_from(u64::from(owner) * width as u64 + place as u64).unwrap_or(NOWHERE)
    };
    owners.iter().flat_map(|&owner| (0..width).map(move |place| number(owner, place))).collect()
}

/// The error for an answer with more buckets than anyone may ask for.
pub(crate) fn check_buckets(count: usize) -> Result<()> {
    check_buckets_of(count, MAX_BUCKETS)
}

pub(crate) fn check_buckets_of(count: usize, most: usize) -> Result<()> {
    if count <= most {
        return Ok(());
    }
    let reason = format!(
        "Trying to create too many buckets. Must be less than or equal to: [{most}] but was [{count}]. This limit \
         can be set by changing the [search.max_buckets] cluster level setting."
    );
    Err(Problem::bad("too_many_buckets_exception", reason).with("max_buckets", most).into())
}
