//! A matcher that tries one way after the other, for expressions that look
//! around or refer back. It counts its steps, so that no expression can keep
//! a thread for long.

use std::sync::Arc;

use regex_syntax::hir::{ClassUnicode, ClassUnicodeRange};

use crate::syntax::{Assert, Flavour, Greed, Node, Parsed};

/// Operations a compiled expression may have.
const LONGEST: usize = 200_000;
/// Steps in which one is compiled. Repetitions of nothing add no operations.
const MOST_WORK: usize = 1_000_000;
/// Things to come back to that may be remembered at once.
const MOST_WAYS: usize = 1 << 20;

#[derive(Debug)]
enum Op {
    Char(char),
    Class(usize),
    Assert(Assert),
    /// Goes on at the first, and comes back for the second.
    Split(usize, usize),
    Jump(usize),
    /// Remembers the place in a slot.
    Save(usize),
    /// Leaves the loop if nothing was matched since the slot was saved.
    Moved(usize),
    Back(usize),
    /// Runs what follows up to `Done` by itself, then goes on at the target.
    Atomic(usize),
    Look {
        /// The least and the most characters it looks back over.
        behind: Option<(usize, usize)>,
        wanted: bool,
        then: usize,
    },
    /// Fits only where a look behind has to end.
    Here,
    Done,
}

/// An expression compiled for this matcher.
#[derive(Debug)]
pub(crate) struct Program {
    ops: Vec<Op>,
    classes: Vec<Arc<ClassUnicode>>,
    /// How many ranges they have, those that several share counted once.
    ranges: usize,
    /// Two for each group, and those of the loops.
    slots: usize,
    groups: usize,
    unicode_words: bool,
}

/// An expression took more steps than it may.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TooManySteps;

/// Where the groups of a match begin and end. The first is the whole.
pub type Places = Vec<Option<(usize, usize)>>;

impl Program {
    /// Bytes it takes, roughly.
    pub fn room(&self) -> usize {
        self.ops.len() * size_of::<Op>()
            + self.classes.len() * size_of::<Arc<ClassUnicode>>()
            + self.ranges * size_of::<ClassUnicodeRange>()
    }

    pub fn new(parsed: &Parsed, flavour: Flavour) -> Result<Program, String> {
        let groups = parsed.groups.len();
        let mut program = Program {
            ops: Vec::new(),
            classes: Vec::new(),
            ranges: parsed.ranges,
            slots: groups * 2,
            groups,
            unicode_words: flavour == Flavour::Ruby,
        };
        program.add(&parsed.node, &mut 0)?;
        program.op(Op::Done)?;
        Ok(program)
    }

    fn op(&mut self, op: Op) -> Result<usize, String> {
        if self.ops.len() >= LONGEST {
            return Err("the expression is too large".to_string());
        }
        self.ops.push(op);
        Ok(self.ops.len() - 1)
    }

