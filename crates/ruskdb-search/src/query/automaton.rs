//! State machines that read a word letter by letter and say whether it
//! matches a pattern. They can be combined in ways regular expressions
//! cannot: both of two, or anything but one.
//!
//! What building one may cost is counted as it is spent, so that no short
//! pattern can keep a core busy or fill the memory.

use std::collections::{BTreeMap, HashMap};
use std::hash::{Hash, Hasher};
use std::ops::Bound;
use std::sync::OnceLock;

use tantivy_fst::Automaton;

use super::sums::{Mark, mark};

/// Work allowed for each state that a request allows, as in Lucene.
const EFFORT_PER_STATE: u64 = 10;
/// The most states a pattern may have before repetitions are merged.
const MAX_PARTS: usize = 50_000;

const LAST: u32 = char::MAX as u32;
const DEAD: u32 = u32::MAX;
/// The word begins with what was looked for, however it goes on.
const FOUND: u32 = u32::MAX - 1;

/// A pattern as it is put together: from one state, several ways may be
/// open for the same letter.
#[derive(Clone, Debug, Default)]
pub(crate) struct Nfa {
    states: Vec<State>,
}

#[derive(Clone, Debug, Default)]
struct State {
    /// Where to go for a letter in a range.
    edges: Vec<(u32, u32, u32)>,
    /// Where one may go without reading anything.
    free: Vec<u32>,
}

/// A part of a pattern, from where it begins to where it is complete.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Part {
    from: u32,
    to: u32,
}

#[derive(Debug)]
pub(crate) struct TooComplex(pub String);

/// What may still be spent on one pattern.
pub(crate) struct Effort {
    states: u32,
    left: u64,
    spent: u64,
}

impl Effort {
    /// `states` is the `max_determinized_states` of a query.
    pub fn new(states: u32) -> Self {
        Self { states, left: u64::from(states) * EFFORT_PER_STATE, spent: 0 }
    }

    /// No more than `most`, whatever else is allowed.
    pub fn within(mut self, most: u64) -> Self {
        self.left = self.left.min(most);
        self
    }

    pub fn spent(&self) -> u64 {
        self.spent
    }

    fn spend(&mut self, amount: usize, nfa: &Nfa) -> Result<(), TooComplex> {
        match self.left.checked_sub(amount as u64) {
            Some(left) => {
                self.left = left;
                self.spent += amount as u64;
                Ok(())
            }
            None => {
                self.spent += self.left;
                let edges: usize = nfa.states.iter().map(|s| s.edges.len()).sum();
                Err(TooComplex(format!(
                    "Determinizing automaton with {} states and {edges} transitions would require more than {} \
                     effort.",
                    nfa.states.len(),
                    self.states
                )))
            }
        }
    }
}

impl Nfa {
    pub fn new() -> Self {
        Self::default()
    }

    fn state(&mut self) -> Result<u32, TooComplex> {
        if self.states.len() >= MAX_PARTS {
            return Err(TooComplex(format!("the pattern has more than {MAX_PARTS} parts once written out")));
        }
        self.states.push(State::default());
        Ok(self.states.len() as u32 - 1)
    }

    fn free(&mut self, from: u32, to: u32) {
        self.states[from as usize].free.push(to);
    }

    /// Matches the empty text.
    pub fn empty(&mut self) -> Result<Part, TooComplex> {
        let state = self.state()?;
        Ok(Part { from: state, to: state })
    }

    /// Matches nothing at all.
    pub fn never(&mut self) -> Result<Part, TooComplex> {
        Ok(Part { from: self.state()?, to: self.state()? })
    }

    /// One letter in any of the ranges.
    pub fn letter(&mut self, ranges: &[(u32, u32)]) -> Result<Part, TooComplex> {
        let part = self.never()?;
        let edges = ranges.iter().map(|(first, last)| (*first, *last, part.to));
        self.states[part.from as usize].edges.extend(edges);
        Ok(part)
    }

    pub fn any_letter(&mut self) -> Result<Part, TooComplex> {
        self.letter(&[(0, LAST)])
    }

    pub fn any_text(&mut self) -> Result<Part, TooComplex> {
        let part = self.empty()?;
        self.states[part.from as usize].edges.push((0, LAST, part.to));
        // One that loops must not be entered in the middle by a neighbour.
        let end = self.state()?;
        self.free(part.to, end);
        Ok(Part { from: part.from, to: end })
    }

