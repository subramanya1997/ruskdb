//! Terms that no document of a bucket has.
//!
//! They are the same for all buckets of an index but for those a bucket does
//! have. So each segment tells of its terms once, and a bucket takes those it
//! can show when it is finished. That way it does not matter which segments
//! have documents of the bucket.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use ruskdb_common::Result;
use serde::{Deserialize, Serialize};

use super::partial::{Group, Keyed, Partial};
use super::tree::{Agg, Level};
use super::value::{Key, hash_key};

/// Terms of one aggregation in one index, with nothing inside.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Zeros {
    /// Number of the aggregation.
    pub number: usize,
    /// Buckets with documents of an index can show its terms, and not those
    /// of others.
    pub index: u32,
    pub list: Box<Keyed>,
}

/// Where the collectors of a segment tell of them.
pub(crate) type Told = Rc<RefCell<Vec<Zeros>>>;

/// Takes the terms out of a set of partial results, which they come last in.
pub(crate) fn take(set: &mut Vec<Partial>) -> Vec<Zeros> {
    match set.pop_if(|last| matches!(last, Partial::Zeros(_))) {
        Some(Partial::Zeros(zeros)) => zeros,
        _ => Vec::new(),
    }
}

/// Joins the lists for each aggregation and index.
pub(crate) fn join(zeros: Vec<Zeros>, level: &Level) -> Result<Vec<Zeros>> {
    let mut lists: BTreeMap<(usize, u32), Vec<Partial>> = BTreeMap::new();
    for one in zeros {
        lists.entry((one.number, one.index)).or_default().push(Partial::Keyed(one.list));
    }
    let mut aggs = BTreeMap::new();
    level.each(&mut |agg| {
        aggs.insert(agg.number, agg);
    });
    let mut joined = Vec::with_capacity(lists.len());
    for ((number, index), mut parts) in lists {
        let part = match (parts.len(), aggs.get(&number)) {
            (2.., Some(agg)) => agg.what.merge(parts, &agg.subs)?,
            _ => parts.remove(0),
        };
        if let Partial::Keyed(list) = part {
            joined.push(Zeros { number, index, list });
        }
    }
    Ok(joined)
}

/// Has partial results of one index say which it is.
pub(crate) fn stamp(parts: &mut [Partial], at: u32) {
    for part in parts {
        let groups: Box<dyn Iterator<Item = &mut Group>> = match part {
            Partial::Zeros(zeros) => {
                zeros.iter_mut().for_each(|one| one.index = at);
                Box::new(zeros.iter_mut().flat_map(|one| &mut one.list.buckets).map(|(_, group)| group))
            }
            Partial::Keyed(keyed) => {
                keyed.zeros_of.iter_mut().for_each(|index| *index = at);
                Box::new(keyed.buckets.iter_mut().map(|(_, group)| group))
            }
            Partial::Group(group) => Box::new(std::iter::once(&mut **group)),
            Partial::Groups(groups) => Box::new(groups.iter_mut()),
            Partial::Clusters(clusters) => Box::new(clusters.iter_mut().map(|cluster| &mut cluster.group)),
            _ => continue,
        };
        groups.for_each(|group| stamp(&mut group.subs, at));
    }
}

/// Adds the first `size` of the terms that are not among the buckets, or the
/// last if they are wanted `backwards`. Returns how many buckets there would
/// be with all of them.
pub(crate) fn add(
    keyed: &mut Keyed,
    zeros: &[Zeros],
    agg: &Agg,
    size: usize,
    backwards: bool,
) -> Result<usize> {
    let is_of = |one: &&Zeros| one.number == agg.number && keyed.zeros_of.contains(&one.index);
    let lists: Vec<&[(Key, Group)]> = zeros.iter().filter(is_of).map(|one| &one.list.buckets[..]).collect();
    let is_mixed = {
        let firsts = lists.iter().copied().chain([&keyed.buckets[..]]).filter_map(<[_]>::first);
        let mut kinds = firsts.map(|(key, _)| std::mem::discriminant(key));
        let one = kinds.next();
        !kinds.all(|kind| Some(kind) == one)
    };
    if is_mixed {
        keyed.buckets.iter_mut().for_each(|(key, _)| *key = key.as_fraction());
    }
    let has = |list: &[(Key, Group)], key: &Key| match is_mixed {
        true => {
            let key = key.as_fraction();
            list.binary_search_by(|(other, _)| other.as_fraction().cmp(&key)).is_ok()
        }
        false => list.binary_search_by(|(other, _)| other.cmp(key)).is_ok(),
    };
    let (mut all, mut more) = (keyed.buckets.len(), BTreeMap::<Key, Vec<Group>>::new());
    for list in lists {
        let shared = keyed.buckets.iter().filter(|(key, _)| has(list, key)).count();
        all = all.max(list.len() + keyed.buckets.len() - shared);
        let is_zero = |(key, _): &&(Key, Group)| {
            !has(&keyed.buckets, key)
                && (keyed.gone.is_empty() || keyed.gone.binary_search(&hash_key(key)).is_err())
        };
        let mut take = |(key, group): &(Key, Group)| {
            let key = if is_mixed { key.as_fraction() } else { key.clone() };
            more.entry(key).or_default().push(group.clone());
        };
        match backwards {
            true => list.iter().rev().filter(is_zero).take(size).for_each(&mut take),
            false => list.iter().filter(is_zero).take(size).for_each(&mut take),
        }
    }
    for (key, groups) in more {
        keyed.buckets.push((key, Group::join(groups, &agg.subs)?));
    }
    Ok(all)
}
