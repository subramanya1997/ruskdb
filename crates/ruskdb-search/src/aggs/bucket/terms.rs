//! `terms`: a bucket for each value of a field.

use std::cmp::Ordering;
use std::collections::HashSet;

use ruskdb_common::{Problem, Result};
use tantivy::DocId;

use super::counter::Counter;
use super::include::Filter;
use super::tally::{Counted, Tally};
use crate::aggs::answer::{Answer, Bucket, Finishing, object};
use crate::aggs::block::{Block, Collector, Lease, NOWHERE, Owners, Subs, check_buckets_of};
use crate::aggs::options::{Options, refused};
use crate::aggs::order::{self, Order, sort_by};
use crate::aggs::partial::{Group, Keyed, Partial, UNKNOWN, join_keyed};
use crate::aggs::source::{Accepts, Belongs, Binding, Shape, Source, Values};
use crate::aggs::tree::{Agg, Aggregation, Bound, Level, Segment};
use crate::aggs::value::{Held, Key};
use crate::aggs::zeros::{self, Told, Zeros};

/// How many buckets, and which.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Sizes {
    pub size: usize,
    pub shard_size: usize,
    pub least: u64,
    pub shard_least: u64,
}

pub(crate) struct Terms {
    source: Source,
    sizes: Sizes,
    order: order::Asked,
    filter: Filter,
    show_errors: bool,
}

impl Sizes {
    /// `least` is the default of `min_doc_count`.
    pub fn parse(name: &str, options: &Options<'_>, least: u64) -> Result<Self> {
        Ok(Self {
            least: Self::least(name, options, "min_doc_count", "minDocCount")?.unwrap_or(least),
            shard_least: Self::least(name, options, "shard_min_doc_count", "shardMinDocCount")?.unwrap_or(0),
            ..Self::of_any(name, options, 10)?
        })
    }

    /// For buckets that have any documents. `size` is the default.
    pub fn of_any(name: &str, options: &Options<'_>, size: usize) -> Result<Self> {
        let positive = |key: &'static str, shown: &str| -> Result<Option<usize>> {
            match options.whole(key)? {
                Some(n) if n < 1 => Err(options.failed(
                    key,
                    refused(format!("[{shown}] must be greater than 0. Found [{n}] in [{name}]")),
                )),
                _ => options.count(name, key, 1),
            }
        };
        let size = positive("size", "size")?.unwrap_or(size);
        let shard_size = positive("shard_size", "shardSize")?.unwrap_or(size.saturating_mul(3) / 2 + 10);
        Ok(Self { size, shard_size: shard_size.max(size), least: 1, shard_least: 0 })
    }

    /// A number of documents, which is called `shown` in errors.
    pub fn least(name: &str, options: &Options<'_>, key: &'static str, shown: &str) -> Result<Option<u64>> {
        let Some(n) = options.whole(key)? else { return Ok(None) };
        let reason = || format!("[{shown}] must be greater than or equal to 0. Found [{n}] in [{name}]");
        u64::try_from(n).map(Some).map_err(|_| options.failed(key, refused(reason())))
    }

    /// Buckets a segment tells of. More than a shard of Elasticsearch would,
    /// as there are more segments than shards, unless this one is `alone`.
    pub fn cut(&self, order: &Order, alone: bool) -> usize {
        if (alone || order.is_by_key()) && self.floor() <= 1 {
            return self.size;
        }
        self.shard_size.max(self.size.saturating_mul(10))
    }

    /// The least number of documents a bucket has to have. Segments do not
    /// go by that of a shard, as it takes them all to know.
    pub fn floor(&self) -> u64 {
        self.least.max(self.shard_least)
    }
}

/// Reads options that only say how to go about it.
pub(crate) fn parse_hints(options: &Options<'_>) -> Result<()> {
    parse_hint(options)?;
    parse_mode(options)
}

pub(crate) fn parse_hint(options: &Options<'_>) -> Result<()> {
    if let Some(hint) = options.text("execution_hint")?
        && !matches!(hint, "map" | "global_ordinals")
    {
        return Err(refused(format!(
            "Unknown `execution_hint`: [{hint}], expected any of [map, global_ordinals]"
        )));
    }
    Ok(())
}

