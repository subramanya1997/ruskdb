//! Finds in the words of a document what a query looks for.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::ops::RangeBounds;

use ruskdb_common::Result;

use super::{Budget, Few, Holds, How, Leaf, Looks, Mark, Node, Several, Sought, Test, Together};
use crate::fuzzy::{Near, edit_distance};
use crate::leaf::err;
use crate::query::Span;
use crate::query::intervals::Intervals;
use crate::query::phrases::{Loose, each_exact, few_repeats};
use crate::query::positions::Wanted;
use crate::query::stretches::Stretch;

pub(super) struct Finding<'a, 'h> {
    sought: &'a Sought,
    words: &'a [Span],
    /// The numbers of words that are looked for as they are, and where in
    /// `words` they are.
    exact: Few<(u32, u32)>,
    budget: &'h Budget,
    holds: &'h mut Holds<'h>,
    pub marks: Few<Mark>,
    /// Keys of words found by a pattern.
    pub names: HashMap<&'a str, u32>,
    pub weights: Few<f32>,
    pub phrases: Vec<Together>,
}

impl<'a, 'h> Finding<'a, 'h> {
    pub fn new(sought: &'a Sought, words: &'a [Span], budget: &'h Budget, holds: &'h mut Holds<'h>) -> Self {
        let numbered = words.iter().zip(0..);
        let mut exact: Few<(u32, u32)> =
            numbered.filter_map(|(word, n)| Some((sought.numbers.get(&word.text)?, n))).collect();
        exact.sort_unstable();
        Self {
            sought,
            words,
            exact,
            budget,
            holds,
            marks: Few::new(),
            names: HashMap::new(),
            weights: sought.word_weights.iter().chain(&sought.leaf_weights).copied().collect(),
            phrases: Vec::new(),
        }
    }

    /// Marks what matches if the clause does as a whole, and says if so. If
    /// that is not `needed`, only marks count.
    pub fn look(&mut self, node: &Node, needed: bool) -> Result<bool> {
        let several = match node {
            Node::Always => return Ok(true),
            Node::Never => return Ok(false),
            Node::Elsewhere(query) => return if needed { (self.holds)(query) } else { Ok(false) },
            Node::Leaf(leaf) => return self.leaf(leaf),
            Node::Several(several) => several,
        };
        let before = self.marks.len();
        let holds = self.several(several, needed)?;
        if !holds {
            self.marks.truncate(before);
        }
        Ok(holds)
    }

