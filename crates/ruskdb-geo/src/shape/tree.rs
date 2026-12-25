//! Frames of many things and of runs of them, for looking only at those close
//! to a place.

use super::place::Frame;

/// Work is counted here, by whoever may have to put an end to it.
pub trait Toll {
    /// Called with about how many steps come next. An error ends the work.
    fn pay(&mut self, steps: u32) -> Result<(), Stopped>;
}

/// The work was ended before there was a result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stopped;

/// For what is never much.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Free;

impl Toll for Free {
    fn pay(&mut self, _: u32) -> Result<(), Stopped> {
        Ok(())
    }
}

/// So many steps and no more.
#[derive(Debug, Clone, Copy)]
pub struct Budget(pub u64);

impl Toll for Budget {
    fn pay(&mut self, steps: u32) -> Result<(), Stopped> {
        let left = self.0.checked_sub(steps.into());
        self.0 = left.unwrap_or(0);
        left.map(|_| ()).ok_or(Stopped)
    }
}

/// Frames of runs of things in the order they are in. The first one is
/// around all of them; those of both halves of the run numbered `n` are
/// numbered `2n + 1` and `2n + 2`.
#[derive(Debug, Clone, Default)]
pub(crate) struct Tree {
    frames: Vec<Frame>,
    count: usize,
    /// How many things the smallest runs have.
    run: usize,
}

/// Some of the things next to each other, from one up to another.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Run {
    number: u32,
    pub start: usize,
    pub end: usize,
}

impl Tree {
    pub fn new(count: usize, run: usize, frame: impl Fn(usize) -> Frame) -> Self {
        let smallest = count.div_ceil(run).next_power_of_two();
        let mut frames = vec![Frame::NOTHING; 2 * smallest - 1];
        for (at, own) in frames[smallest - 1..].iter_mut().enumerate() {
            let things = at * run..((at + 1) * run).min(count);
            *own = things.fold(Frame::NOTHING, |all, thing| all.with(&frame(thing)));
        }
        for at in (0..smallest - 1).rev() {
            frames[at] = frames[2 * at + 1].with(&frames[2 * at + 2]);
        }
        Self { frames, count, run }
    }

    pub fn frame(&self) -> Frame {
        self.frames.first().copied().unwrap_or(Frame::NOTHING)
    }

    fn all(&self) -> Run {
        Run { number: 0, start: 0, end: self.count }
    }

    fn run(&self, number: u32) -> Run {
        // Those of one size have numbers next to each other.
        let level = (number + 1).ilog2();
        let size = self.run * (self.frames.len().div_ceil(2) >> level);
        let start = (number as usize + 1 - (1 << level)) * size;
        Run { number, start: start.min(self.count), end: (start + size).min(self.count) }
    }

    fn frame_of(&self, run: Run) -> &Frame {
        &self.frames[run.number as usize]
    }

    /// Both halves of a run, the second of which may be empty. `None` for the
    /// smallest ones.
    fn halves(&self, run: Run) -> Option<[Run; 2]> {
        let first = 2 * run.number + 1;
        ((first as usize) < self.frames.len()).then(|| [self.run(first), self.run(first + 1)])
    }

    /// Goes from all things to smaller and smaller runs of those that `enter`
    /// is true of. The things in the smallest are shown to `see`, until that
    /// is true. Tells whether it was.
    pub fn any<T: Toll>(
        &self,
        toll: &mut T,
        mut enter: impl FnMut(&Frame, Run) -> bool,
        mut see: impl FnMut(usize, &mut T) -> Result<bool, Stopped>,
    ) -> Result<bool, Stopped> {
        // One of each size may wait, and there are not more sizes than that.
        let mut open = [0u32; 2 + u32::BITS as usize];
        let mut left = usize::from(self.count > 0);
        while left > 0 {
            left -= 1;
            let run = self.run(open[left]);
            if run.start == run.end || !enter(self.frame_of(run), run) {
                continue;
            }
            let first = 2 * run.number + 1;
            if (first as usize) < self.frames.len() {
                toll.pay(1)?;
                open[left] = first + 1;
                open[left + 1] = first;
                left += 2;
                continue;
            }
            toll.pay((run.end - run.start) as u32)?;
            for thing in run.start..run.end {
                if see(thing, toll)? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Shows `see` the pairs of a thing in here and one in `other` that are
    /// in runs whose frames meet, until it is true. With `is_same` both trees
    /// are one, and each pair is shown once.
    pub fn any_pair<T: Toll>(
        &self,
        other: &Self,
        is_same: bool,
        toll: &mut T,
        mut see: impl FnMut(usize, usize, &mut T) -> Result<bool, Stopped>,
    ) -> Result<bool, Stopped> {
        let mut open = Vec::new();
        if self.count > 0 && other.count > 0 {
            open.push((self.all(), other.all()));
        }
        while let Some((one, two)) = open.pop() {
            toll.pay(1)?;
            if one.start == one.end || two.start == two.end || !self.frame_of(one).meets(other.frame_of(two))
            {
                continue;
            }
            let is_itself = is_same && one.number == two.number;
            let (halves, others) = (self.halves(one), other.halves(two));
            match (halves, others) {
                (Some([a, b]), Some([c, d])) if is_itself => open.extend([(a, c), (a, d), (b, d)]),
                // The larger one first.
                (Some(halves), others) if others.is_none() || one.end - one.start >= two.end - two.start => {
                    open.extend(halves.map(|half| (half, two)));
                }
                (_, Some(halves)) => open.extend(halves.map(|half| (one, half))),
                (None, None) | (Some(_), None) => {
                    toll.pay(((one.end - one.start) * (two.end - two.start)) as u32)?;
                    for thing in one.start..one.end {
                        let from = if is_itself { thing + 1 } else { two.start };
                        for other in from..two.end {
                            if see(thing, other, toll)? {
                                return Ok(true);
                            }
                        }
                    }
                }
            }
        }
        Ok(false)
    }
}
