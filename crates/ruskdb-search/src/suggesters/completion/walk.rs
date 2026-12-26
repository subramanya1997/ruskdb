//! Finds the terms of a segment that begin the way somebody typed, or nearly
//! so. They are neighbours, so what is found are stretches of terms.

use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};

use ruskdb_common::{Error, Result};
use smallvec::SmallVec;
use tantivy::termdict::{TermDictionary, TermStreamer};
use tantivy_fst::Automaton;

use crate::query::automaton::Matcher;
use crate::suggesters::refused;

/// The end of a row of words.
const END: u8 = 0;
/// Terms that are read on before it is quicker to look the next one up. That
/// takes unpacking a block of a few hundred.
const NEAR: usize = 200;
/// What it costs to look a term up, in terms read.
const LOOK_UP: u64 = 256;
/// Terms read for one text of a request in all segments.
const MOST_TERMS: u64 = 1 << 25;

/// What may still be read for a text.
pub(super) struct Effort(AtomicU64);

impl Default for Effort {
    fn default() -> Self {
        Self(AtomicU64::new(MOST_TERMS))
    }
}

impl Effort {
    #[allow(deprecated)] // Later versions of Rust call it `try_update`.
    pub fn spend(&self, terms: u64) -> Result<()> {
        let less = |left: u64| left.checked_sub(terms);
        match self.0.fetch_update(Ordering::Relaxed, Ordering::Relaxed, less) {
            Ok(_) => Ok(()),
            Err(_) => Err(refused(
                "too many texts have to be looked at to find what begins this way; ask for something more exact",
            )),
        }
    }
}

/// The first bytes that come after everything that begins with these. The
/// last one is never the greatest there is.
pub(super) fn after(start: &[u8]) -> Vec<u8> {
    let mut after = start.to_vec();
    if let Some(last) = after.last_mut() {
        *last += 1;
    }
    after
}

/// The terms of a segment.
#[derive(Clone, Copy)]
pub(super) struct Terms<'a>(pub &'a TermDictionary);

impl<'a> Terms<'a> {
    fn from(self, start: &[u8], effort: &Effort) -> Result<TermStreamer<'a>> {
        effort.spend(LOOK_UP)?;
        self.0.range().ge(start).into_stream().map_err(unreadable)
    }

    /// The first term that is not before `start`.
    pub fn first(self, start: &[u8], effort: &Effort) -> Result<Option<Vec<u8>>> {
        effort.spend(LOOK_UP)?;
        let mut stream = self.0.range().ge(start).limit(1).into_stream().map_err(unreadable)?;
        Ok(stream.advance().then(|| stream.key().to_vec()))
    }

    /// How many terms are before `start`.
    fn place(self, start: &[u8], effort: &Effort) -> Result<u64> {
        effort.spend(LOOK_UP)?;
        let mut stream = self.0.range().ge(start).limit(1).into_stream().map_err(unreadable)?;
        Ok(if stream.advance() { stream.term_ord() } else { self.0.num_terms() as u64 })
    }
}

fn unreadable(error: std::io::Error) -> Error {
    Error::Index(error.to_string())
}

/// Terms next to each other that count the same.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Stretch {
    pub terms: Range<u64>,
    pub boost: u32,
}

/// How the rows of words have to begin.
#[derive(Debug)]
pub(super) enum Begins {
    /// Just so.
    With(Vec<String>),
    Like(Like),
    Matching(Matcher),
}

impl Begins {
    /// The stretches of the terms that begin with `start`, then in one of
    /// the ways wanted.
    pub fn stretches(&self, start: &[u8], terms: Terms<'_>, effort: &Effort) -> Result<Vec<Stretch>> {
        match self {
            Self::With(rows) => {
                let mut found: Vec<Stretch> = Vec::new();
                let mut covered: Option<&str> = None;
                // They are in order. One that goes on after another adds
                // nothing to it.
                for row in rows {
                    if covered.is_some_and(|before| row.starts_with(before)) {
                        continue;
                    }
                    covered = Some(row);
                    let from = [start, row.as_bytes()].concat();
                    let first = terms.place(&from, effort)?;
                    let end = terms.place(&after(&from), effort)?;
                    if first < end {
                        found.push(Stretch { terms: first..end, boost: 0 });
                    }
                }
                Ok(found)
            }
            Self::Like(like) => walk(like, start, terms, effort),
            Self::Matching(matcher) => walk(matcher, start, terms, effort),
        }
    }
}

