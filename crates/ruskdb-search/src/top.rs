//! The best documents of a split, by any keys and one per group if asked.
//!
//! Within a segment every value is turned into a number that is larger the
//! better the document ranks: columns of text rank by their ordinals. Only
//! the best of each segment are turned back into values, to be compared
//! with those of other segments.
//!
//! Two orders have ways of their own: one numeric key reads as few segments
//! as possible, and the order in which documents are held stops as soon as
//! there are enough.

use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeSet, BinaryHeap, HashMap};
use std::net::Ipv6Addr;

use parking_lot::Mutex;
use rayon::prelude::*;
use ruskdb_common::{Error, Problem, Result};
use ruskdb_split::Scalar;
use tantivy::columnar::{Cardinality, Column, DynamicColumn, HasAssociatedColumnType};
use tantivy::query::{EnableScoring, Query, Weight};
use tantivy::{DateTime, DocAddress, DocId, DocSet, SegmentReader, TERMINATED};

use crate::geo::{Distances, Nearest};
use crate::leaf::{SplitStats, err, for_all};
use crate::nested::sort::Counted;
use crate::query::flat_score;
use crate::ranking::{Absent, By, Held, Key, Ranking, SortValue};
use crate::request::Mode;
use crate::scripts::{OneOfThem, Reader, Run};
use crate::software_version::SoftwareVersion;
use crate::texts::Texts;
use crate::turn;

/// A document that may make it onto the page.
#[derive(Debug, Clone)]
pub(crate) struct Candidate {
    /// One for each key; none if ranked by score alone.
    pub keys: Vec<SortValue>,
    pub score: Option<f32>,
    pub doc: DocAddress,
    /// The value it shares with the rest of its group.
    pub group: Option<SortValue>,
    /// For each rescoring there was, whether it got as far as this one.
    pub rescored: Vec<bool>,
}

/// What to look for.
pub(crate) struct Wanted<'a> {
    pub ranking: &'a Ranking,
    /// Return one document for each value of this.
    pub collapse: Option<&'a Key>,
    pub k: usize,
    /// How many documents the index has before those of this split.
    pub base: u64,
}

pub(crate) struct Top {
    pub hits: Vec<Candidate>,
    /// How many documents matched, if that came to light.
    pub matched: Option<u64>,
    /// The best score of any match, if the ranking tracks scores.
    pub max_score: Option<f32>,
}

/// With `count`, the number of matches is always found out.
pub(crate) fn top(
    split: &SplitStats,
    query: &dyn Query,
    wanted: &Wanted<'_>,
    pool: &rayon::ThreadPool,
    count: bool,
) -> Result<Top> {
    if wanted.collapse.is_none() && !wanted.ranking.scores() {
        if let Some((key, held)) = one_number(wanted.ranking) {
            return by_number(split, query, wanted.k, key, held, pool, count);
        }
        if let [Key { by: By::Place(before), descending: false, .. }] = wanted.ranking.keys.as_slice()
            && !count
        {
            return in_place(split, query, wanted, *before);
        }
    }
    match wanted.ranking.keys.iter().any(Key::is_worded) {
        true => by_any::<AnyRank>(split, query, wanted, pool, count),
        false => by_any::<i128>(split, query, wanted, pool, count),
    }
}

fn weight(split: &SplitStats, query: &dyn Query, scored: bool) -> Result<Box<dyn Weight>> {
    let searcher = split.searcher();
    query
        .weight(match scored {
            true => EnableScoring::enabled_from_statistics_provider(split, searcher),
            false => EnableScoring::disabled_from_searcher(searcher),
        })
        .map_err(err)
}

/// Orders the best hits of several parts of an index together and keeps `k`
/// of them. Ties go by where the documents are.
pub(crate) fn merge<T>(
    ranking: &Ranking,
    mut hits: Vec<T>,
    k: usize,
    of: impl Fn(&T) -> &Candidate,
    place: impl Fn(&T) -> (usize, usize, DocAddress),
) -> Vec<T> {
    hits.sort_by(|a, b| {
        let (one, two) = (of(a), of(b));
        let (one, two) =
            ((&one.keys[..], one.score.unwrap_or(0.0)), (&two.keys[..], two.score.unwrap_or(0.0)));
        ranking.compare(one, two).then_with(|| place(a).cmp(&place(b)))
    });
    let mut seen = std::collections::HashSet::new();
    if hits.iter().any(|hit| of(hit).group.is_some()) {
        hits.retain(|hit| match &of(hit).group {
            Some(group) => seen.insert(format!("{group:?}")),
            None => true,
        });
    }
    hits.truncate(k);
    hits
}

// ---------------------------------------------------------------------------
// Numbers that keep the order of what they stand for.

/// Maps a float to an integer with the same ordering (and back).
fn f64_key(value: f64) -> i64 {
    let bits = value.to_bits() as i64;
    bits ^ (((bits >> 63) as u64) >> 1) as i64
}

fn key_f64(key: i64) -> f64 {
    f64::from_bits((key ^ (((key >> 63) as u64) >> 1) as i64) as u64)
}

/// Maps an unsigned number to a signed one with the same ordering (and back).
fn u64_key(value: u64) -> i64 {
    (value ^ (1 << 63)) as i64
}

fn key_u64(key: i64) -> u64 {
    key as u64 ^ (1 << 63)
}

/// Addresses take up every number there is, and a missing one needs its own
/// at one end: the lowest if `above` it are addresses. The greatest address,
/// which nobody has, counts as the one before it.
fn ip_key(ip: Ipv6Addr, above: bool) -> i128 {
    ((u128::from(ip) ^ (1 << 127)) as i128).min(i128::MAX - 1) + i128::from(above)
}

fn key_ip(key: i128, above: bool) -> Ipv6Addr {
    Ipv6Addr::from((key - i128::from(above)) as u128 ^ (1 << 127))
}

/// Milliseconds of what counts nanoseconds.
fn millis(date: DateTime) -> i64 {
    date.into_timestamp_nanos().div_euclid(1_000_000)
}

/// Whether some document may have several values.
fn is_multi<T: PartialOrd + Copy + std::fmt::Debug + Send + Sync + 'static>(column: &Column<T>) -> bool {
    column.get_cardinality() == Cardinality::Multivalued
}

/// Empty if no document of the segment has a value, or none could when it
/// was written.
fn column<T>(segment: &SegmentReader, name: &str) -> Result<Column<T>>
where
    T: PartialOrd + Default + HasAssociatedColumnType,
    DynamicColumn: Into<Option<Column<T>>>,
{
    let column = segment.fast_fields().column_opt(name).map_err(err)?;
    Ok(column.unwrap_or_else(|| Column::build_empty_column(segment.max_doc())))
}

// ---------------------------------------------------------------------------
// One numeric key.

/// The key, if there is only one and it is as simple as they come.
fn one_number(ranking: &Ranking) -> Option<(&Key, Held)> {
    let [key] = ranking.keys.as_slice() else { return None };
    let native = match &key.by {
        By::Column(native) => *native,
        By::Distance(asked) if asked.computed.is_none() => key.held,
        _ => return None,
    };
    let simple = native.is_number()
        && native.as_read() == key.held
        && ranking.after.is_none()
        && key.within.is_none()
        && key.absent == Absent::Last
        && matches!(key.mode, None | Some(Mode::Min | Mode::Max));
    simple.then_some((key, native))
}