    /// `text`, with either case of each letter if case does not count.
    pub fn text(&mut self, text: &str, any_case: bool) -> Result<Part, TooComplex> {
        let mut whole = self.empty()?;
        for letter in text.chars() {
            let next = self.state()?;
            let edges = cases(letter, any_case).into_iter().map(|(first, last)| (first, last, next));
            self.states[whole.to as usize].edges.extend(edges);
            whole.to = next;
        }
        Ok(whole)
    }

    pub fn then(&mut self, first: Part, second: Part) -> Part {
        self.free(first.to, second.from);
        Part { from: first.from, to: second.to }
    }

    pub fn either(&mut self, parts: &[Part]) -> Result<Part, TooComplex> {
        let whole = self.never()?;
        for part in parts {
            self.free(whole.from, part.from);
            self.free(part.to, whole.to);
        }
        Ok(whole)
    }

    /// `part` from `min` to `max` times, or without an upper limit.
    /// `again` makes another copy of it.
    pub fn repeat(
        &mut self,
        min: u32,
        max: Option<u32>,
        mut again: impl FnMut(&mut Self) -> Result<Part, TooComplex>,
    ) -> Result<Part, TooComplex> {
        let mut whole = self.empty()?;
        for _ in 0..min {
            let next = again(self)?;
            whole = self.then(whole, next);
        }
        let end = self.state()?;
        match max {
            None => {
                let (enter, body, leave) = (self.state()?, again(self)?, self.state()?);
                self.free(whole.to, enter);
                self.free(enter, body.from);
                self.free(body.to, enter);
                self.free(enter, leave);
                self.free(leave, end);
            }
            Some(max) => {
                // Every one of the optional ones leads straight to the end.
                self.free(whole.to, end);
                for _ in min..max {
                    let next = again(self)?;
                    whole = self.then(whole, next);
                    self.free(whole.to, end);
                }
            }
        }
        Ok(Part { from: whole.from, to: end })
    }

    /// Numbers from `low` to `high`, both as they are written. If they are
    /// equally long, so are the numbers; otherwise zeros before a number do
    /// not matter.
    pub fn numbers(&mut self, low: &str, high: &str) -> Result<Part, TooComplex> {
        let fixed = low.len() == high.len();
        let width = high.len().max(low.len());
        let (low, high) = (format!("{low:0>width$}"), format!("{high:0>width$}"));
        let (low, high) = if low <= high { (low, high) } else { (high, low) };
        self.numbers_between(low.as_bytes(), high.as_bytes(), fixed)
    }

    fn numbers_between(&mut self, low: &[u8], high: &[u8], fixed: bool) -> Result<Part, TooComplex> {
        // One state for each length that is read, for numbers so far equal
        // to the start of `low`, to that of `high`, to both, or neither.
        let end = self.state()?;
        let mut open: HashMap<(usize, bool, bool), u32> = HashMap::new();
        let mut zeros = Vec::new();
        let start = self.state()?;
        open.insert((0, true, true), start);
        let mut queue = vec![((0, true, true), start, true)];
        while let Some(((at, on_low, on_high), state, only_zeros)) = queue.pop() {
            if only_zeros {
                zeros.push(state);
            }
            if at == low.len() {
                self.free(state, end);
                continue;
            }
            let first = if on_low { low[at] } else { b'0' };
            let last = if on_high { high[at] } else { b'9' };
            for digit in first..=last {
                let next = (at + 1, on_low && digit == first, on_high && digit == last);
                let still_zeros = only_zeros && digit == b'0';
                let to = match open.get(&next) {
                    Some(to) if !still_zeros => *to,
                    _ => {
                        let to = self.state()?;
                        if !still_zeros {
                            open.insert(next, to);
                        }
                        queue.push((next, to, still_zeros));
                        to
                    }
                };
                self.states[state as usize].edges.push((digit.into(), digit.into(), to));
            }
        }
        if fixed {
            return Ok(Part { from: start, to: end });
        }
        let start = self.state()?;
        self.states[start as usize].edges.push((b'0'.into(), b'0'.into(), start));
        for state in zeros {
            self.free(start, state);
        }
        Ok(Part { from: start, to: end })
    }