/// Bytes that may lead on to what is wanted.
#[derive(Debug, PartialEq)]
enum Above {
    Any,
    /// None before this one.
    From(u8),
    None,
}

/// Reads a row of words byte by byte and tells whether all that begin with
/// what it has read are wanted.
trait Walk {
    type At: Clone;

    fn start(&self) -> Self::At;
    /// `None` if nothing that goes on this way is wanted.
    fn step(&self, at: &Self::At, byte: u8) -> Option<Self::At>;
    fn is_wanted(&self, at: &Self::At) -> bool;
    /// Which bytes above this one may be the next.
    fn above(&self, _: &Self::At, _: u8) -> Above {
        Above::Any
    }
    /// How much more the rows count that begin with these bytes.
    fn boost(&self, read: &[u8]) -> u32;
}

impl Walk for Matcher {
    type At = <Self as Automaton>::State;

    fn start(&self) -> Self::At {
        Automaton::start(self)
    }

    fn step(&self, at: &Self::At, byte: u8) -> Option<Self::At> {
        Some(self.accept(at, byte)).filter(|at| self.can_match(at))
    }

    fn is_wanted(&self, at: &Self::At) -> bool {
        self.is_match(at)
    }

    fn boost(&self, _: &[u8]) -> u32 {
        0
    }
}

/// The first row that may be wanted among those after all that begin with
/// `read`, or something before it. `states` are from where each byte was read.
fn further<W: Walk>(way: &W, read: &[u8], states: &[W::At]) -> Option<Vec<u8>> {
    let (length, state, byte) =
        states.iter().zip(read).enumerate().rev().find_map(|(length, (state, &byte))| {
            match way.above(state, byte) {
                Above::Any => Some((length, state, byte + 1)),
                Above::From(next) => Some((length, state, next)),
                Above::None => None,
            }
        })?;
    let mut row = read[..length].to_vec();
    let (mut state, mut byte) = (state.clone(), byte);
    loop {
        row.push(byte);
        match way.step(&state, byte).filter(|at| !way.is_wanted(at)) {
            Some(next) => state = next,
            None => return Some(row),
        }
        match way.above(&state, END) {
            Above::From(next) => byte = next,
            _ => return Some(row),
        }
    }
}

fn walk<W: Walk>(way: &W, start: &[u8], terms: Terms<'_>, effort: &Effort) -> Result<Vec<Stretch>> {
    let mut found: Vec<Stretch> = Vec::new();
    // What the last term had after `start`, and how far it led.
    let mut read: Vec<u8> = Vec::new();
    let mut states = vec![way.start()];
    let mut stream = terms.from(start, effort)?;
    let mut is_there = stream.advance();
    if way.is_wanted(&states[0]) {
        let end = terms.place(&after_all(start), effort)?;
        let first = if is_there { stream.term_ord() } else { end };
        return Ok(match first < end {
            true => vec![Stretch { terms: first..end, boost: way.boost(&[]) }],
            false => found,
        });
    }
    while is_there {
        effort.spend(1)?;
        let Some(row) = stream.key().strip_prefix(start) else { break };
        let same = read.iter().zip(row).take_while(|(a, b)| a == b).count();
        read.truncate(same);
        states.truncate(same + 1);
        let mut wanted = false;
        for &byte in &row[same..] {
            read.push(byte);
            let Some(next) = states.last().filter(|_| byte != END).and_then(|at| way.step(at, byte)) else {
                break;
            };
            wanted = way.is_wanted(&next);
            if wanted {
                break;
            }
            states.push(next);
        }
        let first = stream.term_ord();
        // Where to go on. What is wanted ends where the next one is that does
        // not begin with it.
        let row = if wanted { Some(after(&read)) } else { further(way, &read, &states) };
        let Some(row) = row else { break };
        let next = [start, &row].concat();
        let mut passed = 0;
        loop {
            is_there = stream.advance();
            passed += 1;
            if !is_there || stream.key() >= &next[..] {
                break;
            }
            if passed == NEAR {
                stream = terms.from(&next, effort)?;
                is_there = stream.advance();
                break;
            }
        }
        effort.spend(passed as u64)?;
        if wanted {
            let end = if is_there { stream.term_ord() } else { terms.0.num_terms() as u64 };
            let boost = way.boost(&read);
            match found.last_mut().filter(|last| last.terms.end == first && last.boost == boost) {
                Some(last) => last.terms.end = end,
                None => found.push(Stretch { terms: first..end, boost }),
            }
        }
        // It ended with a byte that led nowhere.
        read.pop();
    }
    Ok(found)
}

