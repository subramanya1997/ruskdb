//! Phrases that may be loose, or have several words in one place.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::hash::Hash;

use tantivy::schema::{Field, Schema};
use tantivy::{DocId, Score, SegmentReader, TantivyError, Term};

use super::places::{Detail, Words};
use super::positions::{Pattern, Shape, Wanted, seek_all, worth};
use super::similarity::Similarity;
use crate::together::Segments;

/// Places of a loose phrase that may share words. Each time one of them
/// goes on, it is compared with all others.
const MAX_REPEATS: usize = 50;

/// Every place that shares its words goes through all their positions. In
/// long documents that is only done for so many places; with more of them a
/// match counts by what is found until then.
const FULL_REPEATS: usize = 8;
const SHORT_DOCUMENT: usize = 32_768;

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
    /// How often it counts where it stands exactly so.
    pub times: u32,
}

impl Shape for Phrase {
    fn text(&self, schema: &Schema) -> String {
        let mut text = String::new();
        let mut next = self.places.iter().map(|place| place.offset).min().unwrap_or(0);
        for place in &self.places {
            // Places where a word was left out. What a description may have
            // of them is limited, as its length is.
            let left_out = place.offset.saturating_sub(next).min(100);
            (0..left_out).for_each(|_| text.push_str("? "));
            text.push_str(&place.words.text());
            text.push(' ');
            next = place.offset + 1;
        }
        let slop = if self.slop > 0 { format!("~{}", self.slop) } else { String::new() };
        format!("{}:\"{}\"{slop}", schema.get_field_name(self.field), text.trim_end())
    }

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
        if self.slop > 0 {
            few_repeats(&sets)?;
        }
        Ok(Self { field: self.field, places, slop: self.slop, times: self.times })
    }

    fn terms(&self) -> Vec<Term> {
        self.places.iter().flat_map(|place| place.words.terms()).cloned().collect()
    }

    fn typed<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        for place in &self.places {
            place.words.typed(visitor);
        }
    }

    fn similarity(&self, segments: &Segments<'_>) -> tantivy::Result<Option<Similarity>> {
        let places: Vec<&Wanted> = self.places.iter().map(|place| &place.words).collect();
        worth(segments, self.field, &places)
    }

    fn open(&self, segment: &SegmentReader) -> tantivy::Result<Box<dyn Pattern>> {
        let sets: Vec<&[Term]> = self.places.iter().map(|place| place.words.terms()).collect();
        // Where a single word stands does not matter.
        let detail = if sets.len() == 1 { Detail::Often } else { Detail::Places };
        // The same words are read once, however many places they have.
        let mut known: HashMap<&[Term], usize> = HashMap::new();
        let mut words: Vec<Occurring> = Vec::new();
        let mut of = Vec::with_capacity(sets.len());
        for (set, place) in sets.iter().zip(&self.places) {
            let at = *known.entry(set).or_insert(words.len());
            if at == words.len() {
                words.push(Occurring { at, places: 0, words: Words::open(segment, &place.words, detail)? });
            }
            words[at].places += 1;
            of.push(at);
        }
        // The rarest first, so that the others are only ever sought.
        words.sort_by_key(|occurring| occurring.words.size());
        let offsets = self.places.iter().map(|place| i64::from(place.offset)).collect();
        Ok(Box::new(PhrasePattern {
            positions: vec![Vec::new(); words.len()],
            words,
            loose: Loose::new(offsets, of, repeats(&sets), i64::from(self.slop)),
            times: self.times,
        }))
    }
}