    /// `text` with up to so many `edits`: a letter more, less or another, and
    /// if they count as one, two that have `swaps` places. So many letters at
    /// the start have to be the `same`.
    pub fn near(&mut self, text: &str, edits: u8, same: usize, swaps: bool) -> Result<Part, TooComplex> {
        let letters: Vec<u32> = text.chars().map(u32::from).collect();
        let (rows, end) = (usize::from(edits) + 1, self.state()?);
        let first = self.states.len();
        for _ in 0..(letters.len() + 1) * rows {
            self.state()?;
        }
        let state = |read: usize, edits: usize| (first + read * rows + edits) as u32;
        for read in 0..=letters.len() {
            for edits in 0..rows {
                let from = state(read, edits) as usize;
                let more = edits + 1 < rows && read >= same;
                if more {
                    self.states[from].edges.push((0, LAST, state(read, edits + 1)));
                }
                let Some(&letter) = letters.get(read) else {
                    self.states[from].free.push(end);
                    continue;
                };
                self.states[from].edges.push((letter, letter, state(read + 1, edits)));
                if !more {
                    continue;
                }
                self.states[from].edges.push((0, LAST, state(read + 1, edits + 1)));
                self.states[from].free.push(state(read + 1, edits + 1));
                if let (true, Some(&next)) = (swaps, letters.get(read + 1)) {
                    let between = self.state()?;
                    self.states[from].edges.push((next, next, between));
                    self.states[between as usize].edges.push((letter, letter, state(read + 2, edits + 1)));
                }
            }
        }
        Ok(Part { from: state(0, 0), to: end })
    }

    /// Texts on one side of `bound`, by the order of their letters.
    fn beyond(&mut self, bound: &str, is_included: bool, above: bool) -> Result<Part, TooComplex> {
        let rest = self.any_text()?;
        let start = self.state()?;
        let mut at = start;
        for letter in bound.chars().map(u32::from) {
            let next = self.state()?;
            let state = &mut self.states[at as usize];
            state.edges.push((letter, letter, next));
            match above {
                true if letter < LAST => state.edges.push((letter + 1, LAST, rest.from)),
                false if letter > 0 => state.edges.push((0, letter - 1, rest.from)),
                _ => {}
            }
            if !above {
                state.free.push(rest.to);
            }
            at = next;
        }
        if above {
            self.states[at as usize].edges.push((0, LAST, rest.from));
        }
        if is_included {
            self.free(at, rest.to);
        }
        Ok(Part { from: start, to: rest.to })
    }

    /// What both parts match.
    pub fn both(&mut self, a: Part, b: Part, effort: &mut Effort) -> Result<Part, TooComplex> {
        let (a, b) = (self.determinize(a, effort)?, self.determinize(b, effort)?);
        let mut ids: HashMap<(u32, u32), u32> = HashMap::from([((0, 0), 0)]);
        let mut pairs = vec![(0u32, 0u32)];
        let mut out = Dfa::default();
        let mut at = 0;
        while at < pairs.len() {
            let (left, right) = (&a.states[pairs[at].0 as usize], &b.states[pairs[at].1 as usize]);
            effort.spend(left.edges.len() + right.edges.len() + 1, self)?;
            let mut edges = Vec::new();
            let (mut i, mut j) = (0, 0);
            while let (Some(x), Some(y)) = (left.edges.get(i), right.edges.get(j)) {
                let (first, last) = (x.0.max(y.0), x.1.min(y.1));
                if first <= last {
                    let id = *ids.entry((x.2, y.2)).or_insert_with(|| {
                        pairs.push((x.2, y.2));
                        pairs.len() as u32 - 1
                    });
                    edges.push((first, last, id));
                }
                if x.1 <= y.1 { i += 1 } else { j += 1 }
            }
            out.states.push(Settled { accepts: left.accepts && right.accepts, edges });
            at += 1;
        }
        self.adopt(&out)
    }

    /// Everything `part` does not match.
    pub fn anything_but(&mut self, part: Part, effort: &mut Effort) -> Result<Part, TooComplex> {
        let mut dfa = self.determinize(part, effort)?;
        let rest = dfa.states.len() as u32;
        for state in &mut dfa.states {
            state.accepts = !state.accepts;
            let mut edges = Vec::with_capacity(state.edges.len() * 2 + 1);
            let mut next = 0;
            for &(first, last, to) in &state.edges {
                if first > next {
                    edges.push((next, first - 1, rest));
                }
                edges.push((first, last, to));
                next = last + 1;
            }
            if next <= LAST {
                edges.push((next, LAST, rest));
            }
            state.edges = edges;
        }
        dfa.states.push(Settled { accepts: true, edges: vec![(0, LAST, rest)] });
        self.adopt(&dfa)
    }

