//! What a part of the documents contributes to an answer.
//!
//! Parts of the same request can be joined in any order, and can be written
//! down and read again.

use ruskdb_common::Result;
use ruskdb_script::Sent;
use serde::{Deserialize, Serialize};

use super::metric::{digest, geo, hdr, line, matrix, sketch, stats, strings, top, weighted};
use super::tree::Level;
use super::value::Key;
use super::zeros::Zeros;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum Partial {
    /// No document was seen, or the field does not exist.
    Nothing,
    Stats(Box<stats::Stats>),
    Weighted(weighted::Weighted),
    Sketch(sketch::Sketch),
    Digest(Box<digest::Digest>),
    Hdr(Box<hdr::Histogram>),
    Matrix(Box<matrix::Matrix>),
    Places(Box<geo::Places>),
    Line(Box<line::Line>),
    /// Whole numbers in ascending order, each once.
    Distinct(Vec<u64>),
    Strings(Box<strings::Strings>),
    Top(Box<top::Top>),
    /// What the scripts of a metric made of each segment.
    States(Vec<Sent>),
    /// One bucket.
    Group(Box<Group>),
    /// Buckets known by their place, some of which may be missing at the end.
    Groups(Vec<Group>),
    /// Buckets known by their key.
    Keyed(Box<Keyed>),
    /// Buckets of numbers that are close, the least first.
    Clusters(Vec<Cluster>),
    /// After the partial results of all aggregations, if any wants them.
    Zeros(Vec<Zeros>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Cluster {
    pub min: f64,
    pub max: f64,
    pub mean: f64,
    pub group: Group,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Group {
    pub count: u64,
    pub subs: Vec<Partial>,
}

/// An error that cannot be told.
pub(crate) const UNKNOWN: u64 = u64::MAX;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Keyed {
    /// In ascending order of their keys, each of which occurs once.
    pub buckets: Vec<(Key, Group)>,
    /// Documents of buckets that were left out.
    pub other: u64,
    /// How many documents a bucket that was left out may have had, or
    /// [`UNKNOWN`].
    pub error: u64,
    /// For the buckets here, how many documents each may lack. Empty if
    /// none lacks any.
    pub errors: Vec<u64>,
    /// Documents looked at, where that matters.
    pub seen: u64,
    /// Which of the units an aggregation can choose from its buckets have.
    pub unit: u8,
    /// Hashes of keys that have no bucket for good, in ascending order.
    pub gone: Vec<u64>,
    /// The indexes whose terms belong here as well if they have no
    /// documents.
    pub zeros_of: Vec<u32>,
}

impl Partial {
    /// Calls `with` for the buckets at the first level.
    pub fn each_group(&self, with: &mut dyn FnMut(&Group) -> Result<()>) -> Result<()> {
        match self {
            Partial::Group(group) => with(group),
            Partial::Groups(groups) => groups.iter().try_for_each(with),
            Partial::Keyed(keyed) => keyed.buckets.iter().try_for_each(|(_, group)| with(group)),
            Partial::Clusters(clusters) => clusters.iter().try_for_each(|cluster| with(&cluster.group)),
            _ => Ok(()),
        }
    }

    /// Makes numbers of documents, and what adds up over them, as much
    /// larger, where only some documents were looked at.
    pub fn scale(&mut self, by: f64) {
        match self {
            Partial::Stats(stats) => stats.scale(by),
            Partial::Matrix(matrix) => matrix.scale(by),
            Partial::Group(group) => group.scale(by),
            Partial::Groups(groups) => groups.iter_mut().for_each(|group| group.scale(by)),
            Partial::Keyed(keyed) => {
                keyed.buckets.iter_mut().for_each(|(_, group)| group.scale(by));
                keyed.other = scaled(keyed.other, by);
                keyed.seen = scaled(keyed.seen, by);
                for error in keyed.errors.iter_mut().chain([&mut keyed.error]) {
                    if *error != UNKNOWN {
                        *error = scaled(*error, by);
                    }
                }
            }
            Partial::Clusters(clusters) => {
                clusters.iter_mut().for_each(|cluster| cluster.group.scale(by));
            }
            // Shares, places and extremes stay what they are.
            Partial::Nothing
            | Partial::Weighted(_)
            | Partial::Sketch(_)
            | Partial::Digest(_)
            | Partial::Places(_)
            | Partial::Line(_)
            | Partial::Distinct(_)
            | Partial::Hdr(_)
            | Partial::Strings(_)
            | Partial::Top(_)
            | Partial::States(_)
            | Partial::Zeros(_) => {}
        }
    }
}

pub(crate) fn scaled(count: u64, by: f64) -> u64 {
    (count as f64 * by).round() as u64
}

/// Takes the parts of one kind out of a list.
macro_rules! parts {
    ($parts:expr, $kind:ident) => {
        $parts.into_iter().filter_map(|part| match part {
            $crate::aggs::partial::Partial::$kind(part) => Some(part),
            _ => None,
        })
    };
}
pub(crate) use parts;

impl Group {
    fn scale(&mut self, by: f64) {
        self.count = scaled(self.count, by);
        self.subs.iter_mut().for_each(|part| part.scale(by));
    }

    pub fn join(groups: Vec<Group>, subs: &Level) -> Result<Group> {
        let mut count = 0;
        let mut sets = Vec::with_capacity(groups.len());
        for group in groups {
            count += group.count;
            sets.push(group.subs);
        }
        Ok(Group { count, subs: subs.merge(sets)? })
    }
}

/// Joins buckets that are known by their place.
pub(crate) fn join_groups(parts: Vec<Partial>, subs: &Level) -> Result<Partial> {
    let mut lists: Vec<std::vec::IntoIter<Group>> =
        parts!(parts, Groups).map(IntoIterator::into_iter).collect();
    let mut joined = Vec::new();
    loop {
        let same: Vec<Group> = lists.iter_mut().filter_map(Iterator::next).collect();
        match same.is_empty() {
            true => return Ok(Partial::Groups(joined)),
            false => joined.push(Group::join(same, subs)?),
        }
    }
}

pub(crate) fn join_group(parts: Vec<Partial>, subs: &Level) -> Result<Partial> {
    let groups = parts!(parts, Group).map(|group| *group).collect();
    Ok(Partial::Group(Box::new(Group::join(groups, subs)?)))
}

/// Joins lists of buckets that are ordered by key.
pub(crate) fn join_keyed(parts: Vec<Partial>, subs: &Level) -> Result<Keyed> {
    let lists: Vec<Keyed> = parts!(parts, Keyed).map(|keyed| *keyed).collect();
    let mut out = Keyed {
        other: lists.iter().map(|list| list.other).sum(),
        error: lists.iter().fold(0, |sum: u64, list| sum.saturating_add(list.error)),
        seen: lists.iter().map(|list| list.seen).sum(),
        ..Keyed::default()
    };
    if lists.iter().any(|list| !list.gone.is_empty()) {
        out.gone = lists.iter().flat_map(|list| &list.gone).copied().collect();
        out.gone.sort_unstable();
        out.gone.dedup();
    }
    if lists.iter().any(|list| !list.zeros_of.is_empty()) {
        out.zeros_of = lists.iter().flat_map(|list| &list.zeros_of).copied().collect();
        out.zeros_of.sort_unstable();
        out.zeros_of.dedup();
    }
    // What a bucket may lack: what the lists without it may have left out.
    let cut = out.error > 0 || lists.iter().any(|list| !list.errors.is_empty());
    let mut all: Vec<(Key, Group, u64, u64)> =
        Vec::with_capacity(lists.iter().map(|l| l.buckets.len()).sum());
    for list in lists {
        for (at, (key, group)) in list.buckets.into_iter().enumerate() {
            all.push((key, group, list.error, list.errors.get(at).copied().unwrap_or(0)));
        }
    }
    // Finds the runs that are in order already.
    all.sort_by(|a, b| a.0.cmp(&b.0));
    let mut all = all.into_iter().peekable();
    while let Some((key, group, error, lacks)) = all.next() {
        let (mut with_it, mut lacking) = (error, lacks);
        let mut same = vec![group];
        while let Some((_, group, error, lacks)) = all.next_if(|next| next.0 == key) {
            same.push(group);
            with_it = with_it.saturating_add(error);
            lacking = lacking.saturating_add(lacks);
        }
        let group = if same.len() == 1 { same.remove(0) } else { Group::join(same, subs)? };
        out.buckets.push((key, group));
        if cut {
            out.errors.push(match out.error {
                UNKNOWN => UNKNOWN,
                error => (error - with_it).saturating_add(lacking),
            });
        }
    }
    Ok(out)
}