/// The places that share words with others, each group on its own.
fn repeats<T: Eq + Hash>(places: &[&[T]]) -> Vec<Vec<usize>> {
    fn first_of(group: &mut [usize], mut n: usize) -> usize {
        while group[n] != n {
            group[n] = group[group[n]];
            n = group[n];
        }
        n
    }
    let mut group: Vec<usize> = (0..places.len()).collect();
    let mut seen: HashMap<&T, usize> = HashMap::new();
    for (at, words) in places.iter().enumerate() {
        for word in *words {
            let before = *seen.entry(word).or_insert(at);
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

/// The same, unless they are too many to look at.
pub(super) fn few_repeats<T: Eq + Hash>(places: &[&[T]]) -> tantivy::Result<Vec<Vec<usize>>> {
    let groups = repeats(places);
    match groups.iter().all(|group| group.len() <= MAX_REPEATS) {
        true => Ok(groups),
        false => Err(TantivyError::InvalidArgument(format!(
            "a phrase with a [slop] can have the same word at most {MAX_REPEATS} times"
        ))),
    }
}

/// Words that some places of a phrase have.
struct Occurring {
    at: usize,
    places: usize,
    words: Words,
}

struct PhrasePattern {
    /// By how rare they are.
    words: Vec<Occurring>,
    /// Where they stand in the current document.
    positions: Vec<Vec<u32>>,
    loose: Loose,
    times: u32,
}

impl PhrasePattern {
    /// How often it occurs if it is a single word.
    fn alone(&self) -> Option<u32> {
        match (&self.words[..], &self.loose.of[..]) {
            ([only], [_]) => Some(only.words.frequency()),
            _ => None,
        }
    }

    fn read(&mut self) {
        for Occurring { at, words, .. } in &mut self.words {
            words.positions(&mut self.positions[*at]);
        }
    }
}

impl Pattern for PhrasePattern {
    fn seek_to(&mut self, target: DocId) -> DocId {
        seek_all(&mut self.words, target, |occurring, target| occurring.words.seek_to(target))
    }

    fn size(&self) -> u32 {
        self.words.first().map_or(0, |occurring| occurring.words.size())
    }

    fn at_most(&self) -> Score {
        let counts = self.words.iter().map(|one| (u64::from(one.words.frequency()), one.places as u64));
        match self.loose.slop {
            0 => (counts.map(|(count, _)| count).min().unwrap_or(0) * u64::from(self.times)) as Score,
            _ => self.loose.at_most(counts.map(|(count, places)| count * places).sum()),
        }
    }

    fn frequency(&mut self) -> Score {
        if let Some(often) = self.alone() {
            return (often * self.times) as Score;
        }
        self.read();
        match self.loose.slop {
            0 => {
                let found = exact(&self.positions, &self.loose.of, &self.loose.offsets, usize::MAX);
                (found * self.times as usize) as Score
            }
            _ => self.loose.frequency(&self.positions, Score::INFINITY),
        }
    }

    fn matches(&mut self) -> bool {
        if let Some(often) = self.alone() {
            return often > 0;
        }
        self.read();
        match self.loose.slop {
            0 => exact(&self.positions, &self.loose.of, &self.loose.offsets, 1) > 0,
            _ => self.loose.frequency(&self.positions, 0.0) > 0.0,
        }
    }
}

/// How often every place has a word just where it should be, if not `enough`
/// times. `of` says which positions are those of a place.
fn exact(positions: &[Vec<u32>], of: &[usize], offsets: &[i64], enough: usize) -> usize {
    let mut found = 0;
    each_exact(positions, of, offsets, |_| {
        found += 1;
        found < enough
    });
    found
}

/// Calls `found` for every such match with the number of the position that
/// each place has, as long as it says to go on.
pub(super) fn each_exact(
    positions: &[Vec<u32>],
    of: &[usize],
    offsets: &[i64],
    mut found: impl FnMut(&[usize]) -> bool,
) {
    let Some(first) = of.first().map(|at| &positions[*at]) else { return };
    let mut next = vec![0; of.len()];
    let mut previous = None;
    'starts: for (n, position) in first.iter().enumerate() {
        // Two of the words may stand in one place of the document.
        if previous.replace(*position) == Some(*position) {
            continue;
        }
        next[0] = n;
        let start = i64::from(*position) - offsets[0];
        for at in 1..of.len() {
            let (wanted, positions) = (start + offsets[at], &positions[of[at]]);
            while positions.get(next[at]).is_some_and(|p| i64::from(*p) < wanted) {
                next[at] += 1;
            }
            match positions.get(next[at]) {
                None => break 'starts,
                Some(p) if i64::from(*p) != wanted => continue 'starts,
                Some(_) => {}
            }
        }
        if !found(&next) {
            break;
        }
    }
}

/// Finds loose matches the way Lucene does, so that they count the same.
///
/// Every place looks at one position of its word at a time. Less the place's
/// own offset, the positions are equal where the phrase is exact; how far
/// they are apart is how loose the match is. The place furthest behind goes
/// on to its next position until there is none.
pub(super) struct Loose {
    offsets: Vec<i64>,
    /// Which positions are those of a place.
    of: Vec<usize>,
    groups: Vec<Vec<usize>>,
    /// The group of each place, if it shares words with others.
    group: Vec<Option<usize>>,
    slop: i64,
    /// For each place, where its word stands less the offset, and how many
    /// positions it has gone through.
    at: Vec<i64>,
    taken: Vec<usize>,
    furthest: i64,
    /// Steps that may still be taken in the document.
    left: usize,
    /// Room for the places that wait for their turn.
    waiting: Vec<Reverse<(i64, i64, usize)>>,
}

type Queue = BinaryHeap<Reverse<(i64, i64, usize)>>;

impl Loose {
    pub fn new(offsets: Vec<i64>, of: Vec<usize>, groups: Vec<Vec<usize>>, slop: i64) -> Self {
        let places = offsets.len();
        let mut group = vec![None; places];
        for (n, members) in groups.iter().enumerate() {
            members.iter().for_each(|place| group[*place] = Some(n));
        }
        let (at, taken) = (vec![0; places], vec![0; places]);
        Self { offsets, of, groups, group, slop, at, taken, furthest: 0, left: 0, waiting: Vec::new() }
    }

    /// What a frequency cannot exceed if all places together have so many
    /// positions to go through. Each has taken one of them when the first
    /// match is found, and every other match takes at least one more.
    pub fn at_most(&self, positions: u64) -> Score {
        (positions + 1).saturating_sub(self.of.len() as u64) as Score
    }

    /// Moves a place to its next position. False if there is none.
    fn step(&mut self, positions: &[Vec<u32>], place: usize) -> bool {
        let Some(position) = positions[self.of[place]].get(self.taken[place]) else { return false };
        if self.left == 0 {
            return false;
        }
        self.left -= 1;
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
        if !(0..self.of.len()).all(|place| self.step(positions, place)) {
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

    /// Counts no further than to more than `enough`.
    pub fn frequency(&mut self, positions: &[Vec<u32>], enough: Score) -> Score {
        let mut frequency = 0.0;
        self.each_match(positions, |_, loose, _| {
            frequency += 1.0 / (1.0 + loose as Score);
            frequency <= enough
        });
        frequency
    }

    /// Calls `found` for every match with how loose it is, and with the
    /// place that came first and which of its positions that was, as long as
    /// it says to go on. All other places are where they are in the match.
    pub fn each_match(
        &mut self,
        positions: &[Vec<u32>],
        found: impl FnMut(&Self, i64, (usize, usize)) -> bool,
    ) {
        let read: usize = positions.iter().map(Vec::len).sum();
        self.left = match self.groups.is_empty() {
            true => usize::MAX,
            false => (FULL_REPEATS * read).max(SHORT_DOCUMENT),
        };
        if !self.start(positions) {
            return;
        }
        let mut waiting = std::mem::take(&mut self.waiting);
        waiting.clear();
        waiting.extend((0..self.of.len()).map(|place| self.entry(place)));
        let mut queue = Queue::from(waiting);
        self.go_through(positions, &mut queue, found);
        self.waiting = queue.into_vec();
    }

    /// Goes through the matches from where all places are on.
    fn go_through(
        &mut self,
        positions: &[Vec<u32>],
        queue: &mut Queue,
        mut found: impl FnMut(&Self, i64, (usize, usize)) -> bool,
    ) {
        let slop = self.slop;
        let mut goes_on =
            |all: &Self, loose: i64, first: (usize, usize)| loose > slop || found(all, loose, first);
        let second = |queue: &Queue| queue.peek().map_or(i64::MAX, |Reverse((at, ..))| *at);
        let Some(Reverse((.., mut place))) = queue.pop() else { return };
        let mut next = second(queue);
        let mut loose = self.furthest - self.at[place];
        let mut leader = (place, self.taken[place]);
        while self.step(positions, place) && self.resolve(positions, place, queue) {
            if self.at[place] > next {
                if !goes_on(self, loose, leader) {
                    return;
                }
                queue.push(self.entry(place));
                let Some(Reverse((.., first))) = queue.pop() else { break };
                place = first;
                next = second(queue);
                loose = self.furthest - self.at[place];
            } else {
                loose = loose.min(self.furthest - self.at[place]);
            }
            leader = (place, self.taken[place]);
        }
        goes_on(self, loose, leader);
    }

    /// The number of the position that each place is at.
    pub fn standing(&self) -> impl Iterator<Item = usize> {
        self.taken.iter().map(|taken| taken - 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two words in turn, looked for so many times in a row.
    fn repeated(places: usize, words: u32) -> (Loose, Vec<Vec<u32>>) {
        let positions = (0..2).map(|word| (0..words).map(|n| 2 * n + word).collect()).collect();
        let of: Vec<usize> = (0..places).map(|place| place % 2).collect();
        let groups = (0..2).map(|word| (word..places).step_by(2).collect()).collect();
        (Loose::new((0..places as i64).collect(), of, groups, 50), positions)
    }

    #[test]
    fn no_document_counts_for_more_than_its_words_allow() {
        // Two different words, then the same one at both ends.
        for (of, groups) in [(vec![0, 1], vec![]), (vec![0, 1, 0], vec![vec![0, 2]])] {
            for slop in [1, 3, 20] {
                let offsets = (0..of.len() as i64).collect();
                let mut loose = Loose::new(offsets, of.clone(), groups.clone(), slop);
                // Every way to deal eight places in a text to the two words.
                for dealt in 0u32..1 << 8 {
                    let word = |n: u32| (0..8).filter(|at| dealt >> at & 1 == n).collect::<Vec<u32>>();
                    let positions = [word(0), word(1)];
                    let read: usize = of.iter().map(|at| positions[*at].len()).sum();
                    let frequency = loose.frequency(&positions, Score::INFINITY);
                    assert!(frequency <= loose.at_most(read as u64), "{positions:?} {of:?} {slop}");
                }
                assert_eq!(loose.at_most(of.len() as u64), 1.0);
            }
        }
    }

    #[test]
    fn many_repeats_in_a_long_document_are_not_all_counted() {
        for (places, words, whole) in [(16, 20_000, true), (100, 300, true), (100, 20_000, false)] {
            let (mut loose, positions) = repeated(places, words);
            let frequency = loose.frequency(&positions, Score::INFINITY);
            assert!(frequency > 0.0);
            assert_eq!(loose.left > 0, whole, "{places} {words}");
            // One match is enough to know that there is one.
            assert!(loose.frequency(&positions, 0.0) > 0.0);
            assert!(loose.taken.iter().sum::<usize>() < 10_000);
        }
    }
}