    fn adopt(&mut self, dfa: &Dfa) -> Result<Part, TooComplex> {
        let base = self.states.len() as u32;
        for _ in &dfa.states {
            self.state()?;
        }
        let end = self.state()?;
        for (n, state) in dfa.states.iter().enumerate() {
            let own = &mut self.states[base as usize + n];
            own.edges = state.edges.iter().map(|&(first, last, to)| (first, last, base + to)).collect();
            if state.accepts {
                own.free.push(end);
            }
        }
        Ok(Part { from: base, to: end })
    }

    /// Adds to `set` what can be reached from it without reading, and leaves
    /// out what is only passed through.
    fn reach(&self, set: &mut Vec<u32>, end: u32, seen: &mut [bool]) {
        for state in set.iter() {
            seen[*state as usize] = true;
        }
        let mut at = 0;
        while at < set.len() {
            for &next in &self.states[set[at] as usize].free {
                if !std::mem::replace(&mut seen[next as usize], true) {
                    set.push(next);
                }
            }
            at += 1;
        }
        for state in set.iter() {
            seen[*state as usize] = false;
        }
        set.retain(|state| *state == end || !self.states[*state as usize].edges.is_empty());
        set.sort_unstable();
    }

    fn determinize(&self, part: Part, effort: &mut Effort) -> Result<Dfa, TooComplex> {
        let mut seen = vec![false; self.states.len()];
        let mut start = vec![part.from];
        self.reach(&mut start, part.to, &mut seen);
        effort.spend(start.len(), self)?;
        let mut ids: HashMap<Vec<u32>, u32> = HashMap::from([(start.clone(), 0)]);
        let mut sets = vec![start];
        let mut out = Dfa::default();
        let mut at = 0;
        while at < sets.len() {
            let set = std::mem::take(&mut sets[at]);
            // Where ranges begin and end, and for which state.
            let mut changes: BTreeMap<u32, Vec<(u32, bool)>> = BTreeMap::new();
            for &(first, last, to) in set.iter().flat_map(|state| &self.states[*state as usize].edges) {
                changes.entry(first).or_default().push((to, true));
                changes.entry(last + 1).or_default().push((to, false));
            }
            let mut open: BTreeMap<u32, usize> = BTreeMap::new();
            let mut edges: Vec<(u32, u32, u32)> = Vec::new();
            let mut points = changes.into_iter().peekable();
            while let Some((from, changed)) = points.next() {
                for (to, begins) in changed {
                    let ways = open.entry(to).or_default();
                    *ways = if begins { *ways + 1 } else { *ways - 1 };
                }
                open.retain(|_, ways| *ways > 0);
                let Some((next, _)) = points.peek() else { break };
                if open.is_empty() {
                    continue;
                }
                let mut target: Vec<u32> = open.keys().copied().collect();
                self.reach(&mut target, part.to, &mut seen);
                effort.spend(target.len(), self)?;
                let id = match ids.get(&target) {
                    Some(id) => *id,
                    None => {
                        let id = sets.len() as u32;
                        ids.insert(target.clone(), id);
                        sets.push(target);
                        id
                    }
                };
                match edges.last_mut() {
                    Some(last) if last.2 == id && last.1 + 1 == from => last.1 = next - 1,
                    _ => edges.push((from, next - 1, id)),
                }
            }
            out.states.push(Settled { accepts: set.binary_search(&part.to).is_ok(), edges });
            at += 1;
        }
        Ok(out)
    }

    /// The machine for `part`, ready to read words.
    pub fn finish(&self, part: Part, effort: &mut Effort) -> Result<Matcher, TooComplex> {
        self.determinize(part, effort).map(|dfa| Matcher::new(&dfa))
    }
}