    fn several(&mut self, clauses: &Several, needed: bool) -> Result<bool> {
        let before = self.marks.len();
        for node in &clauses.all {
            if !self.look(node, true)? {
                return Ok(false);
            }
        }
        let mut matching = 0;
        let mut words: Few<Mark> = Few::new();
        for node in &clauses.any {
            let own = self.marks.len();
            matching += usize::from(self.look(node, clauses.least > 0)?);
            if clauses.is_mixed && node.is_of_words() {
                words.extend(self.marks.drain(own..));
            }
        }
        if clauses.is_mixed {
            words.sort_unstable();
            words.dedup();
            self.marks.extend(words);
        }
        if clauses.known {
            return Ok(true);
        }
        if !needed && self.marks.len() == before {
            return Ok(false);
        }
        for query in &clauses.or {
            if matching >= clauses.least {
                break;
            }
            matching += usize::from((self.holds)(query)?);
        }
        if matching < clauses.least {
            return Ok(false);
        }
        for query in &clauses.also {
            if !(self.holds)(query)? {
                return Ok(false);
            }
        }
        for query in &clauses.not {
            if (self.holds)(query)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub fn look_everywhere(&mut self, node: &Node) -> Result<()> {
        let mut leaves = Vec::new();
        node.leaves(&mut leaves);
        leaves.into_iter().try_for_each(|leaf| self.leaf(leaf).map(drop))
    }

    fn add(&mut self, word: u32, key: u32) {
        let range = &self.words[word as usize].range;
        self.marks.push(Mark { start: range.start, end: range.end, key });
    }

    /// The key of a word that counts by itself.
    fn key_of(&mut self, word: u32, weight: f32) -> u32 {
        let text = self.words[word as usize].text.as_str();
        if let Some(number) = self.sought.numbers.get(text) {
            return number;
        }
        *self.names.entry(text).or_insert_with(|| {
            self.weights.push(weight);
            self.weights.len() as u32 - 1
        })
    }

    fn leaf(&mut self, leaf: &Leaf) -> Result<bool> {
        let weight = self.sought.leaf_weights[leaf.number as usize];
        let key = self.sought.numbers.list.len() as u32 + leaf.number;
        let before = self.marks.len();
        match &leaf.looks {
            Looks::Word(Test::Is(number)) => {
                for n in self.range(*number) {
                    self.add(self.exact[n].1, *number);
                }
            }
            Looks::Word(test) => {
                let one_by_one = match (self.sought.how, test) {
                    (How::Whole, Test::Near(near)) => !near.is_prefix(),
                    (how, _) => how == How::Words,
                };
                for word in self.places(test) {
                    let likeness = match (self.sought.how, test) {
                        (How::Words, Test::Near(near)) => likeness(near, &self.words[word as usize].text),
                        _ => 1.0,
                    };
                    if likeness > 0.0 {
                        let key = if one_by_one { self.key_of(word, weight * likeness) } else { key };
                        self.add(word, key);
                    }
                }
            }
            Looks::Phrase(places, slop) => self.phrase(places, *slop, key, weight)?,
            Looks::Intervals(intervals) => self.intervals(intervals, weight)?,
        }
        Ok(self.marks.len() > before)
    }

    fn range(&self, number: u32) -> std::ops::Range<usize> {
        let start = self.exact.partition_point(|(n, _)| *n < number);
        let length = self.exact[start..].iter().take_while(|(n, _)| *n == number).count();
        start..start + length
    }

    /// Which words pass a test.
    pub fn places(&self, test: &Test) -> Vec<u32> {
        let like = |passes: &dyn Fn(&str) -> bool| {
            self.words.iter().zip(0..).filter(|(word, _)| passes(&word.text)).map(|(_, n)| n).collect()
        };
        match test {
            Test::Is(number) => self.exact[self.range(*number)].iter().map(|(_, word)| *word).collect(),
            Test::AnyOf(numbers) => {
                let found = self.exact.iter().filter(|(number, _)| numbers.contains(number));
                let mut found: Vec<u32> = found.map(|(_, word)| *word).collect();
                found.sort_unstable();
                found
            }
            Test::Like(matcher) => like(&|word| matcher.matches(word)),
            Test::Near(near) => like(&|word| near.takes(word)),
            Test::Between(lower, upper) => {
                let ends = (lower.as_ref().map(String::as_str), upper.as_ref().map(String::as_str));
                like(&|word| RangeBounds::<str>::contains(&ends, word))
            }
        }
    }

    fn position(&self, word: u32) -> u32 {
        self.words[word as usize].position as u32
    }

    fn positions(&self, words: &[u32]) -> Vec<u32> {
        words.iter().map(|word| self.position(*word)).collect()
    }

    fn phrase(&mut self, places: &[(i64, Test)], slop: i64, key: u32, weight: f32) -> Result<()> {
        // The same words are read once, however many places they have.
        let mut known: HashMap<u32, usize> = HashMap::new();
        let mut found: Vec<Vec<u32>> = Vec::new();
        let mut of = Vec::with_capacity(places.len());
        for (_, test) in places {
            let at = match test {
                Test::Is(number) => *known.entry(*number).or_insert(found.len()),
                _ => found.len(),
            };
            if at == found.len() {
                found.push(self.places(test));
            }
            if found[at].is_empty() {
                return Ok(());
            }
            of.push(at);
        }
        self.budget.charge(of.iter().map(|at| found[*at].len() as u64).sum())?;
        let positions: Vec<Vec<u32>> = found.iter().map(|words| self.positions(words)).collect();
        let offsets: Vec<i64> = places.iter().map(|(offset, _)| *offset).collect();
        // Parts of one word may be in one place, and in any order.
        let ends = |first: u32, last: u32| {
            let (first, last) = (&self.words[first as usize].range, &self.words[last as usize].range);
            (first.start.min(last.start), first.end.max(last.end))
        };
        let mut marks: Vec<(usize, usize)> = Vec::new();
        let mut single: Vec<u32> = Vec::new();
        let mut stretches: Vec<(u32, u32)> = Vec::new();
        match (self.sought.how, slop) {
            (How::Whole, 0) => each_exact(&positions, &of, &offsets, |at| {
                let last = of.len() - 1;
                marks.push(ends(found[of[0]][at[0]], found[of[last]][at[last]]));
                true
            }),
            (How::Whole, slop) => {
                let sets: Vec<&[u32]> = of.iter().map(|at| &found[*at][..]).collect();
                let groups = few_repeats(&sets).map_err(err)?;
                let mut loose = Loose::new(offsets, of.clone(), groups, slop);
                loose.each_match(&positions, |all, _, (first, taken)| {
                    let first = (first, taken - 1);
                    let others = all.standing().enumerate().filter(|(place, _)| *place != first.0);
                    let words = std::iter::once(first).chain(others).map(|(place, n)| found[of[place]][n]);
                    let each: Vec<(usize, usize)> = words.map(|word| ends(word, word)).collect();
                    let start = each.iter().map(|(start, _)| *start).min().unwrap_or(0);
                    marks.push((start, each.iter().map(|(_, end)| *end).max().unwrap_or(0)));
                    true
                });
            }
            (_, 0) => each_exact(&positions, &of, &offsets, |at| {
                single.extend(at.iter().zip(&of).map(|(n, of)| found[*of][*n]));
                let last = of.len() - 1;
                stretches.push((positions[of[0]][at[0]], positions[of[last]][at[last]]));
                true
            }),
            (_, slop) => {
                let near = near(&of.iter().map(|at| &positions[*at][..]).collect::<Vec<_>>(), slop);
                single.extend(within(found.iter().flatten().copied(), |word| self.position(word), &near));
                stretches = near;
            }
        }
        if self.sought.how == How::Words && !stretches.is_empty() {
            let mut words: Vec<u32> = found.concat();
            words.sort_unstable();
            stretches.sort_unstable();
            self.phrases.push(Together { words, stretches });
        }
        self.marks.extend(marks.into_iter().map(|(start, end)| Mark { start, end, key }));
        self.add_words(single, weight);
        Ok(())
    }

    fn add_words(&mut self, mut words: Vec<u32>, weight: f32) {
        words.sort_unstable();
        words.dedup();
        for word in words {
            let key = self.key_of(word, weight);
            self.add(word, key);
        }
    }

    fn intervals(&mut self, intervals: &Intervals, weight: f32) -> Result<()> {
        let mut words: Vec<u32> = Vec::new();
        intervals.each_word(false, &mut |wanted| words.extend(self.wanted(wanted)));
        words.sort_unstable();
        words.dedup();
        if self.sought.how != How::Whole && !intervals.is_phrase() {
            self.add_words(words, weight);
            return Ok(());
        }
        let mut stretches = |wanted: &Wanted| {
            let mut places = self.positions(&self.wanted(wanted));
            places.dedup();
            places.into_iter().map(|place| Stretch::new(place, place + 1)).collect()
        };
        let found = intervals.stretches(&mut stretches).map_err(err)?;
        let beyond = intervals.beyond();
        let found: Vec<(u32, u32)> = found.iter().map(|one| (one.start, one.end - 1 + beyond)).collect();
        if self.sought.how != How::Whole {
            let inside = within(words.into_iter(), |word| self.position(word), &found).collect();
            self.add_words(inside, weight);
            return Ok(());
        }
        // A word counts for each stretch that it is in.
        for (start, end) in found {
            let first = words.partition_point(|word| self.position(*word) < start);
            let count = words[first..].iter().take_while(|word| self.position(**word) <= end).count();
            self.budget.charge(count as u64)?;
            for word in &words[first..first + count] {
                let key = self.key_of(*word, weight);
                self.add(*word, key);
            }
        }
        Ok(())
    }

    /// The places of words that were numbered when this was made.
    fn wanted(&self, words: &Wanted) -> Vec<u32> {
        match words {
            Wanted::These(terms) => {
                let numbers = terms.iter().filter_map(|term| self.sought.numbers.get(term.value().as_str()?));
                self.places(&Test::AnyOf(numbers.collect()))
            }
            Wanted::Like { matcher, .. } | Wanted::Every { matcher, .. } => {
                self.places(&Test::Like(matcher.clone()))
            }
            Wanted::Near(near) => self.places(&Test::Near(near.clone())),
            Wanted::Between { lower, upper, .. } => self.places(&Test::Between(lower.clone(), upper.clone())),
        }
    }
}

/// How much a word is like the one it stands for, from 0 to 1.
fn likeness(near: &Near, word: &str) -> f32 {
    let value = near.term.value();
    let typed = value.as_str().unwrap_or_default();
    if near.is_prefix() || typed == word {
        return 1.0;
    }
    let letters = typed.chars().count().min(word.chars().count());
    // A few letters more or less are nothing to such a word.
    if letters > 200 {
        return 1.0;
    }
    1.0 - edit_distance(typed, word) as f32 / letters.max(1) as f32
}

/// Those of some words that stand in one of these stretches, both ends of
/// which belong to it.
fn within<'a>(
    words: impl Iterator<Item = u32> + 'a,
    position: impl Fn(u32) -> u32 + 'a,
    stretches: &[(u32, u32)],
) -> impl Iterator<Item = u32> + 'a {
    let mut sorted = stretches.to_vec();
    sorted.sort_unstable();
    let mut apart: Vec<(u32, u32)> = Vec::with_capacity(sorted.len());
    for (start, end) in sorted {
        match apart.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => apart.push((start, end)),
        }
    }
    words.filter(move |word| {
        let position = position(*word);
        let next = apart.partition_point(|(_, end)| *end < position);
        apart.get(next).is_some_and(|(start, _)| *start <= position)
    })
}