pub(crate) fn parse_mode(options: &Options<'_>) -> Result<()> {
    if let Some(mode) = options.text("collect_mode")?
        && !matches!(mode, "depth_first" | "breadth_first")
    {
        let cause = Problem::bad("parse_exception", format!("no [collect_mode] found for value [{mode}]"));
        return Err(options.failed("collect_mode", cause.into()));
    }
    Ok(())
}

impl Terms {
    pub fn parse(name: &str, options: &Options<'_>) -> Result<Self> {
        parse_hints(options)?;
        Ok(Self {
            sizes: Sizes::parse(name, options, 1)?,
            order: order::parse(options)?.unwrap_or_else(|| vec![("_count".into(), true)]),
            filter: Filter::parse(options)?,
            show_errors: options.flag("show_term_doc_count_error")?.unwrap_or(false),
            source: Source::parse(options)?,
        })
    }
}

/// Numbers become fractions if the parts have different kinds of them, so
/// that equal ones meet.
fn unify(parts: &mut [Partial]) {
    bring_together(parts, |key| *key = key.as_fraction());
}

/// The same for whole numbers only, which stay exact.
pub(crate) fn unify_whole(parts: &mut [Partial]) {
    bring_together(parts, |key| *key = std::mem::replace(key, Key::Missing).same_in_all());
}

/// Changes the keys of all parts if not all have the same kind.
fn bring_together(parts: &mut [Partial], change: impl Fn(&mut Key)) {
    let first = |part: &Partial| match part {
        Partial::Keyed(keyed) => keyed.buckets.first().map(|(key, _)| std::mem::discriminant(key)),
        _ => None,
    };
    let mut kinds = parts.iter().filter_map(first);
    let one = kinds.next();
    if kinds.all(|kind| Some(kind) == one) {
        return;
    }
    for part in parts {
        if let Partial::Keyed(keyed) = part {
            keyed.buckets.iter_mut().for_each(|(key, _)| change(key));
            keyed.buckets.sort_by(|a, b| a.0.cmp(&b.0));
        }
    }
}

/// What `typed_keys` calls buckets of such values.
pub(crate) fn kind_of(shape: &Shape) -> &'static str {
    match shape.held {
        None | Some(Held::Word | Held::Address) => "sterms",
        Some(Held::Double) => "dterms",
        Some(_) => "lterms",
    }
}