/// The same as [`after`], for a start that may be empty.
fn after_all(start: &[u8]) -> Vec<u8> {
    if start.is_empty() { vec![u8::MAX] } else { after(start) }
}

/// A row of words that others may be a few edits away from.
#[derive(Debug, Clone)]
pub(super) struct Row {
    /// Letters, or bytes.
    units: Vec<u32>,
    edits: u8,
    /// How many of the first units have to be the same.
    fixed: usize,
}

impl Row {
    /// After as many units that are the same. From the last of those that
    /// have to be, the next may be missing.
    fn begun(&self, number: u32, read: usize) -> Distance {
        let mut now = [FAR; BAND];
        for (missing, now) in now[MOST_EDITS..].iter_mut().enumerate() {
            if missing == 0 || (read == self.fixed && read + missing <= self.units.len()) {
                *now = missing as u8;
            }
        }
        Distance { row: number, now, before: [FAR; BAND] }
    }
}

/// Rows of words that begin nearly like one of several.
#[derive(Debug)]
pub(super) struct Like {
    rows: Vec<Row>,
    /// Whether a letter is a unit, rather than each byte of it.
    letters: bool,
    /// Whether two units that have changed places are one edit.
    swaps: bool,
}

/// What is asked for when others are to be near.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Near {
    pub edits: u8,
    pub swaps: bool,
    /// Units of a row below which it has to be the same.
    pub least: usize,
    pub fixed: usize,
    pub letters: bool,
}

/// The most edits there can be.
const MOST_EDITS: usize = 2;
/// The units of a row that a place in another can go with.
const BAND: usize = 2 * MOST_EDITS + 1;
/// More edits than allowed.
const FAR: u8 = MOST_EDITS as u8 + 1;

impl Like {
    pub fn new(rows: &[String], near: Near) -> Self {
        let row = |row: &String| {
            let units: Vec<u32> = match near.letters {
                true => row.chars().map(u32::from).collect(),
                false => row.bytes().map(u32::from).collect(),
            };
            let is_exact = units.len() <= near.fixed || units.len() < near.least;
            let edits = if is_exact { 0 } else { near.edits };
            Row { edits, fixed: near.fixed.min(units.len()), units }
        };
        Self { rows: rows.iter().map(row).collect(), letters: near.letters, swaps: near.swaps }
    }
}

/// How far a row is from what has been read. Of its units only those are
/// looked at that so few edits can lead to.
#[derive(Debug, Clone, Copy)]
struct Distance {
    row: u32,
    /// Edits up to the unit as many before or after the same place as the
    /// number in here is below or above [`MOST_EDITS`]. And the same one unit
    /// ago.
    now: [u8; BAND],
    before: [u8; BAND],
}