/// A sort column whose values are exposed as order-preserving integers.
enum KeyColumn {
    Long(Column<i64>),
    Unsigned(Column<u64>),
    Boolean(Column<bool>),
    Date(Column<DateTime>),
    OldMillis(Column<DateTime>),
    Double(Column<f64>),
    /// `None` if no document has a point.
    Distance(Option<Distances>),
}

impl KeyColumn {
    fn open(segment: &SegmentReader, key: &Key, held: Held) -> Result<Self> {
        let name = &key.field;
        if let By::Distance(asked) = &key.by {
            return Ok(KeyColumn::Distance(
                Distances::open(segment, name, asked, one_of(key.mode, key.descending)).map_err(err)?,
            ));
        }
        Ok(match held {
            Held::Unsigned => KeyColumn::Unsigned(column(segment, name)?),
            Held::Boolean => KeyColumn::Boolean(column(segment, name)?),
            Held::Millis | Held::Nanos => KeyColumn::Date(column(segment, name)?),
            Held::OldMillis => KeyColumn::OldMillis(column(segment, name)?),
            Held::Double | Held::Float => KeyColumn::Double(column(segment, name)?),
            _ => KeyColumn::Long(column(segment, name)?),
        })
    }

    /// Smallest and largest key in the segment.
    fn bounds(&self) -> (i64, i64) {
        match self {
            KeyColumn::Long(c) => (c.min_value(), c.max_value()),
            KeyColumn::Unsigned(c) => (u64_key(c.min_value()), u64_key(c.max_value())),
            KeyColumn::Boolean(c) => (c.min_value().into(), c.max_value().into()),
            KeyColumn::OldMillis(c) => (millis(c.min_value()), millis(c.max_value())),
            KeyColumn::Date(c) => {
                (c.min_value().into_timestamp_nanos(), c.max_value().into_timestamp_nanos())
            }
            KeyColumn::Double(c) => (f64_key(c.min_value()), f64_key(c.max_value())),
            KeyColumn::Distance(_) => (f64_key(0.0), f64_key(f64::INFINITY)),
        }
    }

    fn is_multi(&self) -> bool {
        match self {
            KeyColumn::Long(c) => is_multi(c),
            KeyColumn::Unsigned(c) => is_multi(c),
            KeyColumn::Boolean(c) => is_multi(c),
            KeyColumn::Date(c) | KeyColumn::OldMillis(c) => is_multi(c),
            KeyColumn::Double(c) => is_multi(c),
            // It makes one distance of several itself.
            KeyColumn::Distance(_) => false,
        }
    }

    fn key(&self, doc: DocId) -> Option<i64> {
        match self {
            KeyColumn::Long(c) => c.first(doc),
            KeyColumn::Unsigned(c) => c.first(doc).map(u64_key),
            KeyColumn::Boolean(c) => c.first(doc).map(i64::from),
            KeyColumn::OldMillis(c) => c.first(doc).map(millis),
            KeyColumn::Date(c) => c.first(doc).map(DateTime::into_timestamp_nanos),
            KeyColumn::Double(c) => c.first(doc).map(f64_key),
            KeyColumn::Distance(distances) => distances.as_ref()?.of(doc).map(f64_key),
        }
    }

    /// The largest or the smallest of several.
    fn extreme(&self, doc: DocId, largest: bool) -> Option<i64> {
        let pick = |keys: &mut dyn Iterator<Item = i64>| if largest { keys.max() } else { keys.min() };
        match self {
            KeyColumn::Long(c) => pick(&mut c.values_for_doc(doc)),
            KeyColumn::Unsigned(c) => pick(&mut c.values_for_doc(doc).map(u64_key)),
            KeyColumn::Boolean(c) => pick(&mut c.values_for_doc(doc).map(i64::from)),
            KeyColumn::OldMillis(c) => pick(&mut c.values_for_doc(doc).map(millis)),
            KeyColumn::Date(c) => pick(&mut c.values_for_doc(doc).map(DateTime::into_timestamp_nanos)),
            KeyColumn::Double(c) => pick(&mut c.values_for_doc(doc).map(f64_key)),
            KeyColumn::Distance(_) => self.key(doc),
        }
    }
}

/// Which of several values counts if that is not said.
fn one_of(mode: Option<Mode>, descending: bool) -> Mode {
    mode.unwrap_or(if descending { Mode::Max } else { Mode::Min })
}

/// The best hits of a segment so far, the worst of them first, and of those
/// equally good the last one.
type Kept = BinaryHeap<Reverse<(i64, Reverse<DocId>)>>;

/// What one segment contributes to a sorted top-k.
struct SegmentTop {
    /// `(rank, doc)`, where a larger rank is a better hit.
    valued: Vec<(i64, DocId)>,
    /// Matching documents without a value, in doc order, at most k.
    missing: Vec<DocId>,
    /// Every matching document in the segment, whether kept or not.
    matched: u64,
}

struct Scan<'a> {
    weight: &'a dyn Weight,
    descending: bool,
    /// Which of several values counts.
    largest: bool,
    k: usize,
    threshold: Option<i64>,
    want_missing: bool,
}

impl Scan<'_> {
    fn segment(&self, segment: &SegmentReader, column: &KeyColumn) -> Result<SegmentTop> {
        match column {
            KeyColumn::Distance(Some(distances)) if !self.descending => {
                let mut nearest = Nearest::default();
                self.keys(segment, |doc, best| {
                    let worst = best.peek().filter(|_| best.len() >= self.k).map(|Reverse((rank, _))| *rank);
                    let worst = worst.max(self.threshold).map(|rank| key_f64(!rank));
                    nearest.of(distances, doc, worst).map(f64_key)
                })
            }
            column if column.is_multi() => self.keys(segment, |doc, _| column.extreme(doc, self.largest)),
            column => self.keys(segment, |doc, _| column.key(doc)),
        }
    }

    /// `key_of` may take a document for worse than it is once it is not
    /// among the best.
    fn keys(
        &self,
        segment: &SegmentReader,
        mut key_of: impl FnMut(DocId, &Kept) -> Option<i64>,
    ) -> Result<SegmentTop> {
        let Scan { k, descending, threshold, want_missing, .. } = *self;
        let mut heap: Kept = BinaryHeap::with_capacity(k.min(segment.max_doc() as usize) + 1);
        let mut missing = Vec::new();
        let mut matched = 0u64;
        let alive = segment.alive_bitset();
        self.weight
            .for_each_no_score(segment, &mut |docs: &[DocId]| {
                for &doc in docs {
                    if alive.is_some_and(|alive| alive.is_deleted(doc)) {
                        continue;
                    }
                    matched += 1;
                    let Some(key) = key_of(doc, &heap) else {
                        if want_missing && missing.len() < k {
                            missing.push(doc);
                        }
                        continue;
                    };
                    let rank = if descending { key } else { !key };
                    if threshold.is_some_and(|t| rank < t) {
                        continue;
                    }
                    if heap.len() < k {
                        heap.push(Reverse((rank, Reverse(doc))));
                    } else if heap.peek().is_some_and(|Reverse((worst, _))| rank > *worst) {
                        // Docs arrive in increasing order, so on equal rank the
                        // one already held is the earlier doc and stays.
                        heap.pop();
                        heap.push(Reverse((rank, Reverse(doc))));
                    }
                }
            })
            .map_err(err)?;
        let valued = heap.into_iter().map(|Reverse((rank, Reverse(doc)))| (rank, doc)).collect();
        Ok(SegmentTop { valued, missing, matched })
    }
}