/// Picks the first of the buckets and finishes what is inside. `bucket`
/// makes one of a key.
pub(crate) fn pick(
    mut keyed: Keyed,
    sizes: &Sizes,
    order: &Order,
    agg: &Agg,
    finishing: &Finishing<'_>,
    show_errors: bool,
    bucket: impl Fn(Key, u64, crate::aggs::answer::Answers) -> Bucket,
) -> Result<(Vec<Bucket>, u64, u64)> {
    struct One {
        key: Key,
        count: u64,
        error: u64,
        subs: crate::aggs::answer::Answers,
        noted: usize,
    }
    let floor = sizes.floor();
    let there = match keyed.zeros_of.is_empty() {
        true => keyed.buckets.len(),
        false => zeros::add(&mut keyed, &finishing.zeros, agg, sizes.size, order.is_backwards())?,
    };
    // A part that was joined with nothing knows what it left out.
    let mut error = if keyed.errors.is_empty() { 0 } else { keyed.error };
    keyed.errors.resize(keyed.buckets.len(), 0);
    let cut = keyed.error == UNKNOWN || there >= sizes.shard_size;
    if cut && !order.is_most_first() && !order.is_by_key() {
        // A shard would have left out some, and nobody knows of these.
        error = UNKNOWN;
        keyed.errors.fill(UNKNOWN);
    }
    let mut waiting: Vec<(Key, Group, u64)> = std::mem::take(&mut keyed.buckets)
        .into_iter()
        .zip(keyed.errors)
        .filter(|((_, group), _)| group.count >= floor)
        .map(|((key, group), error)| (key, group, error))
        .collect();
    let mut other = keyed.other;
    if !order.needs_subs() {
        let compare = |a: &(Key, Group, u64), b: &(Key, Group, u64)| {
            order.compare((a.1.count, &[]), (b.1.count, &[]), || a.0.cmp(&b.0))
        };
        if waiting.len() > sizes.size {
            waiting.select_nth_unstable_by(sizes.size, compare);
            other += waiting.drain(sizes.size..).map(|(_, group, _)| group.count).sum::<u64>();
        }
        waiting.sort_unstable_by(compare);
    }
    let mut list = Vec::with_capacity(waiting.len());
    if order.needs_subs() {
        let mut cut = |list: &mut Vec<One>| {
            sort_by(list, order, |one| one.count, |one| &one.subs, |one| &one.key);
            if list.len() > sizes.size {
                other += list.drain(sizes.size..).map(|one| one.count).sum::<u64>();
            }
            let held = list.len() + list.iter().map(|one| one.noted).sum::<usize>();
            check_buckets_of(held, finishing.most_buckets).map(|()| held)
        };
        // Those that are not among the first go before they take much room.
        let mut held = 0;
        for (key, group, error) in waiting {
            let (subs, noted) = finishing.aside(|| agg.subs.finish(group.subs, finishing))?;
            list.push(One { key, count: group.count, error, subs, noted });
            held += 1 + noted;
            if held > 2 * finishing.most_buckets {
                held = cut(&mut list)?;
            }
        }
        finishing.add_buckets(cut(&mut list)?)?;
    } else {
        finishing.add_buckets(waiting.len())?;
        for (key, group, error) in waiting {
            let subs = agg.subs.finish(group.subs, finishing)?;
            list.push(One { key, count: group.count, error, subs, noted: 0 });
        }
    }
    let shown = list.into_iter().map(|one| {
        let mut bucket = bucket(one.key, one.count, one.subs);
        if show_errors {
            bucket.json.insert("doc_count_error_upper_bound".into(), error_json(one.error));
        }
        bucket
    });
    Ok((shown.collect(), other, error))
}

/// One that cannot be told is -1.
pub(crate) fn error_json(error: u64) -> serde_json::Value {
    if error == UNKNOWN { (-1).into() } else { error.into() }
}

impl Aggregation for Terms {
    fn has_buckets(&self) -> bool {
        true
    }

    fn needs_all_splits(&self) -> bool {
        self.sizes.floor() == 0
    }

    fn least(&self) -> u64 {
        self.sizes.floor()
    }

    fn bind(&self, binding: &Binding<'_>, agg: &Agg) -> Result<Box<dyn Bound>> {
        let order = Order::resolve(&self.order, &agg.subs)?;
        let values = self.source.bind(binding, Accepts::Anything, "terms")?;
        self.filter.check(&agg.name, values.held, &values.format)?;
        Ok(Box::new(BoundTerms {
            values,
            order,
            sizes: self.sizes,
            filter: self.filter.clone(),
            zeros: (self.sizes.floor() == 0).then_some(agg.number),
        }))
    }

    fn merge(&self, mut parts: Vec<Partial>, subs: &Level) -> Result<Partial> {
        unify(&mut parts);
        Ok(Partial::Keyed(Box::new(join_keyed(parts, subs)?)))
    }

    fn finish(&self, part: Partial, agg: &Agg, finishing: &Finishing<'_>) -> Result<Answer> {
        let shape = finishing.shape(agg);
        let order = Order::resolve(&self.order, &agg.subs)?;
        let keyed = if let Partial::Keyed(keyed) = part { *keyed } else { Keyed::default() };
        let bucket = |key, count, subs| Bucket::with_key(key, &shape.format, count, subs);
        let (list, other, error) =
            pick(keyed, &self.sizes, &order, agg, finishing, self.show_errors, bucket)?;
        let mut answer = Answer::buckets(kind_of(shape), list, false);
        answer.json = object([
            ("doc_count_error_upper_bound", error_json(error)),
            ("sum_other_doc_count", other.into()),
        ]);
        Ok(answer)
    }
}