/// Both cases of a letter, if it has two and case does not count.
pub(crate) fn cases(letter: char, any_case: bool) -> Vec<(u32, u32)> {
    let one = |mut letters: Box<dyn Iterator<Item = char>>| match (letters.next(), letters.next()) {
        (Some(only), None) => only,
        _ => letter,
    };
    let other = match (any_case, letter.is_lowercase()) {
        (false, _) => letter,
        (true, true) => one(Box::new(letter.to_uppercase())),
        (true, false) => one(Box::new(letter.to_lowercase())),
    };
    let single = |c: char| (c as u32, c as u32);
    if other == letter { vec![single(letter)] } else { vec![single(letter), single(other)] }
}

/// A pattern with one way for each letter. The first state is where it
/// starts.
#[derive(Default)]
struct Dfa {
    states: Vec<Settled>,
}

struct Settled {
    accepts: bool,
    /// In order, without overlaps.
    edges: Vec<(u32, u32, u32)>,
}

/// Reads the bytes of a word. To be used with a dictionary of words, which
/// passes over all words that begin in a way that cannot match.
#[derive(Debug, PartialEq, Eq, Hash)]
pub(crate) struct Matcher {
    /// The pattern as it was written, to tell what it is.
    pub text: String,
    /// Where to go for each of the 128 letters of a single byte, by state.
    ascii: Vec<u32>,
    others: Vec<Vec<(u32, u32, u32)>>,
    accepts: Vec<bool>,
    /// States from which everything matches.
    always: Vec<bool>,
    /// The pattern is for the beginnings of words that have so many letters.
    beginnings: Option<(u16, u16)>,
    mark: Memo,
}

/// Worked out when it is asked for, and no part of what a matcher is.
#[derive(Debug, Default)]
struct Memo(OnceLock<Mark>);

impl PartialEq for Memo {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for Memo {}

impl Hash for Memo {
    fn hash<H: Hasher>(&self, _: &mut H) {}
}

impl Matcher {
    /// Matches words with a beginning of `min` to `max` letters that this
    /// matches.
    pub fn of_beginnings(self, min: usize, max: usize) -> Self {
        let most = |letters: usize| u16::try_from(letters).unwrap_or(u16::MAX);
        Self { beginnings: Some((most(min.max(1)), most(max))), mark: Memo::default(), ..self }
    }

    /// Stands for what it matches.
    pub fn mark(&self) -> Mark {
        let Self { ascii, others, accepts, always, beginnings, .. } = self;
        *self.mark.0.get_or_init(|| mark(&(ascii, others, accepts, always, beginnings)))
    }

    /// Whether words that match may begin with nearly any letter, so that a
    /// dictionary has to be read from one end to the other.
    pub fn begins_with_any(&self) -> bool {
        self.ascii.iter().take(128).filter(|to| **to != DEAD).count() > 16
    }

    pub fn called(self, text: impl Into<String>) -> Self {
        Self { text: text.into(), ..self }
    }

    fn new(dfa: &Dfa) -> Self {
        // States from which no match can be reached are as good as none.
        let mut sources: Vec<Vec<u32>> = vec![Vec::new(); dfa.states.len()];
        for (from, state) in dfa.states.iter().enumerate() {
            for (_, _, to) in &state.edges {
                sources[*to as usize].push(from as u32);
            }
        }
        let mut alive: Vec<bool> = dfa.states.iter().map(|s| s.accepts).collect();
        let mut queue: Vec<u32> = (0..alive.len() as u32).filter(|n| alive[*n as usize]).collect();
        while let Some(state) = queue.pop() {
            for &from in &sources[state as usize] {
                if !std::mem::replace(&mut alive[from as usize], true) {
                    queue.push(from);
                }
            }
        }
        let mut ascii = vec![DEAD; dfa.states.len() * 128];
        let mut others = Vec::with_capacity(dfa.states.len());
        for (n, state) in dfa.states.iter().enumerate() {
            let live = state.edges.iter().filter(|(_, _, to)| alive[*to as usize]);
            for &(first, last, to) in live.clone() {
                for letter in first..=last.min(127) {
                    ascii[n * 128 + letter as usize] = to;
                }
            }
            others.push(live.filter(|(_, last, _)| *last > 127).copied().collect());
        }
        let everything =
            |(n, state): (usize, &Settled)| state.accepts && state.edges[..] == [(0, LAST, n as u32)];
        Self {
            text: String::new(),
            ascii,
            others,
            accepts: dfa.states.iter().map(|s| s.accepts).collect(),
            always: dfa.states.iter().enumerate().map(everything).collect(),
            beginnings: None,
            mark: Memo::default(),
        }
    }