    fn add(&mut self, node: &Node, work: &mut usize) -> Result<(), String> {
        *work += 1;
        if *work > MOST_WORK {
            return Err("the expression is too large".to_string());
        }
        match node {
            Node::Empty => {}
            Node::Char(c) => drop(self.op(Op::Char(*c))?),
            Node::Class(class) => {
                self.classes.push(class.clone());
                self.op(Op::Class(self.classes.len() - 1))?;
            }
            Node::Assert(assert) => drop(self.op(Op::Assert(*assert))?),
            Node::Back(group) => drop(self.op(Op::Back(*group))?),
            Node::All(nodes) => nodes.iter().try_for_each(|node| self.add(node, work))?,
            Node::Any(nodes) => {
                let mut ends = Vec::new();
                for (i, node) in nodes.iter().enumerate() {
                    if i + 1 == nodes.len() {
                        self.add(node, work)?;
                        break;
                    }
                    let split = self.op(Op::Split(0, 0))?;
                    self.add(node, work)?;
                    ends.push(self.op(Op::Jump(0))?);
                    self.ops[split] = Op::Split(split + 1, self.ops.len());
                }
                let end = self.ops.len();
                ends.into_iter().for_each(|at| self.ops[at] = Op::Jump(end));
            }
            Node::Group(number, node) => {
                self.op(Op::Save(number * 2))?;
                self.add(node, work)?;
                self.op(Op::Save(number * 2 + 1))?;
            }
            Node::Atomic(node) => {
                let begin = self.op(Op::Done)?;
                self.add(node, work)?;
                self.op(Op::Done)?;
                self.ops[begin] = Op::Atomic(self.ops.len());
            }
            Node::Look { behind, wanted, node } => {
                let behind = match behind {
                    true => {
                        let (least, most) = width(node, work);
                        Some((least, most.unwrap_or(usize::MAX)))
                    }
                    false => None,
                };
                let begin = self.op(Op::Done)?;
                self.add(node, work)?;
                if behind.is_some() {
                    self.op(Op::Here)?;
                }
                self.op(Op::Done)?;
                self.ops[begin] = Op::Look { behind, wanted: *wanted, then: self.ops.len() };
            }
            Node::Repeat { node, min, max, greed: Greed::Possessive } => {
                let begin = self.op(Op::Done)?;
                self.repeat(node, *min, *max, Greed::Greedy, work)?;
                self.op(Op::Done)?;
                self.ops[begin] = Op::Atomic(self.ops.len());
            }
            Node::Repeat { node, min, max, greed } => self.repeat(node, *min, *max, *greed, work)?,
        }
        Ok(())
    }

    fn repeat(
        &mut self,
        node: &Node,
        min: u32,
        max: Option<u32>,
        greed: Greed,
        work: &mut usize,
    ) -> Result<(), String> {
        for _ in 0..min {
            self.add(node, work)?;
        }
        let split = |first, second| match greed {
            Greed::Lazy => Op::Split(second, first),
            _ => Op::Split(first, second),
        };
        let Some(max) = max else {
            // A loop around something that can be empty must not go on
            // forever.
            let guard = (width(node, work).0 == 0).then(|| {
                self.slots += 1;
                self.slots - 1
            });
            let begin = self.op(Op::Done)?;
            if let Some(slot) = guard {
                self.op(Op::Save(slot))?;
            }
            self.add(node, work)?;
            if let Some(slot) = guard {
                self.op(Op::Moved(slot))?;
            }
            self.op(Op::Jump(begin))?;
            self.ops[begin] = split(begin + 1, self.ops.len());
            return Ok(());
        };
        let mut splits = Vec::new();
        for _ in min..max {
            splits.push(self.op(Op::Done)?);
            self.add(node, work)?;
        }
        let end = self.ops.len();
        splits.into_iter().for_each(|at| self.ops[at] = split(at + 1, end));
        Ok(())
    }

    /// The first match at or after a place, which is where a character
    /// begins. Takes what it uses from the steps.
    pub fn find(&self, text: &str, from: usize, steps: &mut u64) -> Result<Option<Places>, TooManySteps> {
        *steps = steps.checked_sub(self.slots as u64 / 4).ok_or(TooManySteps)?;
        let slots = vec![None; self.slots];
        let mut run = Run { program: self, text, slots, ways: Vec::new(), here: 0, steps };
        let mut start = from;
        loop {
            if let Some(end) = run.at(0, start)? {
                let mut places: Places = Vec::with_capacity(self.groups);
                places.push(Some((start, end)));
                let groups = run.slots[..self.groups * 2].chunks(2).skip(1);
                places.extend(groups.map(|slots| Some((slots[0]?, slots[1]?))));
                return Ok(Some(places));
            }
            let Some(c) = text[start..].chars().next() else { return Ok(None) };
            start += c.len_utf8();
        }
    }
}