struct BoundTerms {
    values: Values,
    order: Order,
    sizes: Sizes,
    filter: Filter,
    /// The number of the aggregation, if values no document of the query has
    /// get a bucket as well.
    zeros: Option<usize>,
}

impl Bound for BoundTerms {
    fn shape(&self) -> Shape {
        self.values.shape()
    }

    fn lists_zeros(&self) -> bool {
        self.zeros.is_some()
    }

    fn collector(&self, segment: &Segment<'_>, subs: Subs) -> Result<Box<dyn Collector>> {
        let (true, Belongs::Elsewhere(level)) = (self.zeros.is_some(), self.values.belongs) else {
            return self.counting(segment, subs);
        };
        // The values are listed where they are, while none is found here.
        let documents = segment.documents();
        let Some(level) = level else {
            return Ok(Box::new(Unused(self.counting(documents, subs)?)));
        };
        let Some(levels) = documents.split.levels() else { return self.counting(segment, subs) };
        let way = levels.way(None, level, documents.reader.segment_id())?;
        let (Some(way), Some(level)) = (way, levels.level(level)?) else {
            return self.counting(segment, subs);
        };
        let reader = level.segment(&way);
        let objects = Segment { reader, documents: Some((documents, &way)), doc_counts: None, ..*segment };
        Ok(Box::new(Unused(self.counting(&objects, subs)?)))
    }
}

impl BoundTerms {
    fn counting(&self, segment: &Segment<'_>, subs: Subs) -> Result<Box<dyn Collector>> {
        // A runtime field has values for all documents then.
        let sight = (self.zeros.is_some() && self.values.maker.is_some()).then(|| segment.sight.of_all());
        let segment = &Segment { sight: sight.as_ref().unwrap_or(segment.sight), ..*segment };
        let column = self.values.open(segment)?;
        let allowed = self.filter.allowed(&column, &self.values.format, segment)?;
        let (docs, told) = (segment.reader.max_doc(), segment.told);
        let zeros = self.zeros.map(|number| Listing { number, docs, told: told.clone() });
        TermsCollector::boxed(column.possible(), &self.order, &self.sizes, segment, subs, zeros, |subs| {
            Counter::new(column, allowed, subs, segment.budget)
        })
    }
}

/// Tells of values that nothing here has.
struct Unused(Box<dyn Collector>);

impl Collector for Unused {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        let none = Block { docs: &[], owners: Owners::Each(&[]), scores: None, weights: None, ..*block };
        self.0.collect(&none)
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        self.0.finish(owners)
    }

    fn peek(&mut self, owners: &[u32], steps: &[usize], property: Option<&str>) -> Result<Vec<f64>> {
        self.0.peek(owners, steps, property)
    }
}

/// Counts values, and tells of the first of them.
pub(crate) struct TermsCollector {
    counter: Counter,
    order: Order,
    cut: usize,
    shard_size: usize,
    zeros: Option<Listing>,
    lease: Lease,
}

/// For telling of values that no document of the query has.
pub(crate) struct Listing {
    number: usize,
    /// How many documents there are.
    docs: DocId,
    told: Told,
}

/// Keeps the first `cut` buckets, and tells how many documents the others
/// have and how many the largest of them may have.
pub(crate) fn cut_down(
    buckets: &mut Vec<Counted>,
    cut: usize,
    shard_size: usize,
    order: &Order,
    subs: &mut Subs,
) -> Result<(u64, u64)> {
    if buckets.len() <= cut {
        return Ok((0, 0));
    }
    let cannot_tell = buckets.len() >= shard_size;
    let numbers: Vec<u32> = buckets.iter().map(|bucket| bucket.number).collect();
    let mut by_target = Vec::new();
    for target in order.targets() {
        by_target.push(subs.peek(&numbers, &target.steps, target.property.as_deref())?);
    }
    let first_out = if by_target.is_empty() {
        let compare =
            |a: &Counted, b: &Counted| order.compare((a.count, &[]), (b.count, &[]), || a.code.cmp(&b.code));
        *buckets.select_nth_unstable_by(cut, compare).1
    } else {
        let mut with: Vec<(Counted, Vec<f64>)> = buckets
            .iter()
            .enumerate()
            .map(|(at, bucket)| (*bucket, by_target.iter().map(|numbers| numbers[at]).collect()))
            .collect();
        with.select_nth_unstable_by(cut, |(a, na), (b, nb)| {
            order.compare((a.count, na), (b.count, nb), || a.code.cmp(&b.code))
        });
        *buckets = with.into_iter().map(|(bucket, _)| bucket).collect();
        buckets[cut]
    };
    let other = buckets[cut..].iter().map(|bucket| bucket.count).sum();
    buckets.truncate(cut);
    let error = match () {
        () if order.is_most_first() => first_out.count,
        () if order.is_by_key() || !cannot_tell => 0,
        () => UNKNOWN,
    };
    Ok((other, error))
}