/// Top `k` matching documents ordered by a numeric or date field.
///
/// Segments are visited best-first in waves. Once k hits are held, a segment
/// whose best possible value is worse than the k-th is never opened. On
/// data that arrives in time order this turns "newest N" from a scan of
/// everything into a scan of the newest segment.
fn by_number(
    split: &SplitStats,
    query: &dyn Query,
    k: usize,
    key: &Key,
    held: Held,
    pool: &rayon::ThreadPool,
    count: bool,
) -> Result<Top> {
    let searcher = split.searcher();
    let descending = key.descending;
    let weight = weight(split, query, false)?;
    let rank_of = |key: i64| if descending { key } else { !key };
    let largest = match key.mode {
        Some(mode) => mode == Mode::Max,
        None => descending,
    };

    let mut segments = Vec::with_capacity(searcher.segment_readers().len());
    for (ord, segment) in searcher.segment_readers().iter().enumerate() {
        let column = KeyColumn::open(segment, key, held)?;
        let (min, max) = column.bounds();
        let best = rank_of(if descending { max } else { min });
        segments.push((best, ord as u32, segment, column));
    }
    segments.sort_by_key(|(best, ord, ..)| (Reverse(*best), *ord));

    let mut top: Vec<(i64, u32, DocId)> = Vec::new();
    let mut missing: Vec<(u32, DocId)> = Vec::new();
    let mut matched = 0u64;
    // Segments never scanned, which still have to be counted.
    let mut skipped: Vec<&SegmentReader> = Vec::new();
    let wave = pool.current_num_threads().max(1);
    let mut done = false;
    for chunk in segments.chunks(wave) {
        let threshold = (top.len() >= k).then(|| top[k - 1].0);
        // Strictly worse only: an equal value could still win its tie-break.
        let (candidates, passed): (Vec<_>, Vec<_>) =
            chunk.iter().partition(|(best, ..)| !done && threshold.is_none_or(|t| *best >= t));
        skipped.extend(passed.into_iter().map(|(_, _, segment, _)| *segment));
        if candidates.is_empty() {
            // Segments are sorted best-first, so none after this qualifies.
            done = true;
            continue;
        }
        let scan = Scan { weight: &*weight, descending, largest, k, threshold, want_missing: top.len() < k };
        let scanned = for_all(pool, &candidates, |(_, ord, segment, column)| {
            scan.segment(segment, column).map(|found| (*ord, found))
        })?;
        for (ord, found) in scanned {
            matched += found.matched;
            top.extend(found.valued.into_iter().map(|(rank, doc)| (rank, ord, doc)));
            missing.extend(found.missing.into_iter().map(|doc| (ord, doc)));
        }
        top.sort_by_key(|&(rank, ord, doc)| (Reverse(rank), ord, doc));
        top.truncate(k);
    }
    let matched = count_skipped(matched, &*weight, &skipped, pool, count)?;

    let value = |rank: i64| {
        let key = if descending { rank } else { !rank };
        match held {
            Held::Unsigned => SortValue::Unsigned(key_u64(key)),
            Held::Double | Held::Float => SortValue::Double(key_f64(key)),
            _ => SortValue::Long(key),
        }
    };
    let hit = |key: SortValue, ord: u32, doc: DocId| Candidate {
        keys: vec![key],
        score: None,
        doc: DocAddress::new(ord, doc),
        group: None,
        rescored: Vec::new(),
    };
    let mut hits: Vec<Candidate> =
        top.into_iter().map(|(rank, ord, doc)| hit(value(rank), ord, doc)).collect();
    if hits.len() < k {
        missing.sort();
        let room = k - hits.len();
        let absent = key.absent_value();
        hits.extend(missing.into_iter().take(room).map(|(ord, doc)| hit(absent.clone(), ord, doc)));
    }
    Ok(Top { hits, matched, max_score: None })
}

/// The matches in the segments that were scanned are known; the rest are
/// counted without reading their values, if somebody wants to know.
fn count_skipped(
    matched: u64,
    weight: &dyn Weight,
    skipped: &[&SegmentReader],
    pool: &rayon::ThreadPool,
    count: bool,
) -> Result<Option<u64>> {
    if skipped.is_empty() {
        return Ok(Some(matched));
    }
    if !count {
        return Ok(None);
    }
    let counts = for_all(pool, skipped, |segment| Ok(u64::from(weight.count(segment).map_err(err)?)))?;
    Ok(Some(matched + counts.into_iter().sum::<u64>()))
}

// ---------------------------------------------------------------------------
// The order in which documents are held.

/// Takes the first `k` matches, from where the last page ended.
fn in_place(split: &SplitStats, query: &dyn Query, wanted: &Wanted<'_>, before: u64) -> Result<Top> {
    let weight = weight(split, query, false)?;
    let after = match wanted.ranking.after.as_deref() {
        Some([SortValue::Long(after)]) => Some(*after),
        _ => None,
    };
    let mut hits = Vec::new();
    let mut base = (before + wanted.base) as i64;
    for (ord, segment) in split.searcher().segment_readers().iter().enumerate() {
        let first = base;
        base += i64::from(segment.max_doc());
        // The first document of the segment that comes after.
        let start = after.map_or(0, |after| after.saturating_add(1).saturating_sub(first).max(0));
        if start >= i64::from(segment.max_doc()) {
            continue;
        }
        let mut scorer = weight.scorer(segment, 1.0).map_err(err)?;
        let mut doc = scorer.doc();
        if doc < start as DocId {
            doc = scorer.seek(start as DocId);
        }
        while doc != TERMINATED {
            if segment.alive_bitset().is_none_or(|alive| alive.is_alive(doc)) {
                hits.push(Candidate {
                    keys: vec![SortValue::Long(first + i64::from(doc))],
                    score: None,
                    doc: DocAddress::new(ord as u32, doc),
                    group: None,
                    rescored: Vec::new(),
                });
                if hits.len() >= wanted.k {
                    return Ok(Top { hits, matched: None, max_score: None });
                }
            }
            doc = scorer.advance();
        }
    }
    Ok(Top { hits, matched: None, max_score: None })
}

// ---------------------------------------------------------------------------
// Any keys.

/// Reads one key of the documents of a segment.
pub(crate) struct Lane {
    key: Key,
    source: Source,
    /// The rank of documents without a value.
    absent: i128,
    /// The nested objects that have the values. `source` is about these.
    objects: Option<Counted>,
}

enum Source {
    Score,
    /// The place of the segment's first document.
    Place(u64),
    /// The same for every document.
    Same(SortValue),
    Long(Column<i64>),
    Unsigned(Column<u64>),
    Boolean(Column<bool>),
    Date(Column<DateTime>),
    Double(Column<f64>),
    Ip(Column<Ipv6Addr>),
    Text(Texts),
    /// Of which only some of the values in the column count.
    SomeText(Texts),
    /// Used by one thread at a time, though not always by the same.
    Script(Box<Mutex<Run>>),
    Computed(Box<Mutex<Reader>>),
    Distance(Distances),
    Numbered(OneOfThem),
}