#[derive(Debug, Clone)]
pub(super) struct Place {
    rows: SmallVec<[Distance; 1]>,
    /// Units read, the last of them, and what is there of the next.
    read: u32,
    last: u32,
    letter: u32,
    missing: u8,
}

impl Like {
    fn next(&self, at: &Distance, read: usize, last: u32, unit: u32) -> Option<Distance> {
        let Row { units, edits, fixed } = &self.rows[at.row as usize];
        let mut next = Distance { row: at.row, now: [FAR; BAND], before: at.now };
        if read < *fixed {
            next = self.rows[at.row as usize].begun(at.row, read + 1);
            return (units[read] == unit).then_some(next);
        }
        for place in 0..BAND {
            // Up to which unit of the row this is.
            let Some(end) = (read + 1 + place).checked_sub(MOST_EDITS) else { continue };
            if end < *fixed || end > units.len() {
                continue;
            }
            let mut least = FAR;
            if end > *fixed {
                least = at.now[place] + u8::from(units[end - 1] != unit);
                if place > 0 {
                    least = least.min(next.now[place - 1] + 1);
                }
                let swapped = self.swaps && end > fixed + 1 && read > *fixed;
                if swapped && units[end - 1] == last && units[end - 2] == unit {
                    least = least.min(at.before[place] + 1);
                }
            }
            if let Some(more) = at.now.get(place + 1) {
                least = least.min(more + 1);
            }
            next.now[place] = least.min(FAR);
        }
        next.now.iter().any(|now| now <= edits).then_some(next)
    }
}

impl Walk for Like {
    type At = Place;

    fn start(&self) -> Place {
        let rows = self.rows.iter().zip(0..).map(|(row, number)| row.begun(number, 0)).collect();
        Place { rows, read: 0, last: 0, letter: 0, missing: 0 }
    }

    fn step(&self, at: &Place, byte: u8) -> Option<Place> {
        let mut next = Place { rows: SmallVec::new(), ..*at };
        let unit = match (self.letters, byte) {
            (true, 0x80..) => {
                (next.letter, next.missing) = match byte {
                    0x80..=0xbf => (at.letter << 6 | u32::from(byte & 0x3f), at.missing.checked_sub(1)?),
                    0xc0..=0xdf => (u32::from(byte & 0x1f), 1),
                    0xe0..=0xef => (u32::from(byte & 0x0f), 2),
                    _ => (u32::from(byte & 0x07), 3),
                };
                next.letter
            }
            _ => u32::from(byte),
        };
        if next.missing > 0 {
            next.rows.clone_from(&at.rows);
            return Some(next);
        }
        let rows = at.rows.iter().filter_map(|row| self.next(row, at.read as usize, at.last, unit));
        next.rows = rows.collect();
        (next.read, next.last) = (at.read + 1, unit);
        (!next.rows.is_empty()).then_some(next)
    }

    fn is_wanted(&self, at: &Place) -> bool {
        at.missing == 0
            && at.rows.iter().any(|distance| {
                let Row { units, edits, .. } = &self.rows[distance.row as usize];
                let place = (units.len() + MOST_EDITS).checked_sub(at.read as usize);
                place.and_then(|place| distance.now.get(place)).is_some_and(|now| now <= edits)
            })
    }

    fn above(&self, at: &Place, byte: u8) -> Above {
        // No text has this byte, so if it leads on, it is by an edit that
        // any other could be.
        if self.letters || self.step(at, u8::MAX).is_some() {
            return Above::Any;
        }
        let read = at.read as usize;
        let near = |distance: &Distance| {
            let units = &self.rows[distance.row as usize].units;
            let end = units.len().min(read + MOST_EDITS + 1);
            units[read.saturating_sub(MOST_EDITS + 1).min(end)..end].iter()
        };
        let units = at.rows.iter().flat_map(near).filter_map(|unit| u8::try_from(*unit).ok());
        let next = units.filter(|unit| *unit > byte && self.step(at, *unit).is_some()).min();
        next.map_or(Above::None, Above::From)
    }