    pub fn matches(&self, word: &str) -> bool {
        let end = word.bytes().fold(self.start(), |at, byte| self.accept(&at, byte));
        self.is_match(&end)
    }
}

/// How far a [`Matcher`] is, possibly in the middle of a letter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct At {
    state: u32,
    letter: u32,
    missing: u8,
    /// How many letters there were, where that counts.
    letters: u16,
}

const NOWHERE: At = At { state: DEAD, letter: 0, missing: 0, letters: 0 };

impl Matcher {
    #[inline]
    fn step(&self, at: &At, byte: u8) -> At {
        if at.missing == 0 && byte < 128 {
            let state = self.ascii[at.state as usize * 128 + usize::from(byte)];
            return At { state, letter: 0, missing: 0, letters: at.letters };
        }
        let (letter, missing) = match (at.missing, byte) {
            (0, 0xc0..=0xdf) => (u32::from(byte & 0x1f), 1),
            (0, 0xe0..=0xef) => (u32::from(byte & 0x0f), 2),
            (0, 0xf0..=0xf7) => (u32::from(byte & 0x07), 3),
            (missing @ 1.., 0x80..=0xbf) => (at.letter << 6 | u32::from(byte & 0x3f), missing - 1),
            // Not text.
            _ => return NOWHERE,
        };
        if missing > 0 {
            return At { letter, missing, ..*at };
        }
        let edges = &self.others[at.state as usize];
        let found = edges.partition_point(|(_, last, _)| *last < letter);
        match edges.get(found) {
            Some((first, _, to)) if *first <= letter => At { state: *to, letter: 0, missing: 0, ..*at },
            _ => NOWHERE,
        }
    }
}

impl Automaton for Matcher {
    type State = At;

    fn start(&self) -> At {
        At { state: 0, letter: 0, missing: 0, letters: 0 }
    }

    fn is_match(&self, at: &At) -> bool {
        match at.state {
            FOUND => true,
            DEAD => false,
            state => at.missing == 0 && self.beginnings.is_none() && self.accepts[state as usize],
        }
    }

    fn can_match(&self, at: &At) -> bool {
        at.state != DEAD
    }

    fn will_always_match(&self, at: &At) -> bool {
        match at.state {
            FOUND => true,
            DEAD => false,
            state => at.missing == 0 && self.beginnings.is_none() && self.always[state as usize],
        }
    }

    #[inline]
    fn accept(&self, at: &At, byte: u8) -> At {
        if at.state >= FOUND {
            return *at;
        }
        let next = self.step(at, byte);
        match self.beginnings {
            Some((min, max)) if next.missing == 0 && next.state != DEAD => {
                let letters = at.letters + 1;
                match self.accepts[next.state as usize] {
                    true if (min..=max).contains(&letters) => At { state: FOUND, ..next },
                    _ if letters >= max => NOWHERE,
                    _ => At { letters, ..next },
                }
            }
            _ => next,
        }
    }
}

/// The words `texts`, and no others.
pub(crate) fn exactly(texts: &[&str], effort: &mut Effort) -> Result<Matcher, TooComplex> {
    let mut nfa = Nfa::new();
    let each = texts.iter().map(|text| nfa.text(text, false)).collect::<Result<Vec<_>, _>>()?;
    let whole = nfa.either(&each)?;
    let text = if texts.len() == 1 { texts.concat() } else { format!("({})", texts.join(" ")) };
    Ok(nfa.finish(whole, effort)?.called(text))
}

/// Words up to so many edits away from `text`, see [`Nfa::near`].
pub(crate) fn near(
    text: &str,
    edits: u8,
    same: usize,
    swaps: bool,
    effort: &mut Effort,
) -> Result<Matcher, TooComplex> {
    let mut nfa = Nfa::new();
    let whole = nfa.near(text, edits, same, swaps)?;
    Ok(nfa.finish(whole, effort)?.called(format!("{text}~{edits}")))
}

/// Words from one to another in the order of a dictionary.
pub(crate) fn between(
    lower: Bound<&str>,
    upper: Bound<&str>,
    effort: &mut Effort,
) -> Result<Matcher, TooComplex> {
    let mut nfa = Nfa::new();
    let mut side = |bound: Bound<&str>, above: bool| match bound {
        Bound::Included(text) => nfa.beyond(text, true, above),
        Bound::Excluded(text) => nfa.beyond(text, false, above),
        Bound::Unbounded => nfa.any_text(),
    };
    let (lower, upper) = (side(lower, true)?, side(upper, false)?);
    let whole = nfa.both(lower, upper, effort)?;
    nfa.finish(whole, effort)
}