/// How far apart the ranks of two words of a segment that follow each other
/// are. What is in between is for words that it does not have.
const ORD_STEP: i128 = 4;

impl Lane {
    /// `place` is how many documents the index has before the segment.
    pub(crate) fn open(split: &SplitStats, segment: &SegmentReader, key: &Key, place: u64) -> Result<Self> {
        let name = key.field.as_str();
        let within = key.within.as_ref().filter(|_| key.by != By::Nothing);
        let (objects, inner) = match within.map(|within| within.open(split, segment)).transpose()? {
            Some(Some((objects, inner))) => (Some(objects), Some(inner)),
            Some(None) => (None, None),
            None => (None, Some(segment.clone())),
        };
        let nowhere = inner.is_none();
        let segment = inner.as_ref().unwrap_or(segment);
        let source = match &key.by {
            _ if nowhere => Source::Same(key.absent_value()),
            By::Score => Source::Score,
            By::Place(before) => Source::Place(before + place),
            By::Index(name) => Source::Same(SortValue::Text(name.clone())),
            By::Nothing => Source::Same(key.absent_value()),
            By::Script(script) => Source::Script(Box::new(Mutex::new(script.on(segment)))),
            By::Computed(field, _) => Source::Computed(Box::new(Mutex::new(field.on(segment)))),
            By::Numbered(numbers) => Source::Numbered(numbers.on(segment)?),
            By::Distance(asked) => {
                let mode = one_of(key.mode, key.descending);
                match Distances::open(segment, name, asked, mode).map_err(err)? {
                    Some(distances) => Source::Distance(distances),
                    None => Source::Same(key.absent_value()),
                }
            }
            By::Column(native) => match native {
                Held::Int | Held::Long => Source::Long(column(segment, name)?),
                Held::Unsigned => Source::Unsigned(column(segment, name)?),
                Held::Boolean => Source::Boolean(column(segment, name)?),
                Held::Millis | Held::OldMillis | Held::Nanos => Source::Date(column(segment, name)?),
                Held::Double | Held::Float => Source::Double(column(segment, name)?),
                Held::Ip => match segment.fast_fields().column_opt(name).map_err(err)? {
                    Some(column) => Source::Ip(column),
                    None => Source::Same(key.absent_value()),
                },
                Held::Bytes | Held::Span | Held::Point | Held::Version => {
                    return Err(Error::internal("no order to sort these by"));
                }
                Held::Text => match Texts::open(segment, name)? {
                    Some(texts) => Source::Text(texts),
                    None => Source::Same(key.absent_value()),
                },
            },
            By::Key(name) => match Texts::open(segment, name)? {
                Some(texts) => Source::SomeText(texts),
                None => Source::Same(key.absent_value()),
            },
        };
        let mut lane = Self { key: key.clone(), source, absent: 0, objects };
        if !key.is_worded() {
            lane.absent = lane.rank_of(&key.absent_value())?;
        }
        Ok(lane)
    }

    /// Larger for documents that come first.
    fn direct(&self, ascending: i128) -> i128 {
        if self.key.descending { ascending } else { !ascending }
    }

    /// Whether a missing value is below all others, and not above them.
    fn missing_is_lowest(&self) -> bool {
        (self.key.absent == Absent::First) != self.key.descending
    }

    /// The rank a document with this value has.
    fn rank_of(&self, value: &SortValue) -> Result<i128> {
        if let Source::Same(own) = &self.source {
            // All of them have rank zero.
            return Ok(match self.key.compare(value, own) {
                Ordering::Less => 1,
                Ordering::Equal => 0,
                Ordering::Greater => -1,
            });
        }
        let ascending = match value {
            SortValue::Missing if self.key.absent == Absent::First => return Ok(i128::MAX),
            SortValue::Missing => return Ok(i128::MIN),
            SortValue::Score(score) => f64_key(f64::from(*score)).into(),
            SortValue::Long(n) => i128::from(*n),
            SortValue::Unsigned(n) => i128::from(*n),
            SortValue::Double(n) => f64_key(*n).into(),
            SortValue::Ip(ip) => ip_key(*ip, self.missing_is_lowest()),
            SortValue::Version(_) => return Err(Error::internal("versions compared with numbers")),
            SortValue::Text(text) => match &self.source {
                // Between two codes, if the segment does not have it. So is
                // the word that stands in for a missing value, which may be
                // between the same two, before this one or after it.
                Source::Text(texts) | Source::SomeText(texts) => {
                    let side = match &self.key.absent {
                        Absent::As(SortValue::Text(absent)) => text.cmp(absent) as i128,
                        _ => 0,
                    };
                    match texts.find(text)? {
                        (code, true) => ORD_STEP * i128::from(code),
                        (code, false) => ORD_STEP * i128::from(code) - 2 + side,
                    }
                }
                _ => return Err(Error::internal("text compared with numbers")),
            },
        };
        Ok(self.direct(ascending))
    }

    /// The same as [`value_of`](Self::value_of) for many at once, which for
    /// words is much less work.
    pub(crate) fn values_of(&self, ranks: &[i128]) -> Result<Vec<SortValue>> {
        let (Source::Text(texts) | Source::SomeText(texts)) = &self.source else {
            return ranks.iter().map(|rank| self.value_of(*rank)).collect();
        };
        let ord_of = |rank: i128| match rank {
            i128::MIN | i128::MAX => None,
            rank => Some(self.direct(rank))
                .filter(|ascending| ascending % ORD_STEP == 0)
                .map(|ascending| (ascending / ORD_STEP) as u64),
        };
        let mut ords: Vec<u64> = ranks.iter().filter_map(|rank| ord_of(*rank)).collect();
        ords.sort_unstable();
        ords.dedup();
        let mut words = Vec::with_capacity(ords.len());
        texts.read(&ords, |word| words.push(String::from_utf8_lossy(word).into_owned()))?;
        let value = |rank: &i128| match ord_of(*rank).map(|ord| ords.binary_search(&ord)) {
            Some(Ok(at)) if at < words.len() => Ok(SortValue::Text(words[at].clone())),
            _ => self.value_of(*rank),
        };
        ranks.iter().map(value).collect()
    }

    fn value_of(&self, rank: i128) -> Result<SortValue> {
        if let Source::Same(own) = &self.source {
            return Ok(own.clone());
        }
        let ascending = self.direct(rank);
        Ok(match (&self.source, self.key.held) {
            (Source::Score, _) => SortValue::Score(key_f64(ascending as i64) as f32),
            (Source::Text(_) | Source::SomeText(_), _) if matches!(rank, i128::MIN | i128::MAX) => {
                SortValue::Missing
            }
            (_, Held::Ip) if rank == self.absent && self.key.absent_value() == SortValue::Missing => {
                SortValue::Missing
            }
            (_, Held::Ip) => SortValue::Ip(key_ip(ascending, self.missing_is_lowest())),
            // What stands in for a missing value need not be in the segment.
            (Source::Text(_) | Source::SomeText(_), _) if ascending % ORD_STEP != 0 => {
                self.key.absent_value()
            }
            (Source::Text(texts) | Source::SomeText(texts), _) => {
                SortValue::Text(texts.text((ascending / ORD_STEP) as u64)?)
            }
            (_, Held::Unsigned) => SortValue::Unsigned(ascending as u64),
            (_, Held::Double | Held::Float) => SortValue::Double(key_f64(ascending as i64)),
            _ => SortValue::Long(ascending as i64),
        })
    }

