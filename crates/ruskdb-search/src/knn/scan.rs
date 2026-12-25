//! Comparing a vector with those of a segment, a part of them at a time.

use std::cmp::Ordering;
use std::ops::Range;
use std::sync::Arc;

use ruskdb_common::{Error, Result};
use ruskdb_split::{DocIds, FieldVectors, Magnitudes, SegmentVectors};
use ruskdb_vector::{Element, Numbers};
use tantivy::directory::{ManagedDirectory, OwnedBytes};
use tantivy::query::{EnableScoring, Query};
use tantivy::{BitSet, DocId, Score, Searcher, SegmentReader};

use super::{Place, Sought, Within};
use crate::leaf::err;
use crate::nested::levels::Levels;

/// Bytes between two wanted vectors that are rather read than made another
/// request for.
const GAP: usize = 64 << 10;

/// A document or a nested object that is near.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Found {
    pub score: Score,
    pub split: u32,
    pub segment: u32,
    pub doc: DocId,
    /// What is found by it, of which there is one in the end: an object
    /// further out or the document. Itself, if it stands for nothing else.
    pub group: DocId,
}

impl Found {
    /// The best first, and of those with the same score the one that comes
    /// first in the index.
    pub fn order(&self, other: &Self) -> Ordering {
        let place = |found: &Self| (found.split, found.segment, found.doc);
        other.score.total_cmp(&self.score).then_with(|| place(self).cmp(&place(other)))
    }

    fn group(&self) -> (u32, u32, DocId) {
        (self.split, self.segment, self.group)
    }
}

/// The best of what is found, so many of them.
pub(crate) struct Best {
    k: usize,
    /// Whether several may stand for the same.
    is_grouped: bool,
    kept: Vec<Found>,
    /// The last of the best, once there are enough.
    last: Option<Found>,
}

impl Best {
    pub fn new(k: usize, place: &Place) -> Self {
        Self { k, is_grouped: place.is_grouped(), kept: Vec::new(), last: None }
    }

    #[inline]
    pub fn push(&mut self, found: Found) {
        if let Some(last) = &self.last
            && (found.score < last.score || found.order(last) == Ordering::Greater)
        {
            return;
        }
        self.kept.push(found);
        if self.kept.len() >= self.k.saturating_mul(2).max(64) {
            self.trim();
        }
    }

    fn trim(&mut self) {
        if self.is_grouped {
            self.kept.sort_unstable_by(|a, b| a.group().cmp(&b.group()).then_with(|| a.order(b)));
            self.kept.dedup_by_key(|found| found.group());
        }
        if self.k == 0 {
            self.kept.clear();
        } else if self.kept.len() >= self.k {
            self.kept.select_nth_unstable_by(self.k - 1, Found::order);
            self.kept.truncate(self.k);
            self.last = self.kept.last().copied();
        }
    }

    /// In order, the best first.
    pub fn into_sorted(mut self) -> Vec<Found> {
        self.trim();
        self.kept.sort_unstable_by(Found::order);
        self.kept
    }
}

/// Some of the vectors of a segment, to be compared in one go.
pub(crate) struct Unit {
    split: u32,
    segment: u32,
    reader: SegmentReader,
    field: FieldVectors,
    docs: DocIds,
    /// The documents that count, if not all do.
    allowed: Option<Arc<BitSet>>,
    /// What they are in, if they are nested objects.
    within: Option<Within>,
    numbers: Range<usize>,
}