/// Words that start with `text`.
pub(crate) fn prefix(text: &str, any_case: bool, effort: &mut Effort) -> Result<Matcher, TooComplex> {
    prefixes(&[text], any_case, effort)
}

/// Words that start with any of `texts`.
pub(crate) fn prefixes(texts: &[&str], any_case: bool, effort: &mut Effort) -> Result<Matcher, TooComplex> {
    let mut nfa = Nfa::new();
    let each = texts.iter().map(|text| nfa.text(text, any_case)).collect::<Result<Vec<_>, _>>()?;
    let start = nfa.either(&each)?;
    let rest = nfa.any_text()?;
    let whole = nfa.then(start, rest);
    let each: Vec<String> = texts.iter().map(|text| format!("{text}*")).collect();
    let text = if each.len() == 1 { each.concat() } else { format!("({})", each.join(" ")) };
    Ok(nfa.finish(whole, effort)?.called(text))
}

/// `text` in any case, after `before` just as it is. It may go on if
/// `is_beginning`.
pub(crate) fn any_case(
    before: &str,
    text: &str,
    is_beginning: bool,
    effort: &mut Effort,
) -> Result<Matcher, TooComplex> {
    let mut nfa = Nfa::new();
    let called = if is_beginning { format!("{before}{text}*") } else { format!("{before}{text}") };
    let (before, text) = (nfa.text(before, false)?, nfa.text(text, true)?);
    let mut whole = nfa.then(before, text);
    if is_beginning {
        let rest = nfa.any_text()?;
        whole = nfa.then(whole, rest);
    }
    Ok(nfa.finish(whole, effort)?.called(called))
}

/// `*` is any text, `?` any letter, and `\` makes the next letter literal.
pub(crate) fn wildcard(pattern: &str, any_case: bool, effort: &mut Effort) -> Result<Matcher, TooComplex> {
    let mut nfa = Nfa::new();
    let mut whole = nfa.empty()?;
    let mut letters = pattern.chars().peekable();
    while let Some(letter) = letters.next() {
        let next = match letter {
            '*' => {
                while letters.next_if_eq(&'*').is_some() {}
                nfa.any_text()?
            }
            '?' => nfa.any_letter()?,
            '\\' => nfa.letter(&cases(letters.next().unwrap_or('\\'), any_case))?,
            letter => nfa.letter(&cases(letter, any_case))?,
        };
        whole = nfa.then(whole, next);
    }
    Ok(nfa.finish(whole, effort)?.called(pattern))
}

/// Enough states for a text without any choices, however long.
pub(crate) fn states_of(text: &str) -> u32 {
    u32::try_from(text.len()).unwrap_or(u32::MAX).saturating_mul(2).saturating_add(DEFAULT_STATES)
}

/// What Elasticsearch allows a pattern if a request does not say.
pub(crate) const DEFAULT_STATES: u32 = 10_000;
/// What a request may ask for at most.
pub(crate) const MOST_STATES: u32 = 50_000;

#[cfg(test)]
mod tests {
    use super::*;

    fn wildcard(pattern: &str, any_case: bool) -> Result<Matcher, TooComplex> {
        super::wildcard(pattern, any_case, &mut Effort::new(DEFAULT_STATES))
    }

    fn prefix(text: &str, any_case: bool) -> Result<Matcher, TooComplex> {
        super::prefix(text, any_case, &mut Effort::new(states_of(text)))
    }

