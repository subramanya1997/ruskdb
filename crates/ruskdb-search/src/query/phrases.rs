//! Phrases that may be loose, or have several words in one place.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};

use tantivy::schema::Field;
use tantivy::{DocId, Score, SegmentReader, TantivyError, Term};

use super::positions::{Pattern, Shape, Wanted, Words, seek_all};
use crate::together::Segments;

/// Places of a loose phrase that may share words. Each time one of them
/// goes on, it is compared with all others.
const MAX_REPEATS: usize = 50;

/// One place in a phrase.
#[derive(Debug, Clone)]
pub(super) struct Place {
    /// How far into the phrase.
    pub offset: u32,
    pub words: Wanted,
}

/// Words in some order, that take at most `slop` moves of a word to a
/// neighbouring place to stand like this.
#[derive(Debug, Clone)]
pub(super) struct Phrase {
    pub field: Field,
    pub places: Vec<Place>,
    pub slop: u32,
}

impl Shape for Phrase {
    fn field(&self) -> Option<Field> {
        Some(self.field)
    }

    fn is_open(&self) -> bool {
        self.places.iter().any(|place| place.words.is_open())
    }

    fn resolve(&self, segments: &Segments<'_>) -> tantivy::Result<Self> {
        let place = |place: &Place| Ok(Place { offset: place.offset, words: place.words.resolve(segments)? });
        let places = self.places.iter().map(place).collect::<tantivy::Result<Vec<Place>>>()?;
        let sets: Vec<&[Term]> = places.iter().map(|place| place.words.terms()).collect();
        if self.slop > 0 && repeats(&sets).iter().any(|group| group.len() > MAX_REPEATS) {
            return Err(TantivyError::InvalidArgument(format!(
                "a phrase with a [slop] can have the same word at most {MAX_REPEATS} times"
            )));
        }
        Ok(Self { field: self.field, places, slop: self.slop })
    }

    fn terms(&self) -> Vec<Term> {
        self.places.iter().flat_map(|place| place.words.terms()).cloned().collect()
    }

    fn open(&self, segment: &SegmentReader) -> tantivy::Result<Box<dyn Pattern>> {
        let mut words = Vec::with_capacity(self.places.len());
        for (at, place) in self.places.iter().enumerate() {
            words.push((at, Words::open(segment, place.words.terms())?));
        }
        // The rarest first, so that the others are only ever sought.
        words.sort_by_key(|(_, words)| words.size());
        let offsets = self.places.iter().map(|place| i64::from(place.offset)).collect();
        let sets: Vec<&[Term]> = self.places.iter().map(|place| place.words.terms()).collect();
        Ok(Box::new(PhrasePattern {
            positions: vec![Vec::new(); words.len()],
            words,
            loose: Loose::new(offsets, repeats(&sets), i64::from(self.slop)),
        }))
    }
}

/// The places that share words with others, each group on its own.
pub(super) fn repeats(places: &[&[Term]]) -> Vec<Vec<usize>> {
    fn first_of(group: &mut [usize], mut n: usize) -> usize {
        while group[n] != n {
            group[n] = group[group[n]];
            n = group[n];
        }
        n
    }
    let mut group: Vec<usize> = (0..places.len()).collect();
    let mut seen: HashMap<&Term, usize> = HashMap::new();
    for (at, terms) in places.iter().enumerate() {
        for term in *terms {
            let before = *seen.entry(term).or_insert(at);
            let (a, b) = (first_of(&mut group, before), first_of(&mut group, at));
            group[a.max(b)] = a.min(b);
        }
    }
    let mut groups: Vec<Vec<usize>> = vec![Vec::new(); places.len()];
    for at in 0..places.len() {
        let first = first_of(&mut group, at);
        groups[first].push(at);
    }
    groups.retain(|group| group.len() > 1);
    groups
}

struct PhrasePattern {
    /// The words of each place, by how rare they are.
    words: Vec<(usize, Words)>,
    /// Where they stand in the current document, by place.
    positions: Vec<Vec<u32>>,
    loose: Loose,
}

impl Pattern for PhrasePattern {
    fn seek_to(&mut self, target: DocId) -> DocId {
        seek_all(&mut self.words, target, |(_, words), target| words.seek_to(target))
    }

    fn size(&self) -> u32 {
        self.words.first().map_or(0, |(_, words)| words.size())
    }

    fn at_most(&self) -> Score {
        let counts = self.words.iter().map(|(_, words)| words.frequency());
        match self.loose.slop {
            0 => counts.min().unwrap_or(0) as Score,
            // Every match uses up one occurrence of a word.
            _ => counts.map(u64::from).sum::<u64>() as Score,
        }
    }

    fn frequency(&mut self) -> Score {
        for (at, words) in &mut self.words {
            words.positions(&mut self.positions[*at]);
        }
        match self.loose.slop {
            0 => exact(&self.positions, &self.loose.offsets) as Score,
            _ => self.loose.frequency(&self.positions),
        }
    }
}

