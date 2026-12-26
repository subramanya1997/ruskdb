//! `cardinality`: how many different values there are.

use ruskdb_common::Result;
use serde_json::Map;
use tantivy::columnar::MonotonicallyMappableToU64;

use super::sketch::{Distinct, Sketch, precision_of};
use crate::aggs::answer::{Answer, Finishing};
use crate::aggs::block::{Block, Collector, Lease, Owners, Subs};
use crate::aggs::column::{Column, Fetched};
use crate::aggs::options::{Options, refused};
use crate::aggs::partial::{Partial, parts};
use crate::aggs::source::{Accepts, Binding, Shape, Source, Values};
use crate::aggs::tree::{Agg, Aggregation, Bound, Level, Numbers, Segment};
use crate::aggs::value::{Held, NumberSet, mix};

pub(crate) struct Cardinality {
    source: Source,
    precision: u32,
}

/// The highest `precision_threshold` there is.
const MAX_THRESHOLD: i64 = 40_000;

impl Cardinality {
    pub fn parse(name: &str, options: &Options<'_>) -> Result<Self> {
        let threshold = options.whole("precision_threshold")?.unwrap_or(3000);
        if threshold < 0 {
            let reason = format!(
                "[precisionThreshold] must be greater than or equal to 0. Found [{threshold}] in [{name}]"
            );
            return Err(options.failed("precision_threshold", refused(reason)));
        }
        // Says how, not what.
        const HINTS: &[&str] = &[
            "global_ordinals",
            "segment_ordinals",
            "direct",
            "save_memory_heuristic",
            "save_time_heuristic",
        ];
        if let Some(hint) = options.text("execution_hint")?
            && !HINTS.contains(&hint.to_lowercase().as_str())
        {
            return Err(refused(format!("Invalid execution mode for cardinality aggregation: [{hint}]")));
        }
        options.get("rehash");
        let precision = precision_of(threshold.min(MAX_THRESHOLD) as usize);
        Ok(Self { source: Source::parse(options)?, precision })
    }
}

impl Aggregation for Cardinality {
    fn fields(&self) -> usize {
        0
    }

    fn bind(&self, binding: &Binding<'_>, _: &Agg) -> Result<Box<dyn Bound>> {
        let values = self.source.bind(binding, Accepts::Anything, "cardinality")?;
        Ok(Box::new(BoundCardinality { values, precision: self.precision }))
    }

    fn merge(&self, parts: Vec<Partial>, _: &Level) -> Result<Partial> {
        let all = parts!(parts, Sketch).reduce(|a, b| a.merge(b, self.precision));
        Ok(all.map_or(Partial::Nothing, Partial::Sketch))
    }

    fn finish(&self, part: Partial, _: &Agg, _: &Finishing<'_>) -> Result<Answer> {
        let count = match &part {
            Partial::Sketch(sketch) => sketch.count(),
            _ => 0,
        };
        let json = Map::from_iter([("value".to_string(), count.into())]);
        let mut answer = Answer::metric("cardinality", json, vec![("value".into(), count as f64)]);
        answer.kept = Some(Box::new((part, self.precision)));
        Ok(answer)
    }

    fn numbers(&self) -> Numbers {
        Numbers::One
    }
}

struct BoundCardinality {
    values: Values,
    precision: u32,
}

impl Bound for BoundCardinality {
    fn shape(&self) -> Shape {
        self.values.shape()
    }

    fn collector(&self, segment: &Segment<'_>, _: Subs) -> Result<Box<dyn Collector>> {
        let column = self.values.open(segment)?;
        let (fetched, lease, precision) = (Fetched::default(), Lease::new(segment.budget), self.precision);
        let (held, codes) = (column.held(), column.codes());
        Ok(match codes {
            Some(codes) => {
                let words = codes.div_ceil(64) as usize;
                let (alone, seen) = (segment.alone, Seen::Bits(Vec::new()));
                let (counts, hashed) = (None, None);
                Box::new(Codes { column, words, seen, counts, hashed, alone, precision, fetched, lease })
            }
            None => Box::new(Numeric { column, held, distinct: Vec::new(), precision, fetched, lease }),
        })
    }
}