/// The least and the most characters something matches, or none if there is
/// no bound.
fn width(node: &Node, work: &mut usize) -> (usize, Option<usize>) {
    *work += 1;
    match node {
        Node::Char(_) | Node::Class(_) => (1, Some(1)),
        Node::Empty | Node::Assert(_) | Node::Look { .. } => (0, Some(0)),
        Node::Back(_) => (0, None),
        Node::All(nodes) => {
            nodes.iter().map(|node| width(node, work)).fold((0, Some(0)), |(least, most), (l, m)| {
                (least.saturating_add(l), most.zip(m).map(|(a, b)| a.saturating_add(b)))
            })
        }
        Node::Any(nodes) => {
            let widths = nodes.iter().map(|node| width(node, work));
            let joined =
                widths.reduce(|(least, most), (l, m)| (least.min(l), most.zip(m).map(|(a, b)| a.max(b))));
            joined.unwrap_or((0, Some(0)))
        }
        Node::Group(_, node) | Node::Atomic(node) => width(node, work),
        Node::Repeat { node, min, max, .. } => {
            let (least, most) = width(node, work);
            let most = most.and_then(|most| match (most, max) {
                (0, _) => Some(0),
                (_, None) => None,
                (most, Some(max)) => Some(most.saturating_mul(*max as usize)),
            });
            (least.saturating_mul(*min as usize), most)
        }
    }
}

enum Way {
    /// Another way to go on.
    On { op: usize, at: usize },
    /// A slot to be put back first.
    Slot { slot: usize, old: Option<usize> },
}

struct Run<'a> {
    program: &'a Program,
    text: &'a str,
    slots: Vec<Option<usize>>,
    ways: Vec<Way>,
    /// Where the innermost look behind has to end.
    here: usize,
    steps: &'a mut u64,
}