    /// As many units as are the same from the start.
    fn boost(&self, read: &[u8]) -> u32 {
        let same = |row: &Row| {
            row.units.iter().zip(read).take_while(|(unit, byte)| **unit == u32::from(**byte)).count()
        };
        self.rows.iter().map(same).max().unwrap_or(0) as u32
    }
}

#[cfg(test)]
mod tests {
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    use super::*;

    /// Edits from one row to another, where swapping two units that follow
    /// each other may be one.
    fn edits(a: &[u32], b: &[u32], swaps: bool) -> usize {
        let mut table = vec![vec![0; b.len() + 1]; a.len() + 1];
        for i in 0..=a.len() {
            for j in 0..=b.len() {
                table[i][j] = match (i, j) {
                    (0, n) | (n, 0) => n,
                    _ => {
                        let same = table[i - 1][j - 1] + usize::from(a[i - 1] != b[j - 1]);
                        let mut least = same.min(table[i - 1][j] + 1).min(table[i][j - 1] + 1);
                        if swaps && i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                            least = least.min(table[i - 2][j - 2] + 1);
                        }
                        least
                    }
                };
            }
        }
        table[a.len()][b.len()]
    }

    #[test]
    fn rows_are_near_as_the_edits_between_them_say() {
        let mut random = StdRng::seed_from_u64(3);
        let mut wanted = 0;
        for _ in 0..20_000 {
            let mut row = |most: usize| -> String {
                let length = random.random_range(0..=most);
                (0..length).map(|_| ['a', 'b', 'c', 'é', 'ê'][random.random_range(0..5)]).collect()
            };
            let (typed, others) = ([row(6), row(4)], row(7));
            let near = Near {
                edits: random.random_range(0..3),
                swaps: random.random(),
                least: random.random_range(0..5),
                fixed: random.random_range(0..3),
                letters: random.random(),
            };
            let units = |text: &str| -> Vec<u32> {
                match near.letters {
                    true => text.chars().map(u32::from).collect(),
                    false => text.bytes().map(u32::from).collect(),
                }
            };
            let is_near = |begun: &[u32]| {
                typed.iter().any(|typed| {
                    let typed = units(typed);
                    if typed.len() < near.least || typed.len() <= near.fixed {
                        return begun == typed;
                    }
                    let (same, rest) = typed.split_at(near.fixed);
                    let begun = begun.strip_prefix(same);
                    begun.is_some_and(|begun| edits(begun, rest, near.swaps) <= usize::from(near.edits))
                })
            };
            let like = Like::new(&typed, near);
            let mut at = Some(like.start());
            let mut read = Vec::new();
            for end in 0..=others.len() {
                if near.letters && !others.is_char_boundary(end) {
                    at = at.and_then(|at| like.step(&at, others.as_bytes()[end - 1]));
                    continue;
                }
                if end > 0 {
                    at = at.and_then(|at| like.step(&at, others.as_bytes()[end - 1]));
                    let last = match near.letters {
                        true => others[..end].chars().next_back().map(u32::from),
                        false => Some(u32::from(others.as_bytes()[end - 1])),
                    };
                    read.extend(last);
                }
                let expected = is_near(&read);
                wanted += usize::from(expected);
                if let Some(at) = &at {
                    let byte = random.random_range(0..=0xf4);
                    let next = (byte + 1..=0xf4).find(|byte| like.step(at, *byte).is_some());
                    match like.above(at, byte) {
                        Above::Any => {}
                        Above::From(least) => assert_eq!(Some(least), next, "{near:?} {typed:?} {read:?}"),
                        Above::None => assert_eq!(None, next, "{near:?} {typed:?} {read:?}"),
                    }
                }
                let found = at.as_ref().is_some_and(|at| like.is_wanted(at));
                assert_eq!(found, expected, "{near:?} {typed:?} {:?}", others.as_bytes().get(..end));
            }
        }
        assert!(wanted > 1000);
    }
}