    /// Greater for documents that come first.
    #[inline]
    pub(crate) fn rank(&self, doc: DocId, score: f32) -> i128 {
        match self.ascending(doc, score) {
            Some(ascending) => self.direct(ascending),
            None => self.absent,
        }
    }

    #[inline]
    fn ascending(&self, doc: DocId, score: f32) -> Option<i128> {
        match &self.objects {
            None => self.own(doc, score),
            Some(objects) => self.of_objects(objects, doc, score),
        }
    }

    /// What the values of nested objects amount to.
    fn of_objects(&self, objects: &Counted, doc: DocId, score: f32) -> Option<i128> {
        if let Some(mode @ (Mode::Sum | Mode::Avg)) = self.key.mode {
            let mut values = Vec::new();
            objects.each(doc, |object| {
                let before = values.len();
                self.all(object, score, &mut values);
                values.len() > before
            });
            return combined(mode, values, self.key.held);
        }
        self.one_of_objects(objects, doc, |object| self.own(object, score))
    }

    /// The greatest or the least that any of the objects has.
    fn one_of_objects<T: Ord>(
        &self,
        objects: &Counted,
        doc: DocId,
        own: impl Fn(DocId) -> Option<T>,
    ) -> Option<T> {
        let greatest = self.wants_greatest();
        let mut best = None;
        objects.each(doc, |object| {
            let Some(value) = own(object) else { return false };
            best = Some(match best.take() {
                Some(best) if greatest => value.max(best),
                Some(best) => value.min(best),
                None => value,
            });
            true
        });
        best
    }

    /// Which of several values counts, if one does.
    fn wants_greatest(&self) -> bool {
        self.key.mode.map_or(self.key.descending, |mode| mode == Mode::Max)
    }

    /// Adds each value on its own.
    fn all(&self, doc: DocId, score: f32, values: &mut Vec<i128>) {
        match &self.source {
            Source::Long(column) => values.extend(column.values_for_doc(doc).map(|n| self.whole(n))),
            Source::Unsigned(column) => values.extend(column.values_for_doc(doc).map(|n| self.unsigned(n))),
            Source::Boolean(column) => {
                values.extend(column.values_for_doc(doc).map(|n| self.whole(n.into())));
            }
            Source::Date(column) => values.extend(column.values_for_doc(doc).map(|date| self.date(date))),
            Source::Double(column) => values.extend(column.values_for_doc(doc).map(|n| self.double(n))),
            Source::Distance(distances) => {
                distances.each(doc, |distance| values.push(f64_key(distance).into()));
            }
            _ => values.extend(self.own(doc, score)),
        }
    }

    #[inline]
    fn own(&self, doc: DocId, score: f32) -> Option<i128> {
        match &self.source {
            Source::Score => Some(f64_key(f64::from(score)).into()),
            Source::Place(first) => Some(i128::from(first + u64::from(doc))),
            // Zero, whichever way it is turned.
            Source::Same(_) => Some(self.direct(0)),
            Source::Long(column) => self.pick(column, doc, |n| self.whole(n)),
            Source::Unsigned(column) => self.pick(column, doc, |n| self.unsigned(n)),
            Source::Boolean(column) => self.pick(column, doc, |n| self.whole(n.into())),
            Source::Date(column) => self.pick(column, doc, |date| self.date(date)),
            Source::Double(column) => self.pick(column, doc, |n| self.double(n)),
            Source::Ip(column) => {
                let above = self.missing_is_lowest();
                self.pick(column, doc, |ip| ip_key(ip, above))
            }
            Source::Text(texts) => self.pick(texts.ords(), doc, |ord| ORD_STEP * i128::from(ord)),
            Source::SomeText(texts) => {
                let codes = texts.codes(doc).map(|code| ORD_STEP * i128::from(code));
                if self.wants_greatest() { codes.max() } else { codes.min() }
            }
            Source::Script(run) => {
                let number = run.lock().on(doc, |env| {
                    env.set_score(score.into());
                    env.run_double()
                });
                number.map(|number| f64_key(number).into())
            }
            Source::Computed(reader) => {
                let values = reader.lock().values(doc)?;
                self.chosen(values.iter().filter_map(|value| self.held_as(value)))
            }
            Source::Distance(distances) => distances.of(doc).map(|distance| f64_key(distance).into()),
            Source::Numbered(numbers) => Some(self.whole(numbers.get(doc) as i64)),
        }
    }

    /// The word a script makes of a document, or of the nested objects in it.
    fn word(&self, doc: DocId, score: f32) -> SortValue {
        let word = match &self.objects {
            None => self.own_word(doc, score),
            Some(objects) => self.one_of_objects(objects, doc, |object| self.own_word(object, score)),
        };
        word.map_or_else(|| self.key.absent_value(), SortValue::from)
    }

    fn own_word(&self, doc: DocId, score: f32) -> Option<Word> {
        let run = match &self.source {
            Source::Script(run) => run,
            Source::Computed(reader) => {
                let mut values = reader.lock().values(doc)?.into_iter();
                return match if self.wants_greatest() { values.next_back() } else { values.next() } {
                    Some(Scalar::Text(text)) => Some(Word::Text(text)),
                    _ => None,
                };
            }
            _ => return None,
        };
        let word = run.lock().on(doc, |env| {
            env.set_score(score.into());
            env.run_text()
        });
        word.flatten().map(|text| match self.key.held {
            Held::Version => Word::Version(SoftwareVersion::new(text)),
            _ => Word::Text(text),
        })
    }

    /// To be called by the thread that has read ranks, once it is done.
    pub(crate) fn rest(&self) {
        match &self.source {
            Source::Script(run) => run.lock().rest(),
            Source::Computed(reader) => reader.lock().rest(),
            Source::Distance(distances) => distances.rest(),
            _ => {}
        }
    }

    fn whole(&self, n: i64) -> i128 {
        match self.key.held {
            Held::Double | Held::Float => f64_key(n as f64).into(),
            _ => n.into(),
        }
    }

    fn unsigned(&self, n: u64) -> i128 {
        match self.key.held {
            Held::Unsigned => n.into(),
            Held::Double | Held::Float => f64_key(n as f64).into(),
            _ => i64::try_from(n).unwrap_or(i64::MAX).into(),
        }
    }

    fn double(&self, n: f64) -> i128 {
        match self.key.held {
            Held::Double | Held::Float => f64_key(n).into(),
            _ => (n as i64).into(),
        }
    }

    fn date(&self, date: DateTime) -> i128 {
        let count = date.into_timestamp_nanos();
        let native = if let By::Column(native) = &self.key.by { *native } else { self.key.held };
        match (native, self.key.held) {
            (Held::Millis, Held::Nanos) => self.whole(count.saturating_mul(1_000_000)),
            (Held::Millis, _) | (_, Held::Nanos) | (Held::Nanos, Held::Long) => self.whole(count),
            _ => self.whole(millis(date)),
        }
    }