impl Run<'_> {
    /// Runs until `Done` and returns the place it got to. Calls itself for
    /// each group within a group that is atomic or looks around, whose number
    /// the parser bounds.
    fn at(&mut self, mut op: usize, mut at: usize) -> Result<Option<usize>, TooManySteps> {
        let base = self.ways.len();
        loop {
            *self.steps = self.steps.checked_sub(1).ok_or(TooManySteps)?;
            let program = self.program;
            let next = || self.text[at..].chars().next();
            let fits = match &program.ops[op] {
                Op::Done => {
                    // What is left to try no longer counts, but slots do.
                    let mut kept = base;
                    for i in base..self.ways.len() {
                        if matches!(self.ways[i], Way::Slot { .. }) {
                            self.ways.swap(kept, i);
                            kept += 1;
                        }
                    }
                    self.ways.truncate(kept);
                    return Ok(Some(at));
                }
                Op::Char(wanted) => match next() {
                    Some(c) if c == *wanted => {
                        at += c.len_utf8();
                        true
                    }
                    _ => false,
                },
                Op::Class(class) => match next() {
                    Some(c) if contains(&program.classes[*class], c) => {
                        at += c.len_utf8();
                        true
                    }
                    _ => false,
                },
                Op::Assert(assert) => self.holds(*assert, at),
                Op::Here => at == self.here,
                Op::Split(first, second) => {
                    if self.ways.len() >= MOST_WAYS {
                        return Err(TooManySteps);
                    }
                    self.ways.push(Way::On { op: *second, at });
                    op = *first;
                    continue;
                }
                Op::Jump(to) => {
                    op = *to;
                    continue;
                }
                Op::Save(slot) => {
                    self.ways.push(Way::Slot { slot: *slot, old: self.slots[*slot] });
                    self.slots[*slot] = Some(at);
                    true
                }
                Op::Moved(slot) => {
                    if self.slots[*slot] == Some(at) {
                        // Past the jump back to the beginning.
                        op += 2;
                        continue;
                    }
                    true
                }
                Op::Back(group) => match (self.slots[group * 2], self.slots[group * 2 + 1]) {
                    (Some(from), Some(to)) if from <= to => {
                        let seen = &self.text[from..to];
                        *self.steps = self.steps.saturating_sub(seen.len() as u64 / 16);
                        let same = self.text[at..].starts_with(seen);
                        at += if same { seen.len() } else { 0 };
                        same
                    }
                    _ => false,
                },
                Op::Atomic(then) => match self.at(op + 1, at)? {
                    Some(end) => {
                        at = end;
                        op = *then;
                        continue;
                    }
                    None => false,
                },
                Op::Look { behind, wanted, then } => {
                    let before = self.ways.len();
                    let seen = match behind {
                        None => self.at(op + 1, at)?.is_some(),
                        Some((least, most)) => self.behind(op + 1, at, *least, *most)?,
                    };
                    if !wanted {
                        self.undo(before);
                    }
                    if seen == *wanted {
                        op = *then;
                        continue;
                    }
                    false
                }
            };
            if fits {
                op += 1;
                continue;
            }
            // Back to the last place with another way to go on.
            loop {
                if self.ways.len() == base {
                    return Ok(None);
                }
                match self.ways.pop() {
                    Some(Way::On { op: other, at: there }) => {
                        (op, at) = (other, there);
                        break;
                    }
                    Some(Way::Slot { slot, old }) => self.slots[slot] = old,
                    None => return Ok(None),
                }
            }
        }
    }

    fn undo(&mut self, to: usize) {
        while self.ways.len() > to {
            if let Some(Way::Slot { slot, old }) = self.ways.pop() {
                self.slots[slot] = old;
            }
        }
    }

    /// Whether something that ends right here begins some characters back.
    fn behind(&mut self, op: usize, at: usize, least: usize, most: usize) -> Result<bool, TooManySteps> {
        let mut starts = self.text[..at].char_indices().rev().map(|(start, _)| start);
        let mut start = if least == 0 { Some(at) } else { starts.nth(least - 1) };
        let outer = std::mem::replace(&mut self.here, at);
        let mut seen = false;
        for _ in least..=most {
            let Some(from) = start.filter(|_| !seen) else { break };
            seen = self.at(op, from)?.is_some();
            start = starts.next();
        }
        self.here = outer;
        Ok(seen)
    }

    fn holds(&self, assert: Assert, at: usize) -> bool {
        let (before, after) = self.text.split_at(at);
        let ruby = self.program.unicode_words;
        let is_break =
            |c: char| c == '\n' || (!ruby && matches!(c, '\r' | '\u{85}' | '\u{2028}' | '\u{2029}'));
        let is_word = |c: Option<char>| {
            c.is_some_and(|c| c == '_' || if ruby { c.is_alphanumeric() } else { c.is_ascii_alphanumeric() })
        };
        let edge = || is_word(before.chars().next_back()) != is_word(after.chars().next());
        match assert {
            Assert::TextStart => at == 0,
            Assert::TextEnd => after.is_empty(),
            Assert::LastLineEnd => {
                let mut rest = after.chars();
                let split = !ruby && before.ends_with('\r') && after.starts_with('\n');
                match (rest.next(), rest.next()) {
                    (None, _) => true,
                    (Some(c), None) => is_break(c) && !split,
                    (Some('\r'), Some('\n')) if !ruby => rest.next().is_none(),
                    _ => false,
                }
            }
            Assert::LineStart => {
                at == 0
                    || (before.chars().next_back().is_some_and(is_break)
                        && !after.is_empty()
                        && !(!ruby && before.ends_with('\r') && after.starts_with('\n')))
            }
            Assert::LineEnd => {
                after.is_empty()
                    || (after.chars().next().is_some_and(is_break)
                        && !(!ruby && before.ends_with('\r') && after.starts_with('\n')))
            }
            Assert::WordEdge => edge(),
            Assert::NoWordEdge => !edge(),
        }
    }
}

fn contains(class: &ClassUnicode, c: char) -> bool {
    let ranges = class.ranges();
    if ranges.len() <= 8 {
        return ranges.iter().any(|range| range.start() <= c && c <= range.end());
    }
    let at = ranges.partition_point(|range| range.end() < c);
    ranges.get(at).is_some_and(|range| range.start() <= c)
}