/// The first `cut` of many buckets, found without keeping them all.
struct Best<'a> {
    order: &'a Order,
    cut: usize,
    list: Vec<Counted>,
    /// The last of those that were best at some time. What comes after it
    /// need not be looked at.
    last: Option<Counted>,
    /// Documents of all buckets, and how many buckets there are.
    total: u64,
    seen: usize,
    /// The most documents of a bucket that was left out.
    most_out: u64,
}

impl<'a> Best<'a> {
    fn new(order: &'a Order, cut: usize) -> Self {
        Self { order, cut, list: Vec::new(), last: None, total: 0, seen: 0, most_out: 0 }
    }

    fn compare(&self, a: &Counted, b: &Counted) -> Ordering {
        self.order.compare((a.count, &[]), (b.count, &[]), || a.code.cmp(&b.code))
    }

    #[inline]
    fn push(&mut self, bucket: Counted) {
        self.total += bucket.count;
        self.seen += 1;
        if self.last.as_ref().is_some_and(|last| self.compare(&bucket, last).is_gt()) {
            self.most_out = self.most_out.max(bucket.count);
            return;
        }
        self.add(bucket);
    }

    fn add(&mut self, bucket: Counted) {
        self.list.push(bucket);
        if self.list.len() >= 4 * self.cut + 256 {
            self.shrink();
        }
    }

    /// Takes in all buckets of an owner, where those with the most documents
    /// come first. There may be as many as there are documents, so what
    /// changes with each is kept at hand.
    fn take_most(&mut self, tally: &Tally, owner: &[u32]) {
        let (mut total, mut seen, mut most_out) = (0, 0, 0);
        let mut last = (0, u64::MAX);
        tally.each(owner, |_, bucket| {
            total += bucket.count;
            seen += 1;
            if (last.0, bucket.code) > (bucket.count, last.1) {
                most_out = bucket.count.max(most_out);
                return;
            }
            self.add(bucket);
            last = self.last.map_or(last, |last| (last.count, last.code));
        });
        (self.total, self.seen, self.most_out) = (total, seen, self.most_out.max(most_out));
    }

    fn shrink(&mut self) {
        if self.list.len() <= self.cut || self.cut == 0 {
            return;
        }
        let mut list = std::mem::take(&mut self.list);
        list.select_nth_unstable_by(self.cut - 1, |a, b| self.compare(a, b));
        self.last = Some(list[self.cut - 1]);
        self.most_out = list[self.cut..].iter().map(|b| b.count).fold(self.most_out, u64::max);
        list.truncate(self.cut);
        self.list = list;
    }

    /// The buckets, and the same as [`cut_down`] returns.
    fn finish(mut self, shard_size: usize) -> (Vec<Counted>, (u64, u64)) {
        self.shrink();
        let kept: u64 = self.list.iter().map(|bucket| bucket.count).sum();
        let error = match () {
            () if self.seen <= self.cut || self.order.is_by_key() => 0,
            () if self.order.is_most_first() => self.most_out,
            () if self.seen < shard_size => 0,
            () => UNKNOWN,
        };
        (self.list, (self.total - kept, error))
    }
}