/// Counts strings and addresses by their codes.
struct Codes {
    column: Column,
    /// Of 64 bits, for a bit for each code.
    words: usize,
    seen: Seen,
    /// For ordering by them.
    counts: Option<Vec<u32>>,
    hashed: Option<Hashed>,
    /// Whether a code is as good as what it stands for.
    alone: bool,
    precision: u32,
    fetched: Fetched,
    lease: Lease,
}

/// What the codes seen stand for.
struct Hashed {
    /// Those of each bucket asked for, in ascending order.
    by_owner: Vec<Vec<u64>>,
    /// Each of them once, with its hash.
    all: Vec<u64>,
    hashes: Vec<u64>,
}

enum Seen {
    /// A bit for each bucket and code.
    Bits(Vec<u64>),
    /// Of many codes in many buckets, those that occur.
    Pairs(NumberSet<(u32, u64)>),
}

/// Bits are given up for pairs beyond this many times 64.
const MAX_BIT_WORDS: usize = 1 << 21;

impl Codes {
    fn give_up_bits(&mut self) {
        let Seen::Bits(bits) = &self.seen else { return };
        let mut pairs = NumberSet::default();
        for (owner, bits) in bits.chunks(self.words.max(1)).enumerate() {
            each_bit(bits, |code| {
                pairs.insert((owner as u32, code));
            });
        }
        self.seen = Seen::Pairs(pairs);
    }

    fn counts(&mut self) -> &[u32] {
        self.counts.get_or_insert_with(|| match &self.seen {
            Seen::Bits(bits) => bits
                .chunks(self.words.max(1))
                .map(|bits| bits.iter().map(|word| word.count_ones()).sum())
                .collect(),
            Seen::Pairs(pairs) => {
                let mut counts = Vec::new();
                for (owner, _) in pairs {
                    super::grow(&mut counts, owner + 1);
                    counts[*owner as usize] += 1;
                }
                counts
            }
        })
    }

    /// The codes of each of these buckets, in ascending order.
    fn codes(&self, owners: &[u32]) -> Vec<Vec<u64>> {
        match &self.seen {
            Seen::Bits(bits) => {
                let of = |owner: &u32| {
                    let mut codes = Vec::new();
                    let from = *owner as usize * self.words;
                    each_bit(bits.get(from..from + self.words).unwrap_or_default(), |code| codes.push(code));
                    codes
                };
                owners.iter().map(of).collect()
            }
            Seen::Pairs(pairs) => {
                let places: super::super::value::NumberMap<u32, usize> =
                    owners.iter().enumerate().map(|(place, owner)| (*owner, place)).collect();
                let mut out = vec![Vec::new(); owners.len()];
                for (owner, code) in pairs {
                    if let Some(place) = places.get(owner) {
                        out[*place].push(*code);
                    }
                }
                out.iter_mut().for_each(|codes| codes.sort_unstable());
                out
            }
        }
    }

    /// Looks up each word once, however many buckets have it.
    fn hashed(&self, owners: &[u32]) -> Result<Hashed> {
        let by_owner = self.codes(owners);
        let mut all: Vec<u64> = match by_owner.as_slice() {
            [only] => only.clone(),
            many => many.iter().flatten().copied().collect(),
        };
        if by_owner.len() > 1 {
            all.sort_unstable();
            all.dedup();
        }
        let hashes = self.column.hashes(&all)?;
        Ok(Hashed { by_owner, all, hashes })
    }
}

fn each_bit(words: &[u64], mut with: impl FnMut(u64)) {
    for (at, &word) in words.iter().enumerate() {
        let mut word = word;
        while word != 0 {
            with(at as u64 * 64 + u64::from(word.trailing_zeros()));
            word &= word - 1;
        }
    }
}