    /// The value that counts, of those a document has.
    fn pick<T>(&self, column: &Column<T>, doc: DocId, to: impl Fn(T) -> i128) -> Option<i128>
    where
        T: PartialOrd + Copy + std::fmt::Debug + Send + Sync + 'static,
    {
        match is_multi(column) {
            true => self.chosen(column.values_for_doc(doc).map(to)),
            false => column.first(doc).map(to),
        }
    }

    /// A value of a runtime field, to be compared as the key has it.
    fn held_as(&self, value: &Scalar) -> Option<i128> {
        Some(match value {
            Scalar::Long(n) => self.whole(*n),
            Scalar::Boolean(flag) => self.whole((*flag).into()),
            Scalar::Date(nanos) => {
                let unit = if self.key.held == Held::Nanos { 1 } else { 1_000_000 };
                let count = nanos.div_euclid(unit).clamp(i64::MIN.into(), i64::MAX.into());
                self.whole(count as i64)
            }
            Scalar::Double(n) => match self.key.held {
                Held::Double | Held::Float => f64_key(*n).into(),
                _ => (*n as i64).into(),
            },
            Scalar::Ip(ip) => ip_key(*ip, self.missing_is_lowest()),
            _ => return None,
        })
    }

    fn chosen(&self, values: impl Iterator<Item = i128>) -> Option<i128> {
        match (self.key.mode, self.key.descending) {
            (Some(Mode::Min), _) | (None, false) => values.min(),
            (Some(Mode::Max), _) | (None, true) => values.max(),
            (Some(mode), _) => combined(mode, values.collect(), self.key.held),
        }
    }

    /// The best rank a document of the segment may have, and the worst.
    fn bounds(&self) -> (i128, i128) {
        const ANY: (i128, i128) = (i128::MAX, i128::MIN);
        if !matches!(self.key.mode, None | Some(Mode::Min | Mode::Max)) || self.objects.is_some() {
            return ANY;
        }
        let (cardinality, min, max) = match &self.source {
            Source::Long(c) => (c.get_cardinality(), self.whole(c.min_value()), self.whole(c.max_value())),
            Source::Date(c) => (c.get_cardinality(), self.date(c.min_value()), self.date(c.max_value())),
            Source::Double(c) if matches!(self.key.held, Held::Double | Held::Float) => {
                (c.get_cardinality(), f64_key(c.min_value()).into(), f64_key(c.max_value()).into())
            }
            Source::Place(first) => {
                // As far as is known here; documents after the last do no harm.
                let last = first + u64::from(DocId::MAX);
                (Cardinality::Full, i128::from(*first), i128::from(last))
            }
            _ => return ANY,
        };
        let (one, two) = (self.direct(min), self.direct(max));
        let (best, worst) = (one.max(two), one.min(two));
        match cardinality {
            Cardinality::Full => (best, worst),
            _ => (best.max(self.absent), worst.min(self.absent)),
        }
    }
}

/// Several values made one the way Elasticsearch does.
fn combined(mode: Mode, mut values: Vec<i128>, held: Held) -> Option<i128> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    let n = values.len();
    let middle = |to: &dyn Fn(i128) -> f64| match n % 2 {
        0 => (to(values[n / 2 - 1]) + to(values[n / 2])) / 2.0,
        _ => to(values[n / 2]),
    };
    if matches!(held, Held::Double | Held::Float) {
        let to = |key: i128| key_f64(key as i64);
        let sum: f64 = values.iter().map(|key| to(*key)).sum();
        let one = match mode {
            Mode::Sum => sum,
            Mode::Avg => sum / n as f64,
            _ => middle(&to),
        };
        return Some(f64_key(if held == Held::Float { f64::from(one as f32) } else { one }).into());
    }
    let sum: i128 = values.iter().sum();
    let (least, most) = match held {
        Held::Unsigned => (0, u64::MAX.into()),
        _ => (i64::MIN.into(), i64::MAX.into()),
    };
    let round = |n: f64| ((n + 0.5).floor() as i128).clamp(least, most);
    Some(match mode {
        Mode::Sum => sum.clamp(i64::MIN.into(), u64::MAX.into()),
        Mode::Avg if n > 1 => round(sum as f64 / n as f64),
        Mode::Avg => sum,
        _ if n % 2 == 1 => values[n / 2],
        _ => round(middle(&|key| key as f64)),
    })
}

/// What documents are compared by: the greatest is the best.
pub(crate) trait Rank: Ord + Clone + Send + Sync {
    fn read(lane: &Lane, doc: DocId, score: f32) -> Self;
    fn of(lane: &Lane, value: &SortValue) -> Result<Self>;
    fn value(&self, lane: &Lane) -> Result<SortValue>;
    fn values(lane: &Lane, ranks: &[Self]) -> Result<Vec<SortValue>> {
        ranks.iter().map(|rank| rank.value(lane)).collect()
    }
    /// The memory it takes besides its own size.
    fn weight(&self) -> usize {
        0
    }
    /// If it is one that means the same in every segment.
    fn number(&self) -> Option<i128>;
}

impl Rank for i128 {
    #[inline]
    fn read(lane: &Lane, doc: DocId, score: f32) -> Self {
        lane.rank(doc, score)
    }

    fn of(lane: &Lane, value: &SortValue) -> Result<Self> {
        lane.rank_of(value)
    }

    fn value(&self, lane: &Lane) -> Result<SortValue> {
        lane.value_of(*self)
    }

    fn values(lane: &Lane, ranks: &[Self]) -> Result<Vec<SortValue>> {
        lane.values_of(ranks)
    }

    fn number(&self) -> Option<i128> {
        Some(*self)
    }
}

/// For orders in which the words of a script have a part. For one key all
/// ranks are of the same kind.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum AnyRank {
    Number(i128),
    Up(Spot<Word>),
    Down(Spot<Reverse<Word>>),
}

/// Where a document without a word goes does not depend on the order.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Spot<T> {
    Last,
    With(T),
    First,
}