impl Collector for TermsCollector {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        self.counter.collect(block)
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        if self.zeros.is_none() && !self.order.needs_subs() {
            let mut best: Vec<Best<'_>> = owners.iter().map(|_| Best::new(&self.order, self.cut)).collect();
            match &mut best[..] {
                [only] if self.order.is_usual() => only.take_most(&self.counter.tally, owners),
                best => self.counter.tally.each(owners, |place, bucket| best[place].push(bucket)),
            }
            let best = best.into_iter().map(|best| best.finish(self.shard_size));
            let (wanted, cuts) = best.unzip();
            return self.parts(wanted, cuts);
        }
        let mut wanted = self.counter.tally.counted(owners);
        let most = wanted.iter().map(Vec::len).max().unwrap_or(0);
        let has_favourites = self.zeros.is_some() && self.order.favours_empty();
        let mut gone = Vec::new();
        let mut cuts = Vec::with_capacity(owners.len() + 1);
        for buckets in &mut wanted {
            let before = (has_favourites && buckets.len() > self.cut)
                .then(|| buckets.iter().map(|bucket| bucket.code).collect::<HashSet<u64>>());
            cuts.push(cut_down(
                buckets,
                self.cut,
                self.shard_size,
                &self.order,
                &mut self.counter.tally.subs,
            )?);
            // Nobody shall take these for values without documents.
            let mut hashes = Vec::new();
            if let Some(mut out) = before {
                buckets.iter().for_each(|bucket| _ = out.remove(&bucket.code));
                hashes = self.counter.hashes(out.into_iter().collect())?;
                hashes.sort_unstable();
            }
            gone.push(hashes);
        }
        let Some(Listing { number, docs, told }) = &self.zeros else { return self.parts(wanted, cuts) };
        // As many as could be shown beside those with documents.
        let mut all = self.counter.everything(*docs)?;
        let kept = all.len().min(self.cut.saturating_add(most));
        self.lease.hold(kept * size_of::<(Key, Group)>())?;
        if self.order.is_backwards() {
            all.drain(..all.len() - kept);
        }
        all.truncate(kept);
        let (number, told) = (*number, told.clone());
        wanted.push(all.into_iter().map(|code| Counted { code, number: NOWHERE, count: 0 }).collect());
        cuts.push((0, 0));
        let mut parts = self.parts(wanted, cuts)?;
        if let Some(Partial::Keyed(list)) = parts.pop() {
            told.borrow_mut().push(Zeros { number, index: 0, list });
        }
        for (part, gone) in parts.iter_mut().zip(gone) {
            let mut keyed = match std::mem::replace(part, Partial::Nothing) {
                Partial::Keyed(keyed) => keyed,
                _ => Box::default(),
            };
            (keyed.gone, keyed.zeros_of) = (gone, vec![0]);
            *part = Partial::Keyed(keyed);
        }
        Ok(parts)
    }
}

impl TermsCollector {
    /// `possible` is how many different values there can be. `zeros` if
    /// values that no document of the query has are wanted.
    pub fn boxed(
        possible: u64,
        order: &Order,
        sizes: &Sizes,
        segment: &Segment<'_>,
        mut subs: Subs,
        zeros: Option<Listing>,
        counter: impl FnOnce(Subs) -> Counter,
    ) -> Result<Box<dyn Collector>> {
        let cut = sizes.cut(order, segment.alone);
        if subs.is_heavy() && possible > cut as u64 && !order.needs_subs() {
            subs.defer(segment.budget);
        }
        let (counter, order, shard_size) = (counter(subs), order.clone(), sizes.shard_size);
        Ok(Box::new(Self { counter, order, cut, shard_size, zeros, lease: Lease::new(segment.budget) }))
    }

    fn parts(&mut self, wanted: Vec<Vec<Counted>>, cuts: Vec<(u64, u64)>) -> Result<Vec<Partial>> {
        let groups = self.counter.groups(wanted)?;
        let part = |(buckets, (other, error)): (Vec<(Key, Group)>, (u64, u64))| match buckets.is_empty() {
            true => Partial::Nothing,
            false => Partial::Keyed(Box::new(Keyed { buckets, other, error, ..Keyed::default() })),
        };
        Ok(groups.into_iter().zip(cuts).map(part).collect())
    }
}