impl Collector for Codes {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        if self.column.is_empty() {
            return Ok(());
        }
        let wanted = block.buckets as usize * self.words;
        if wanted > MAX_BIT_WORDS.max(self.words) {
            self.give_up_bits();
        }
        self.column.fetch(block.docs, &mut self.fetched);
        let (fetched, words) = (&self.fetched, self.words);
        match &mut self.seen {
            Seen::Bits(bits) => {
                if bits.len() < wanted {
                    // Twice as much each time, or all at once.
                    let room = wanted.max((2 * bits.len()).min(MAX_BIT_WORDS));
                    bits.resize(room, 0);
                    self.lease.hold(8 * bits.capacity())?;
                }
                let bits = &mut bits[..];
                match block.owners {
                    Owners::All(owner) => {
                        let bits = &mut bits[owner as usize * words..][..words];
                        for &raw in &fetched.raws {
                            bits[(raw / 64) as usize] |= 1 << (raw % 64);
                        }
                    }
                    Owners::Each(owners) => {
                        for (i, &raw) in fetched.raws.iter().enumerate() {
                            let owner = owners[fetched.at(i)] as usize;
                            bits[owner * words + (raw / 64) as usize] |= 1 << (raw % 64);
                        }
                    }
                }
                Ok(())
            }
            Seen::Pairs(pairs) => {
                for (i, &raw) in fetched.raws.iter().enumerate() {
                    pairs.insert((block.owners.of(fetched.at(i)), raw));
                }
                self.lease.hold(18 * pairs.capacity())
            }
        }
    }

    fn settle(&mut self, owners: &[u32]) -> Result<()> {
        if self.alone {
            self.counts();
        } else {
            self.hashed = Some(self.hashed(owners)?);
        }
        Ok(())
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        if self.alone {
            let counts = self.counts();
            let count = |owner: &u32| counts.get(*owner as usize).copied().unwrap_or(0);
            return Ok(owners
                .iter()
                .map(|owner| match count(owner) {
                    0 => Partial::Nothing,
                    count => Partial::Sketch(Sketch::Known(count.into())),
                })
                .collect());
        }
        let Hashed { by_owner, all, hashes } = match self.hashed.take() {
            Some(hashed) => hashed,
            None => self.hashed(owners)?,
        };
        let part = |codes: Vec<u64>| {
            if codes.is_empty() {
                return Partial::Nothing;
            }
            let mut distinct = Distinct::default();
            let mut from = 0;
            for code in codes {
                from += all[from..].partition_point(|known| *known < code);
                distinct.add(hashes[from], self.precision);
            }
            Partial::Sketch(distinct.finish())
        };
        Ok(by_owner.into_iter().map(part).collect())
    }

    fn peek(&mut self, owners: &[u32], _: &[usize], _: Option<&str>) -> Result<Vec<f64>> {
        let counts = self.counts();
        Ok(owners.iter().map(|owner| counts.get(*owner as usize).copied().unwrap_or(0).into()).collect())
    }
}

/// Counts numbers by their hashes.
struct Numeric {
    column: Column,
    held: Held,
    distinct: Vec<Distinct>,
    precision: u32,
    fetched: Fetched,
    lease: Lease,
}

impl Collector for Numeric {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        if self.column.is_empty() {
            return Ok(());
        }
        super::grow(&mut self.distinct, block.buckets);
        self.column.fetch(block.docs, &mut self.fetched);
        let (held, precision, fetched) = (self.held, self.precision, &self.fetched);
        let mut more = 0;
        for (i, &raw) in fetched.raws.iter().enumerate() {
            let distinct = &mut self.distinct[block.owners.of(fetched.at(i)) as usize];
            // The same in every index, however it counts.
            let raw = match held {
                Held::Boolean | Held::OldDate | Held::DateNanos => held.whole(raw).to_u64(),
                _ => raw,
            };
            let before = distinct.bytes();
            distinct.add(mix(raw), precision);
            more += distinct.bytes().saturating_sub(before);
        }
        self.lease.more(more)
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        let part = |owner: &u32| match self.distinct.get(*owner as usize).map(Distinct::finish) {
            Some(sketch) if sketch.count() > 0 => Partial::Sketch(sketch),
            _ => Partial::Nothing,
        };
        Ok(owners.iter().map(part).collect())
    }

    fn peek(&mut self, owners: &[u32], _: &[usize], _: Option<&str>) -> Result<Vec<f64>> {
        let count = |distinct: &Distinct| distinct.finish().count() as f64;
        Ok(owners.iter().map(|owner| self.distinct.get(*owner as usize).map_or(0.0, count)).collect())
    }
}