/// Where one word of each kind stand with at most `slop` places between
/// them, in any order.
fn near(positions: &[&[u32]], slop: i64) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    let mut last = positions.iter().map(|places| places[0]).max().unwrap_or(0);
    let mut ahead: BinaryHeap<Reverse<(u32, usize, usize)>> =
        positions.iter().enumerate().map(|(kind, places)| Reverse((places[0], kind, 0))).collect();
    while let Some(Reverse((first, kind, n))) = ahead.pop() {
        if i64::from(last) + 1 - i64::from(first) - positions.len() as i64 <= slop {
            out.push((first, last));
        }
        let Some(next) = positions[kind].get(n + 1) else { break };
        last = last.max(*next);
        ahead.push(Reverse((*next, kind, n + 1)));
    }
    out
}

#[cfg(test)]
mod tests {
    use tantivy::Term;
    use tantivy::schema::Field;

    use super::*;
    use crate::fuzzy::Reach;

    #[test]
    fn words_that_stand_near_each_other() {
        // One word at 0 and 7, the other at 2, 5 and 9.
        let both: [&[u32]; 2] = [&[0, 7], &[2, 5, 9]];
        assert_eq!(near(&both, 0), []);
        assert_eq!(near(&both, 1), [(0, 2), (5, 7), (7, 9)]);
        assert_eq!(near(&[&[1], &[1], &[3]], 0), [(1, 3)]);
        assert_eq!(near(&[&[4, 6]], 0), [(4, 4), (6, 6)]);
    }

    #[test]
    fn words_in_stretches_that_overlap() {
        let found = |stretches: &[(u32, u32)]| within(0..12, |word| word, stretches).collect::<Vec<_>>();
        assert_eq!(found(&[(7, 9), (0, 2), (2, 3)]), [0, 1, 2, 3, 7, 8, 9]);
        assert!(found(&[]).is_empty());
    }

    #[test]
    fn how_like_a_word_another_is() {
        let typed = |word: &str| {
            let term = Term::from_field_text(Field::from_field_id(0), word);
            Near { term, reach: Reach::edits(2) }
        };
        assert_eq!(likeness(&typed("quick"), "quick"), 1.0);
        assert_eq!(likeness(&typed("quack"), "quick"), 0.8);
        assert_eq!(likeness(&typed("foy"), "of"), 0.0);
        assert_eq!(likeness(&typed(&"a".repeat(30_000)), &"a".repeat(29_999)), 1.0);
    }
}