impl Unit {
    /// Divides the vectors a split has in a field into units of about
    /// `size` bytes. Only documents that match `filter` count. The searcher
    /// is that of the level in `place`, one of `levels`.
    pub fn divide(
        split: u32,
        searcher: &Searcher,
        (levels, place): (Option<&Levels>, &Place),
        sought: &Sought,
        filter: Option<&dyn Query>,
        size: usize,
    ) -> Result<Vec<Self>> {
        let filter = filter
            .map(|query| query.weight(EnableScoring::disabled_from_searcher(searcher)))
            .transpose()
            .map_err(err)?;
        let mut units = Vec::new();
        for (segment, reader) in searcher.segment_readers().iter().enumerate() {
            let Some(field) = open(searcher.index().directory(), reader, sought)? else { continue };
            let allowed = match &filter {
                None => None,
                Some(filter) => {
                    let mut allowed = BitSet::with_max_value(reader.max_doc());
                    let mut allow = |docs: &[DocId]| docs.iter().for_each(|doc| _ = allowed.insert(*doc));
                    filter.for_each_no_score(reader, &mut allow).map_err(err)?;
                    if allowed.len() == 0 {
                        continue;
                    }
                    Some(Arc::new(allowed))
                }
            };
            let within = match levels {
                Some(levels) => match Within::open(levels, place, segment as u32)? {
                    Some(within) => Some(within),
                    None => continue,
                },
                None => None,
            };
            let docs = field.docs()?;
            let each = (size / sought.space.bytes()).max(1);
            units.extend((0..field.len()).step_by(each).map(|start| Self {
                split,
                segment: segment as u32,
                reader: reader.clone(),
                field: field.clone(),
                docs: docs.clone(),
                allowed: allowed.clone(),
                within: within.clone(),
                numbers: start..(start + each).min(field.len()),
            }));
        }
        Ok(units)
    }

    /// Bytes to read at most.
    pub fn size(&self) -> usize {
        self.numbers.len() * self.field.space().bytes()
    }

    /// The vectors in it.
    pub fn len(&self) -> usize {
        self.numbers.len()
    }

    /// Returns how many vectors it has compared.
    pub fn compare(&self, sought: &Sought, best: &mut Best) -> Result<usize> {
        let documents = self.within.as_ref().map_or(&self.reader, Within::documents);
        let alive = documents.alive_bitset();
        let counts = |number: &usize| {
            let doc = self.docs.get(*number);
            self.allowed.as_ref().is_none_or(|allowed| allowed.contains(doc))
                && match &self.within {
                    None => alive.is_none_or(|alive| alive.is_alive(doc)),
                    Some(within) => within.is_alive(doc),
                }
        };
        if self.allowed.is_none() && alive.is_none() {
            return self.compare_run(self.numbers.clone(), |_| true, sought, best);
        }
        // Runs of wanted vectors, with what is between them if it is little.
        let gap = GAP / sought.space.bytes() + 1;
        let mut wanted = self.numbers.clone().filter(counts);
        let Some(first) = wanted.next() else { return Ok(0) };
        let mut run = first..first + 1;
        let mut compared = 0;
        for number in wanted {
            if number - run.end < gap {
                run.end = number + 1;
            } else {
                compared += self.compare_run(run, counts, sought, best)?;
                run = number..number + 1;
            }
        }
        Ok(compared + self.compare_run(run, counts, sought, best)?)
    }

    fn compare_run(
        &self,
        run: Range<usize>,
        counts: impl Fn(&usize) -> bool,
        sought: &Sought,
        best: &mut Best,
    ) -> Result<usize> {
        let (vectors, magnitudes) = (self.field.vectors(run.clone())?, self.field.magnitudes(run.clone())?);
        let each = sought.space.bytes();
        let mut compared = 0;
        for (at, number) in run.enumerate() {
            if !counts(&number) {
                continue;
            }
            compared += 1;
            let score = sought.scorer.score(&vectors[at * each..(at + 1) * each], magnitudes.get(at));
            if sought.least.is_none_or(|least| score >= least) {
                let doc = self.docs.get(number);
                let group = self.within.as_ref().map_or(doc, |within| within.group(doc));
                best.push(Found { score, split: self.split, segment: self.segment, doc, group });
            }
        }
        Ok(compared)
    }
}

/// Bytes read at first, and at most where all are needed one after another.
const FIRST_WINDOW: usize = 64 << 10;
const LAST_WINDOW: usize = 4 << 20;

/// Some vectors, read together.
struct Window {
    numbers: Range<usize>,
    vectors: OwnedBytes,
    magnitudes: Magnitudes,
}

/// The vector of a document.
pub(crate) struct Read {
    pub numbers: Numbers,
    /// How long it was before it was rounded, if that is known.
    pub length: Option<f32>,
}

/// Reads the vectors of a segment as they are asked for, more and more at
/// once if it is one after another.
pub(crate) struct VectorReader {
    field: FieldVectors,
    docs: DocIds,
    window: Option<Window>,
}

