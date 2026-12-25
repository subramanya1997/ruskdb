//! Stretches of a field made out of other stretches: what spans and
//! intervals have in common.

use tantivy::{DocId, Score, TERMINATED};

use super::places::Words;
use super::positions::{Pattern, seek_all};
use crate::scripts::Run;

/// A run of positions, up to but without `end`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Stretch {
    pub start: u32,
    pub end: u32,
    /// The places in it that are not what was asked for.
    pub loose: i32,
    /// The places it accounts for as a part of another stretch. All of its
    /// length, unless it is the same thing several times.
    pub width: i32,
}

impl Stretch {
    pub fn new(start: u32, end: u32) -> Self {
        let length = end.saturating_sub(start) as i32;
        Self { start, end, loose: 0, width: length }
    }

    /// One made of parts that account for so many places.
    pub fn around(start: u32, end: u32, filled: i32) -> Self {
        let whole = Self::new(start, end);
        Self { loose: whole.width - filled, ..whole }
    }

    pub fn count_in_full(&mut self) {
        self.width = self.length();
    }

    pub fn length(&self) -> i32 {
        self.end.saturating_sub(self.start) as i32
    }
}

/// Makes the stretches of a document out of those of its parts.
type Combine = Box<dyn Fn(Vec<Vec<Stretch>>) -> Vec<Stretch> + Send + Sync>;

/// Which documents may have a stretch, going by the words they hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Needs {
    /// Those with all parts.
    All,
    /// Those with any of them.
    Any,
    /// Those with the first one.
    First,
}

/// Finds stretches in one segment.
pub(super) enum Finder {
    Words(Words),
    /// These, whatever the document.
    Here(Vec<Stretch>),
    Parts(Needs, Vec<Finder>, Combine),
    /// Those a script takes.
    Checked(Box<Finder>, Box<Run>),
}

impl Finder {
    pub fn parts(
        needs: Needs,
        parts: Vec<Finder>,
        combine: impl Fn(Vec<Vec<Stretch>>) -> Vec<Stretch> + Send + Sync + 'static,
    ) -> Self {
        Self::Parts(needs, parts, Box::new(combine))
    }

    /// The first document at or after `target` that may have a stretch.
    pub fn seek_to(&mut self, target: DocId) -> DocId {
        match self {
            Self::Words(words) => words.seek_to(target),
            Self::Here(_) => target,
            Self::Parts(Needs::All, parts, _) => seek_all(parts, target, Self::seek_to),
            Self::Parts(Needs::Any, parts, _) => {
                parts.iter_mut().map(|part| part.seek_to(target)).min().unwrap_or(TERMINATED)
            }
            Self::Parts(Needs::First, parts, _) => {
                parts.first_mut().map_or(TERMINATED, |part| part.seek_to(target))
            }
            Self::Checked(_, run) if run.is_over() => TERMINATED,
            Self::Checked(source, _) => source.seek_to(target),
        }
    }

    pub fn size(&self) -> u32 {
        match self {
            Self::Words(words) => words.size(),
            Self::Here(_) => 1,
            Self::Parts(Needs::All, parts, _) => parts.iter().map(Self::size).min().unwrap_or(0),
            Self::Parts(Needs::Any, parts, _) => {
                parts.iter().fold(0, |sum, part| sum.saturating_add(part.size()))
            }
            Self::Parts(Needs::First, parts, _) => parts.first().map_or(0, Self::size),
            Self::Checked(source, _) => source.size(),
        }
    }

    /// The stretches in `doc`, by where they start. Documents have to be
    /// asked for in order.
    pub fn stretches(&mut self, doc: DocId) -> Vec<Stretch> {
        let (needs, parts, combine) = match self {
            Self::Words(words) => {
                let mut positions = Vec::new();
                if words.seek_to(doc) == doc {
                    words.positions(&mut positions);
                }
                let stretch = |start| Stretch::new(start, start + 1);
                return positions.into_iter().map(stretch).collect();
            }
            Self::Checked(source, run) => {
                let mut found = source.stretches(doc);
                found.retain(|one| {
                    let takes = run.on(doc, |env| {
                        env.set_interval(one.start as i32, one.end as i32 - 1, one.loose);
                        env.run_bool()
                    });
                    takes == Some(true)
                });
                found.iter_mut().for_each(Stretch::count_in_full);
                return found;
            }
            Self::Here(found) => return found.clone(),
            Self::Parts(needs, parts, combine) => (*needs, parts, combine),
        };
        let mut found = Vec::with_capacity(parts.len());
        for part in parts {
            let stretches = part.stretches(doc);
            let needed = needs == Needs::All || (needs == Needs::First && found.is_empty());
            if needed && stretches.is_empty() {
                return Vec::new();
            }
            found.push(stretches);
        }
        combine(found)
    }
}

/// A [`Finder`] with what each stretch adds to the frequency.
pub(super) struct Found {
    finder: Finder,
    weigh: Box<dyn Fn(&Stretch) -> Score + Send + Sync>,
    doc: DocId,
}

impl Found {
    pub fn boxed(
        finder: Finder,
        weigh: impl Fn(&Stretch) -> Score + Send + Sync + 'static,
    ) -> Box<dyn Pattern> {
        Box::new(Self { finder, weigh: Box::new(weigh), doc: 0 })
    }
}

impl Pattern for Found {
    fn seek_to(&mut self, target: DocId) -> DocId {
        self.doc = self.finder.seek_to(target);
        self.doc
    }

    fn size(&self) -> u32 {
        self.finder.size()
    }

    fn frequency(&mut self) -> Score {
        self.finder.stretches(self.doc).iter().map(|stretch| (self.weigh)(stretch)).sum()
    }
}