/// How often every place has a word just where it should be.
fn exact(positions: &[Vec<u32>], offsets: &[i64]) -> usize {
    let Some(first) = positions.first() else { return 0 };
    let mut next = vec![0; positions.len()];
    let mut found = 0;
    let mut previous = None;
    'starts: for position in first {
        // Two of the words may stand in one place of the document.
        if previous.replace(*position) == Some(*position) {
            continue;
        }
        let start = i64::from(*position) - offsets[0];
        for at in 1..positions.len() {
            let wanted = start + offsets[at];
            while positions[at].get(next[at]).is_some_and(|p| i64::from(*p) < wanted) {
                next[at] += 1;
            }
            match positions[at].get(next[at]) {
                None => break 'starts,
                Some(p) if i64::from(*p) != wanted => continue 'starts,
                Some(_) => {}
            }
        }
        found += 1;
    }
    found
}

/// Finds loose matches the way Lucene does, so that they count the same.
///
/// Every place looks at one position of its word at a time. Less the place's
/// own offset, the positions are equal where the phrase is exact; how far
/// they are apart is how loose the match is. The place furthest behind goes
/// on to its next position until there is none.
struct Loose {
    offsets: Vec<i64>,
    groups: Vec<Vec<usize>>,
    /// The group of each place, if it shares words with others.
    group: Vec<Option<usize>>,
    slop: i64,
    /// For each place, where its word stands less the offset, and how many
    /// positions it has gone through.
    at: Vec<i64>,
    taken: Vec<usize>,
    furthest: i64,
}

type Queue = BinaryHeap<Reverse<(i64, i64, usize)>>;

impl Loose {
    fn new(offsets: Vec<i64>, groups: Vec<Vec<usize>>, slop: i64) -> Self {
        let places = offsets.len();
        let mut group = vec![None; places];
        for (n, members) in groups.iter().enumerate() {
            members.iter().for_each(|place| group[*place] = Some(n));
        }
        Self { offsets, groups, group, slop, at: vec![0; places], taken: vec![0; places], furthest: 0 }
    }

    /// Moves a place to its next position. False if there is none.
    fn step(&mut self, positions: &[Vec<u32>], place: usize) -> bool {
        let Some(position) = positions[place].get(self.taken[place]) else { return false };
        self.taken[place] += 1;
        self.at[place] = i64::from(*position) - self.offsets[place];
        self.furthest = self.furthest.max(self.at[place]);
        true
    }

    /// Another place that looks at the same word of the document.
    fn collision(&self, place: usize) -> Option<usize> {
        let word = self.at[place] + self.offsets[place];
        let group = &self.groups[self.group[place]?];
        group.iter().copied().find(|other| *other != place && self.at[*other] + self.offsets[*other] == word)
    }

    /// The one of two places that is behind.
    fn behind(&self, a: usize, b: usize) -> usize {
        if (self.at[a], self.offsets[a]) < (self.at[b], self.offsets[b]) { a } else { b }
    }

    fn entry(&self, place: usize) -> Reverse<(i64, i64, usize)> {
        Reverse((self.at[place], self.offsets[place], place))
    }

    /// Sets every place to its first position, no two to the same word.
    fn start(&mut self, positions: &[Vec<u32>]) -> bool {
        self.taken.fill(0);
        self.furthest = i64::MIN;
        if !(0..positions.len()).all(|place| self.step(positions, place)) {
            return false;
        }
        for n in 0..self.groups.len() {
            let mut member = 0;
            'members: while member < self.groups[n].len() {
                let place = self.groups[n][member];
                while let Some(other) = self.collision(place) {
                    let behind = self.behind(place, other);
                    if !self.step(positions, behind) {
                        return false;
                    }
                    if self.groups[n][..member].contains(&behind) {
                        continue 'members;
                    }
                }
                member += 1;
            }
        }
        true
    }

    /// Moves places on until no two look at the same word, after `place`
    /// has moved. `queue` holds all places but that one.
    fn resolve(&mut self, positions: &[Vec<u32>], place: usize, queue: &mut Queue) -> bool {
        let (mut moving, mut moved) = (place, Vec::new());
        while let Some(other) = self.collision(moving) {
            moving = self.behind(moving, other);
            if !self.step(positions, moving) {
                return false;
            }
            if moving != place && !moved.contains(&moving) {
                moved.push(moving);
            }
        }
        if !moved.is_empty() {
            queue.retain(|Reverse((.., place))| !moved.contains(place));
            queue.extend(moved.into_iter().map(|place| self.entry(place)));
        }
        true
    }

    fn frequency(&mut self, positions: &[Vec<u32>]) -> Score {
        if !self.start(positions) {
            return 0.0;
        }
        let slop = self.slop;
        let mut frequency = 0.0;
        let mut add = |loose: i64| {
            if loose <= slop {
                frequency += 1.0 / (1.0 + loose as Score);
            }
        };
        let mut queue: Queue = (0..positions.len()).map(|place| self.entry(place)).collect();
        let second = |queue: &Queue| queue.peek().map_or(i64::MAX, |Reverse((at, ..))| *at);
        let Some(Reverse((.., mut place))) = queue.pop() else { return 0.0 };
        let mut next = second(&queue);
        let mut loose = self.furthest - self.at[place];
        while self.step(positions, place) && self.resolve(positions, place, &mut queue) {
            if self.at[place] > next {
                add(loose);
                queue.push(self.entry(place));
                let Some(Reverse((.., first))) = queue.pop() else { break };
                place = first;
                next = second(&queue);
                loose = self.furthest - self.at[place];
            } else {
                loose = loose.min(self.furthest - self.at[place]);
            }
        }
        add(loose);
        frequency
    }
}