impl VectorReader {
    pub fn new(field: FieldVectors) -> Result<Self> {
        Ok(Self { docs: field.docs()?, field, window: None })
    }

    /// The documents that have one.
    pub fn docs(&self) -> &DocIds {
        &self.docs
    }

    /// The vector with this number as it is stored, and how long it is where
    /// that is kept.
    pub fn get(&mut self, number: usize) -> Result<(&[u8], f32)> {
        let each = self.field.space().bytes();
        let window = match self.window.take() {
            Some(window) if window.numbers.contains(&number) => window,
            Some(before) if before.numbers.end == number => {
                self.read(number, (before.vectors.len() * 2).clamp(FIRST_WINDOW, LAST_WINDOW))?
            }
            _ => self.read(number, FIRST_WINDOW)?,
        };
        let Window { numbers, vectors, magnitudes } = self.window.insert(window);
        let place = number - numbers.start;
        Ok((&vectors[place * each..(place + 1) * each], magnitudes.get(place)))
    }

    fn read(&self, number: usize, size: usize) -> Result<Window> {
        let numbers = number..(number + (size / self.field.space().bytes()).max(1)).min(self.docs.len());
        Ok(Window {
            vectors: self.field.vectors(numbers.clone())?,
            magnitudes: self.field.magnitudes(numbers.clone())?,
            numbers,
        })
    }

    /// The vector of a document, if it has one.
    pub fn of(&mut self, doc: DocId) -> Result<Option<Read>> {
        let Some(number) = self.docs.number_of(doc) else { return Ok(None) };
        let space = self.field.space();
        let (vector, magnitude) = self.get(number)?;
        let numbers = space.decode(vector, magnitude);
        let is_kept = self.window.as_ref().is_some_and(|window| window.magnitudes.are_kept());
        let length = (is_kept && space.element == Element::Bfloat16).then_some(magnitude);
        Ok(Some(Read { numbers, length }))
    }
}

/// The vectors of a segment in the field a vector is sought in.
pub(super) fn open(
    directory: &ManagedDirectory,
    segment: &SegmentReader,
    sought: &Sought,
) -> Result<Option<FieldVectors>> {
    let vectors = SegmentVectors::open(directory, &segment.segment_id().uuid_string())?;
    match vectors.field(&sought.field) {
        Some(field) if field.space() != sought.space => {
            Err(Error::Index(format!("the vectors of [{}] are not what its mapping says", sought.field)))
        }
        field => Ok(field.cloned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_best_are_kept_whatever_comes_first() {
        let found = |doc: DocId| Found { score: (doc % 7) as f32, split: 0, segment: 0, doc, group: doc };
        for k in [0, 1, 5, 40, 1000] {
            let mut all: Vec<Found> = (0..500).map(found).collect();
            let place = Place::default();
            let (mut up, mut down) = (Best::new(k, &place), Best::new(k, &place));
            all.iter().for_each(|found| up.push(*found));
            all.iter().rev().for_each(|found| down.push(*found));
            all.sort_by(Found::order);
            all.truncate(k);
            assert_eq!(up.into_sorted(), all);
            assert_eq!(down.into_sorted(), all);
        }
    }

    #[test]
    fn of_each_group_the_best_is_kept() {
        let place = Place { level: Some(0), ..Place::default() };
        let score = |doc: DocId| (doc * 7919 % 1009) as f32;
        let all = (0..3000).map(|doc| Found { score: score(doc), split: 0, segment: 0, doc, group: doc / 9 });
        let mut expected: Vec<Found> = Vec::new();
        for found in all.clone() {
            match expected.last_mut().filter(|last| last.group == found.group) {
                Some(last) if found.order(last) == Ordering::Less => *last = found,
                Some(_) => {}
                None => expected.push(found),
            }
        }
        expected.sort_by(Found::order);
        for k in [1, 5, 40, 1000] {
            let mut best = Best::new(k, &place);
            all.clone().for_each(|found| best.push(found));
            let wanted = &expected[..k.min(expected.len())];
            assert_eq!(best.into_sorted(), wanted, "{k}");
        }
    }
}