    #[test]
    fn wildcards() {
        let matches = |pattern: &str, word: &str| wildcard(pattern, false).unwrap().matches(word);
        for (pattern, word) in [
            ("a*", "a"),
            ("a*", "abc"),
            ("*c", "abc"),
            ("a?c", "aéc"),
            ("*b*", "abc"),
            ("**", ""),
            ("a\\*c", "a*c"),
            ("日*", "日本"),
            ("*本", "日本"),
            ("a\\", "a\\"),
            ("*a*b*c*", "xxaxxbxxcxx"),
        ] {
            assert!(matches(pattern, word), "{pattern} {word}");
        }
        for (pattern, word) in
            [("a*", "ba"), ("a?c", "ac"), ("a\\*c", "abc"), ("", "a"), ("?", ""), ("?", "日本")]
        {
            assert!(!matches(pattern, word), "{pattern} {word}");
        }
        assert!(wildcard("QU?ck*", true).unwrap().matches("quICKly"));
        assert!(any_case("", "É", false, &mut Effort::new(100)).unwrap().matches("é"));
        let begun = any_case("K\0", "ab", true, &mut Effort::new(100)).unwrap();
        for (word, fits) in [("K\0Abc", true), ("k\0abc", false), ("K\0a", false), ("K\0", false)] {
            assert_eq!(begun.matches(word), fits, "{word:?}");
        }
        assert!(prefix("QU", true).unwrap().matches("quick"));
        assert!(!prefix("QU", false).unwrap().matches("quick"));
    }

    #[test]
    fn beginnings_of_words() {
        let effort = || Effort::new(DEFAULT_STATES);
        let checks: [(Matcher, &[&str], &[&str]); 5] = [
            (exactly(&["bo", "é"], &mut effort()).unwrap(), &["bo", "boat"], &["b", "abo", "ém", "é"]),
            (super::prefix("b", false, &mut effort()).unwrap(), &["bo", "boat"], &["b", "ab"]),
            (super::wildcard("b*t", false, &mut effort()).unwrap(), &["boats", "bité"], &["b", "boast"]),
            (super::wildcard("日??", false, &mut effort()).unwrap(), &["日本語", "日本語学"], &["日本"]),
            // With more letters than any beginning has.
            (exactly(&["boats"], &mut effort()).unwrap(), &[], &["boat", "boats", "boatsman"]),
        ];
        for (matcher, fit, others) in checks {
            let matcher = matcher.of_beginnings(2, 4);
            for word in fit {
                assert!(matcher.matches(word), "{} {word}", matcher.text);
            }
            for word in others {
                assert!(!matcher.matches(word), "{} {word}", matcher.text);
            }
        }
    }

    /// The same words as when the distance to each is worked out.
    #[test]
    fn words_near_a_word() {
        let mut words = vec![String::new()];
        for from in 0..364 {
            let longer = ['a', 'b', 'é'].map(|letter| format!("{}{letter}", words[from]));
            words.extend(longer);
        }
        for (text, edits) in [("abé", 0), ("abé", 1), ("aab", 2), ("bababb", 2), ("", 1)] {
            for (same, swaps) in [(0, true), (0, false), (2, true)] {
                let matcher = near(text, edits, same, swaps, &mut Effort::new(DEFAULT_STATES)).unwrap();
                for word in &words {
                    let alike = text.chars().take(same).eq(word.chars().take(same));
                    let fits = alike && crate::fuzzy::is_near(text, word, usize::from(edits), swaps);
                    assert_eq!(matcher.matches(word), fits, "{text}~{edits} {word} {same} {swaps}");
                }
            }
        }
    }

    #[test]
    fn words_between_others() {
        let ends = [Bound::Unbounded, Bound::Included("ab"), Bound::Excluded("ab"), Bound::Included("é")];
        for (lower, upper) in ends.iter().flat_map(|lower| ends.iter().map(move |upper| (*lower, *upper))) {
            let matcher = between(lower, upper, &mut Effort::new(DEFAULT_STATES)).unwrap();
            for word in ["", "a", "ab", "aba", "ac", "b", "z", "é", "éa", "ê"] {
                let fits = std::ops::RangeBounds::<str>::contains(&(lower, upper), word);
                assert_eq!(matcher.matches(word), fits, "{lower:?} {upper:?} {word}");
            }
        }
    }

    /// The number of states can double with each letter; the effort is what
    /// stops that.
    #[test]
    fn effort_is_limited() {
        let started = std::time::Instant::now();
        for pattern in ["*a????????????????????", &"*a?".repeat(3000), &"?*".repeat(20_000)] {
            let _ = wildcard(pattern, false);
        }
        assert!(wildcard("*a????????????????????", false).is_err());
        assert!(wildcard(&"*ab".repeat(100), false).is_ok());
        assert!(prefix(&"x".repeat(30_000), true).is_ok());
        assert!(started.elapsed() < std::time::Duration::from_secs(20), "{:?}", started.elapsed());
    }
}