impl<T> Spot<T> {
    fn map<U>(self, to: impl FnOnce(T) -> U) -> Spot<U> {
        match self {
            Spot::Last => Spot::Last,
            Spot::With(word) => Spot::With(to(word)),
            Spot::First => Spot::First,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Word {
    Text(String),
    Version(SoftwareVersion),
}

impl From<Word> for SortValue {
    fn from(word: Word) -> Self {
        match word {
            Word::Text(text) => SortValue::Text(text),
            Word::Version(version) => SortValue::Version(version),
        }
    }
}

impl AnyRank {
    fn of_word(lane: &Lane, value: SortValue) -> Self {
        let word = match value {
            SortValue::Text(text) => Spot::With(Word::Text(text)),
            SortValue::Version(version) => Spot::With(Word::Version(version)),
            _ if lane.key.absent == Absent::First => Spot::First,
            _ => Spot::Last,
        };
        match lane.key.descending {
            true => AnyRank::Up(word),
            false => AnyRank::Down(word.map(Reverse)),
        }
    }
}

impl Rank for AnyRank {
    fn read(lane: &Lane, doc: DocId, score: f32) -> Self {
        match lane.key.is_worded() {
            true => Self::of_word(lane, lane.word(doc, score)),
            false => AnyRank::Number(lane.rank(doc, score)),
        }
    }

    fn of(lane: &Lane, value: &SortValue) -> Result<Self> {
        match lane.key.is_worded() {
            true => Ok(Self::of_word(lane, value.clone())),
            false => lane.rank_of(value).map(AnyRank::Number),
        }
    }

    fn value(&self, lane: &Lane) -> Result<SortValue> {
        let word = match self {
            AnyRank::Number(rank) => return lane.value_of(*rank),
            AnyRank::Up(Spot::With(word)) | AnyRank::Down(Spot::With(Reverse(word))) => word,
            _ => return Ok(SortValue::Missing),
        };
        Ok(word.clone().into())
    }

    fn weight(&self) -> usize {
        match self {
            AnyRank::Up(Spot::With(word)) | AnyRank::Down(Spot::With(Reverse(word))) => match word {
                Word::Text(text) => text.len(),
                Word::Version(version) => version.text.len() * 2,
            },
            _ => 0,
        }
    }

    fn number(&self) -> Option<i128> {
        match self {
            AnyRank::Number(rank) => Some(*rank),
            _ => None,
        }
    }
}

/// A document with its ranks. The greatest is the best.
#[derive(Debug, Clone, PartialEq)]
struct Entry<R> {
    first: R,
    rest: Box<[R]>,
    doc: DocId,
    score: f32,
    /// The rank of the value it shares with its group, if it has one.
    group: Option<i128>,
}

impl<R: Rank> Eq for Entry<R> {}

impl<R: Rank> Ord for Entry<R> {
    fn cmp(&self, other: &Self) -> Ordering {
        let ranks = self.first.cmp(&other.first).then_with(|| self.rest.cmp(&other.rest));
        ranks.then_with(|| other.doc.cmp(&self.doc))
    }
}

impl<R: Rank> PartialOrd for Entry<R> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// The best entries so far.
enum Best<R> {
    Each(BinaryHeap<Reverse<Entry<R>>>),
    /// The best of each group, and the groups by their value.
    Groups(BTreeSet<Entry<R>>, HashMap<Option<i128>, Entry<R>>),
}

impl<R: Rank> Best<R> {
    fn add(&mut self, entry: Entry<R>, k: usize) {
        match self {
            Best::Each(heap) => {
                if heap.len() >= k {
                    if heap.peek().is_some_and(|Reverse(worst)| entry <= *worst) {
                        return;
                    }
                    heap.pop();
                }
                heap.push(Reverse(entry));
            }
            Best::Groups(sorted, groups) => {
                // A group that is not held had nothing better before, or
                // was pushed out by better ones: this is its best so far.
                match groups.get(&entry.group) {
                    Some(held) if entry <= *held => return,
                    Some(held) => {
                        sorted.remove(held);
                    }
                    None if sorted.len() >= k => match sorted.first().cloned() {
                        Some(worst) if entry > worst => {
                            sorted.remove(&worst);
                            groups.remove(&worst.group);
                        }
                        _ => return,
                    },
                    None => {}
                }
                sorted.insert(entry.clone());
                groups.insert(entry.group, entry);
            }
        }
    }

    /// The worst rank that still counts, once there are enough.
    fn floor(&self, k: usize) -> Option<&R> {
        match self {
            Best::Each(heap) if heap.len() >= k => heap.peek().map(|Reverse(worst)| &worst.first),
            Best::Groups(sorted, _) if sorted.len() >= k => sorted.first().map(|worst| &worst.first),
            _ => None,
        }
    }

    fn into_vec(self) -> Vec<Entry<R>> {
        match self {
            Best::Each(heap) => heap.into_iter().map(|Reverse(entry)| entry).collect(),
            Best::Groups(sorted, _) => sorted.into_iter().collect(),
        }
    }
}

struct Segment<'a, R> {
    ord: u32,
    reader: &'a SegmentReader,
    lanes: Vec<Lane>,
    group: Option<Lane>,
    after: Option<Vec<R>>,
    best: i128,
    /// What scripts are told if documents are not scored.
    unscored: f32,
}

/// What a segment had to offer.
struct Scanned {
    hits: Vec<Candidate>,
    matched: u64,
    max_score: f32,
}

impl<R: Rank> Segment<'_, R> {
    fn scan(&self, weight: &dyn Weight, scored: bool, k: usize, mut floor: Option<R>) -> Result<Scanned> {
        let mut best = match &self.group {
            Some(_) => Best::Groups(BTreeSet::new(), HashMap::new()),
            None => Best::Each(BinaryHeap::with_capacity(k.min(self.reader.max_doc() as usize) + 1)),
        };
        let alive = self.reader.alive_bitset();
        let (first, rest) = self.lanes.split_first().ok_or_else(|| Error::internal("nothing to rank by"))?;
        let mut matched = 0u64;
        let mut max_score = f32::NEG_INFINITY;
        let mut several = None;
        let mut visit = |doc: DocId, score: f32| {
            if alive.is_some_and(|alive| alive.is_deleted(doc)) {
                return;
            }
            matched += 1;
            max_score = max_score.max(score);
            let rank = R::read(first, doc, score);
            if floor.as_ref().is_some_and(|floor| rank < *floor) {
                return;
            }
            if self.after.as_ref().is_some_and(|after| rank > after[0]) {
                return;
            }
            let others: Box<[R]> = rest.iter().map(|lane| R::read(lane, doc, score)).collect();
            if self.after.as_ref().is_some_and(|after| (&rank, &others[..]) >= (&after[0], &after[1..])) {
                return;
            }
            let group = match &self.group {
                Some(group) => {
                    if group.has_several(doc) {
                        several.get_or_insert(doc);
                    }
                    group.ascending(doc, score)
                }
                None => None,
            };
            best.add(Entry { first: rank, rest: others, doc, score, group }, k);
            if let Some(worst) = best.floor(k).filter(|worst| floor.as_ref() < Some(worst)) {
                floor = Some(worst.clone());
            }
        };
        if scored {
            weight.for_each(self.reader, &mut visit).map_err(err)?;
        } else {
            weight
                .for_each_no_score(self.reader, &mut |docs| {
                    docs.iter().for_each(|doc| visit(*doc, self.unscored))
                })
                .map_err(err)?;
        }
        self.lanes.iter().for_each(Lane::rest);
        if let Some(doc) = several {
            let reason = format!("failed to extract doc:{doc}, the grouping field must be single valued");
            return Err(Problem::bad("illegal_state_exception", reason).into());
        }
        let mut entries = best.into_vec();
        entries.sort_unstable_by(|a, b| b.cmp(a));
        let hits = entries.into_iter().map(|entry| self.candidate(entry, scored)).collect::<Result<_>>()?;
        Ok(Scanned { hits, matched, max_score })
    }

    fn candidate(&self, entry: Entry<R>, scored: bool) -> Result<Candidate> {
        let ranks = std::iter::once(&entry.first).chain(&entry.rest);
        let keys = self.lanes.iter().zip(ranks).map(|(lane, rank)| rank.value(lane));
        let group = match (&self.group, entry.group) {
            (Some(lane), Some(ascending)) => Some(lane.value_of(lane.direct(ascending))?),
            (Some(_), None) => Some(SortValue::Missing),
            (None, _) => None,
        };
        Ok(Candidate {
            keys: keys.collect::<Result<_>>()?,
            score: scored.then_some(entry.score),
            doc: DocAddress::new(self.ord, entry.doc),
            group,
            rescored: Vec::new(),
        })
    }
}

impl Lane {
    fn has_several(&self, doc: DocId) -> bool {
        fn more<T>(column: &Column<T>, doc: DocId) -> bool
        where
            T: PartialOrd + Copy + std::fmt::Debug + Send + Sync + 'static,
        {
            is_multi(column) && column.values_for_doc(doc).nth(1).is_some()
        }
        match &self.source {
            Source::Long(column) => more(column, doc),
            Source::Unsigned(column) => more(column, doc),
            Source::Double(column) => more(column, doc),
            Source::Text(column) => more(column.ords(), doc),
            _ => false,
        }
    }
}

fn by_any<R: Rank>(
    split: &SplitStats,
    query: &dyn Query,
    wanted: &Wanted<'_>,
    pool: &rayon::ThreadPool,
    count: bool,
) -> Result<Top> {
    let k = wanted.k;
    let ranking = wanted.ranking;
    let scored = ranking.scores();
    let weight = weight(split, query, scored)?;
    let unscored = match !scored && ranking.asks_score() {
        true => flat_score(query).ok_or_else(|| {
            let why = "a script that sorts by the [_score] of this query needs [track_scores]";
            Problem::bad("illegal_argument_exception", why)
        })?,
        false => 0.0,
    };
    let by_score = [Key::score()];
    let keys: &[Key] = if ranking.keys.is_empty() { &by_score } else { &ranking.keys };

    let mut segments = Vec::new();
    let mut skipped: Vec<&SegmentReader> = Vec::new();
    let mut place = wanted.base;
    for (ord, reader) in split.searcher().segment_readers().iter().enumerate() {
        let lanes =
            keys.iter().map(|key| Lane::open(split, reader, key, place)).collect::<Result<Vec<_>>>()?;
        place += u64::from(reader.max_doc());
        let after = match &ranking.after {
            Some(after) => {
                let ranks = lanes.iter().zip(after).map(|(lane, value)| R::of(lane, value));
                Some(ranks.collect::<Result<Vec<_>>>()?)
            }
            None => None,
        };
        let (best, worst) = lanes[0].bounds();
        // Every document of the segment comes before what is wanted. Only the
        // best score might still be in it.
        let comes_before = |after: &Vec<R>| after[0].number().is_some_and(|after| worst > after);
        if !ranking.track_scores && after.as_ref().is_some_and(comes_before) {
            skipped.push(reader);
            continue;
        }
        let group = wanted.collapse.map(|key| Lane::open(split, reader, key, place)).transpose()?;
        segments.push(Segment { ord: ord as u32, reader, lanes, group, after, best, unscored });
    }
    segments.sort_by_key(|segment| (Reverse(segment.best), segment.ord));

    // Ranks of text mean nothing outside their segment.
    let comparable =
        !matches!(keys[0].by, By::Column(Held::Text | Held::Ip) | By::Key(_) | By::Nothing | By::Index(_))
            && !keys[0].is_worded();
    let wave = match segments.first() {
        Some(segment) if comparable && segment.best != i128::MAX => pool.current_num_threads().max(1),
        _ => segments.len().max(1),
    };
    let mut hits: Vec<Candidate> = Vec::new();
    let mut matched = 0u64;
    let mut max_score = f32::NEG_INFINITY;
    let mut floor: Option<R> = None;
    for chunk in segments.chunks(wave) {
        let least = floor.as_ref().and_then(R::number);
        let (open, passed): (Vec<_>, Vec<_>) =
            chunk.iter().partition(|segment| least.is_none_or(|least| segment.best >= least));
        skipped.extend(passed.into_iter().map(|segment| segment.reader));
        let found = match open.as_slice() {
            [] => continue,
            [only] => vec![only.scan(&*weight, scored, k, floor.clone())?],
            _ => turn::on_pool(|| {
                let scan = |segment: &&Segment<'_, R>| segment.scan(&*weight, scored, k, floor.clone());
                pool.install(|| open.par_iter().map(scan).collect::<Result<_>>())
            })?,
        };
        for found in found {
            hits.extend(found.hits);
            matched += found.matched;
            max_score = max_score.max(found.max_score);
        }
        hits = merge(ranking, hits, k, |hit| hit, |hit| (0, 0, hit.doc));
        if comparable
            && !ranking.track_scores
            && hits.len() >= k
            && let Some(last) = hits.last()
        {
            let value = match ranking.keys.is_empty() {
                true => SortValue::Score(last.score.unwrap_or(0.0)),
                false => last.keys[0].clone(),
            };
            floor = Some(R::of(&open[0].lanes[0], &value)?);
        }
    }
    if ranking.keys.is_empty() {
        hits.iter_mut().for_each(|hit| hit.keys.clear());
    }
    let max_score = Some(max_score).filter(|score| ranking.track_scores && score.is_finite());
    let matched = count_skipped(matched, &*weight, &skipped, pool, count)?;
    Ok(Top { hits, matched, max_score })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn float_keys_preserve_order_and_round_trip() {
        let values = [
            f64::NEG_INFINITY,
            -1e300,
            -2.5,
            -1.0,
            -f64::MIN_POSITIVE,
            -0.0,
            0.0,
            1e-300,
            1.0,
            2.5,
            f64::INFINITY,
        ];
        for pair in values.windows(2) {
            assert!(f64_key(pair[0]) <= f64_key(pair[1]), "{} vs {}", pair[0], pair[1]);
        }
        for value in values {
            assert_eq!(key_f64(f64_key(value)).to_bits(), value.to_bits());
        }
        assert!(f64_key(-1.0) < f64_key(1.0));
    }

    #[test]
    fn several_values_become_one() {
        let whole = |mode, values: &[i128]| combined(mode, values.to_vec(), Held::Long);
        assert_eq!(whole(Mode::Sum, &[1, 2, 4]), Some(7));
        assert_eq!(whole(Mode::Avg, &[1, 2]), Some(2), "halves round up");
        assert_eq!(whole(Mode::Avg, &[-1, -2]), Some(-1));
        assert_eq!(whole(Mode::Median, &[9, 1, 5]), Some(5));
        assert_eq!(whole(Mode::Median, &[9, 1, 5, 6]), Some(6));
        assert_eq!(whole(Mode::Sum, &[]), None);
        let keys = [1.5, 2.0].map(|n| i128::from(f64_key(n)));
        let mean = combined(Mode::Avg, keys.to_vec(), Held::Double).unwrap();
        assert_eq!(key_f64(mean as i64), 1.75);
    }

    #[test]
    fn groups_keep_their_best_and_make_room_for_better_ones() {
        let entry =
            |first, doc, group| Entry { first, rest: Box::new([]), doc, score: 0.0, group: Some(group) };
        let mut best = Best::Groups(BTreeSet::new(), HashMap::new());
        for (first, doc, group) in [(1, 0, 7), (5, 1, 8), (3, 2, 9), (9, 3, 7), (4, 4, 9), (4, 5, 8)] {
            best.add(entry(first, doc, group), 2);
        }
        let mut held: Vec<_> = best.into_vec().into_iter().map(|e| (e.first, e.doc, e.group)).collect();
        held.sort();
        assert_eq!(held, [(5, 1, Some(8)), (9, 3, Some(7))]);
    }
}
