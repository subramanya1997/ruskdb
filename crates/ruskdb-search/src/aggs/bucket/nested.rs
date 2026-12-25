//! Aggregations that go from documents to the nested objects in them, and
//! back: `nested` and `reverse_nested`.

use std::sync::Arc;

use ruskdb_common::Result;
use serde_json::Value;
use tantivy::DocId;

use super::single::finish_group;
use crate::aggs::answer::{Answer, Finishing};
use crate::aggs::block::{BLOCK, Block, Budget, Collector, Owners, Subs};
use crate::aggs::doc_counts::DocCounts;
use crate::aggs::metric::grow;
use crate::aggs::options::{Options, refused, token, unparsable};
use crate::aggs::partial::{Group, Partial, join_group};
use crate::aggs::source::Binding;
use crate::aggs::tree::{Agg, Aggregation, Bound, Inside, Level, Segment};
use crate::nested::levels::Way;
use crate::service::QueryContext;

pub(crate) enum Nested {
    /// To the objects at a path.
    Down(String),
    /// To what these are in at a path, or to the documents.
    Up(Option<String>),
}

/// The only option there is.
fn path(name: &str, options: &Options<'_>) -> Result<Option<String>> {
    let mut path = None;
    for (option, value) in options.all() {
        match (option.as_str(), value) {
            ("path", Value::String(value)) => path = Some(value.clone()),
            (_, Value::String(_)) => {
                return Err(unparsable(format!("Unknown key for a VALUE_STRING in [{name}]: [{option}].")));
            }
            _ => return Err(unparsable(format!("Unexpected token {} in [{name}].", token(value)))),
        }
    }
    Ok(path)
}

impl Nested {
    pub fn down(name: &str, options: &Options<'_>) -> Result<Self> {
        match path(name, options)? {
            Some(path) => Ok(Self::Down(path)),
            None => Err(unparsable(format!("Missing [path] field for nested aggregation [{name}]"))),
        }
    }

    pub fn up(name: &str, options: &Options<'_>) -> Result<Self> {
        Ok(Self::Up(path(name, options)?))
    }

    fn kind(&self) -> &'static str {
        match self {
            Self::Down(_) => "nested",
            Self::Up(_) => "reverse_nested",
        }
    }

    /// Where it leads to in an index.
    fn target(&self, binding: &Binding<'_>) -> Result<Target> {
        let levels = binding.root.builder.mapper().levels();
        let number = |path: &str| levels.iter().position(|level| *level.path == *path);
        let from = binding.ctx.builder.level();
        match self {
            Self::Down(path) => {
                let Some(to) = number(path) else { return Ok(Target::Nowhere) };
                let mut above = levels[to].above;
                while above.is_some() && above != from {
                    above = above.and_then(|above| levels[above].above);
                }
                // There is nothing of what is further out, nor of the same.
                Ok(if above == from { Target::Objects { from, to } } else { Target::Nowhere })
            }
            // Of what is not mapped there is nothing to go back from.
            Self::Up(_) if from.is_none() => Ok(Target::Nowhere),
            Self::Up(None) => Ok(Target::Around { from, to: None }),
            Self::Up(Some(path)) => {
                let (to, mut around) = (number(path), from);
                while around.is_some() && around != to {
                    around = around.and_then(|around| levels[around].above);
                }
                if around.is_none() {
                    let scope = from.map_or("", |from| &*levels[from].path);
                    return Err(refused(format!(
                        "Reverse nested path [{path}] is not a parent of the current nested scope [{scope}]"
                    )));
                }
                Ok(Target::Around { from, to })
            }
        }
    }
}

/// The numbers of the levels it leads from and to, `None` for documents.
#[derive(Clone, Copy)]
enum Target {
    Objects { from: Option<usize>, to: usize },
    Around { from: Option<usize>, to: Option<usize> },
    Nowhere,
}

impl Aggregation for Nested {
    fn bind(&self, binding: &Binding<'_>, _: &Agg) -> Result<Box<dyn Bound>> {
        Ok(Box::new(BoundNested(self.target(binding)?)))
    }

    fn context(&self, binding: &Binding<'_>) -> Result<Option<Arc<QueryContext>>> {
        Ok(match self.target(binding)? {
            Target::Objects { to, .. } | Target::Around { to: Some(to), .. } => {
                Some(binding.root.levels[to].clone())
            }
            Target::Around { to: None, .. } => Some(binding.root.clone()),
            // What follows may still be about fields of these.
            Target::Nowhere => match self {
                Self::Up(Some(path)) => {
                    let levels = binding.root.builder.mapper().levels();
                    let number = levels.iter().position(|level| *level.path == **path);
                    number.map(|number| binding.root.levels[number].clone())
                }
                _ => None,
            },
        })
    }

    fn merge(&self, parts: Vec<Partial>, subs: &Level) -> Result<Partial> {
        join_group(parts, subs)
    }

    fn finish(&self, part: Partial, agg: &Agg, finishing: &Finishing<'_>) -> Result<Answer> {
        finish_group(self.kind(), part, agg, finishing)
    }

    fn is_single_bucket(&self) -> bool {
        true
    }

    fn check(&self, agg: &Agg, above: &[&Agg]) -> Result<()> {
        if matches!(self, Self::Up(_)) && !above.iter().any(|agg| agg.kind == "nested") {
            return Err(refused(format!(
                "Reverse nested aggregation [{}] can only be used inside a [nested] aggregation",
                agg.name
            )));
        }
        Ok(())
    }
}

struct BoundNested(Target);

impl Bound for BoundNested {
    fn inside(&self, segment: &Segment<'_>) -> Result<Inside> {
        let documents = segment.documents();
        let to = match self.0 {
            Target::Objects { to, .. } | Target::Around { to: Some(to), .. } => to,
            Target::Around { to: None, .. } => return Ok(Inside::Documents),
            Target::Nowhere => return Ok(Inside::Nothing),
        };
        let Some(levels) = documents.split.levels() else { return Ok(Inside::Nothing) };
        let Some(way) = levels.way(None, to, documents.reader.segment_id())? else {
            return Ok(Inside::Nothing);
        };
        Ok(levels.level(to)?.map_or(Inside::Nothing, |level| Inside::Objects(level.clone(), way)))
    }

    fn collector(&self, segment: &Segment<'_>, subs: Subs) -> Result<Box<dyn Collector>> {
        let documents = segment.documents();
        let room =
            Room { subs, counts: Vec::new(), docs: Vec::new(), owners: Vec::new(), scores: Vec::new() };
        let back = |to: Option<usize>| documents.doc_counts.filter(|_| to.is_none()).cloned();
        let Some(levels) = documents.split.levels() else { return Ok(Box::new(Nothing)) };
        match self.0 {
            Target::Objects { from, to } => {
                let Some(way) = levels.way(from, to, segment.reader.segment_id())? else {
                    return Ok(Box::new(Nothing));
                };
                Ok(Box::new(Down { way, room, budget: segment.budget.clone() }))
            }
            Target::Around { from, to } if from == to => Ok(Box::new(Up { way: None, ..Up::new(room) })),
            Target::Around { from, to } => {
                let id = documents.reader.segment_id();
                let around = match to {
                    None => Some(id),
                    Some(to) => match (levels.way(None, to, id)?, levels.level(to)?) {
                        (Some(way), Some(level)) => Some(level.segment(&way).segment_id()),
                        _ => None,
                    },
                };
                let way = match (around, from) {
                    (Some(around), Some(from)) => levels.way(to, from, around)?,
                    _ => None,
                };
                let Some(way) = way else { return Ok(Box::new(Nothing)) };
                Ok(Box::new(Up { way: Some(way), doc_counts: back(to), ..Up::new(room) }))
            }
            Target::Nowhere => Ok(Box::new(Nothing)),
        }
    }
}

/// Where there are no such objects.
struct Nothing;

impl Collector for Nothing {
    fn collect(&mut self, _: &Block<'_>) -> Result<()> {
        Ok(())
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        Ok(owners.iter().map(|_| Partial::Group(Box::default())).collect())
    }

    fn peek(&mut self, owners: &[u32], steps: &[usize], _: Option<&str>) -> Result<Vec<f64>> {
        Ok(vec![if steps.is_empty() { 0.0 } else { f64::NAN }; owners.len()])
    }
}

/// One bucket for each of the parent, with the same number, and the block
/// that is being made for what is below.
struct Room {
    subs: Subs,
    counts: Vec<u64>,
    docs: Vec<DocId>,
    owners: Vec<u32>,
    scores: Vec<f32>,
}

impl Room {
    fn push(&mut self, doc: DocId, owner: u32, score: Option<f32>) {
        self.docs.push(doc);
        self.owners.push(owner);
        self.scores.extend(score);
    }

    /// `weights` are what each document stands for, if not for one.
    fn hand_on(&mut self, buckets: u32, weights: Option<&[u32]>) -> Result<()> {
        if self.docs.is_empty() {
            return Ok(());
        }
        let result = self.subs.collect(&Block {
            docs: &self.docs,
            owners: Owners::Each(&self.owners),
            buckets,
            scores: (!self.scores.is_empty()).then_some(&self.scores[..]),
            weights,
        });
        self.docs.clear();
        self.owners.clear();
        self.scores.clear();
        result
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        let count = |owner: &u32| self.counts.get(*owner as usize).copied().unwrap_or(0);
        let counts: Vec<u64> = owners.iter().map(count).collect();
        let subs = self.subs.finish(owners)?;
        let group = |(count, subs)| Partial::Group(Box::new(Group { count, subs }));
        Ok(counts.into_iter().zip(subs).map(group).collect())
    }

    fn peek(&mut self, owners: &[u32], steps: &[usize], property: Option<&str>) -> Result<Vec<f64>> {
        if !steps.is_empty() {
            return self.subs.peek(owners, steps, property);
        }
        let count = |owner: &u32| self.counts.get(*owner as usize).copied().unwrap_or(0) as f64;
        Ok(owners.iter().map(count).collect())
    }
}

struct Down {
    way: Way,
    room: Room,
    budget: Arc<Budget>,
}

impl Collector for Down {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        let Self { way, room, budget } = self;
        grow(&mut room.counts, block.buckets);
        let (mut at, mut objects) = (0, 0);
        // Where the objects of the document after the last one start.
        let mut next = None;
        while at < block.docs.len() {
            let doc = block.docs[at];
            let same = block.docs[at..].iter().take_while(|other| **other == doc).count();
            let start = match next {
                Some((of, start)) if of == doc => start,
                _ => way.first(doc),
            };
            let end = way.first(doc + 1);
            next = Some((doc + 1, end));
            for at in at..at + same {
                room.counts[block.owners.of(at) as usize] += u64::from(end - start);
            }
            objects += (end - start) as usize * same;
            if !room.subs.is_empty() {
                // In ascending order, once for each bucket.
                for object in start..end {
                    for at in at..at + same {
                        room.push(object, block.owners.of(at), block.scores.map(|scores| scores[at]));
                    }
                    if room.docs.len() >= BLOCK {
                        room.hand_on(block.buckets, None)?;
                    }
                }
            }
            at += same;
        }
        budget.work(objects)?;
        room.hand_on(block.buckets, None)
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        self.room.finish(owners)
    }

    fn peek(&mut self, owners: &[u32], steps: &[usize], property: Option<&str>) -> Result<Vec<f64>> {
        self.room.peek(owners, steps, property)
    }
}

struct Up {
    /// `None` leads to the objects themselves.
    way: Option<Way>,
    /// If it leads to documents that may stand for several.
    doc_counts: Option<DocCounts>,
    weights: Vec<u32>,
    room: Room,
    /// By bucket, one more than the last document it got.
    last: Vec<DocId>,
    parents: Vec<DocId>,
    wide: Vec<u64>,
}

impl Up {
    fn new(room: Room) -> Self {
        Self {
            way: None,
            doc_counts: None,
            weights: Vec::new(),
            room,
            last: Vec::new(),
            parents: Vec::new(),
            wide: Vec::new(),
        }
    }
}

impl Collector for Up {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        let Self { way, doc_counts, weights, room, last, parents, wide } = self;
        grow(&mut room.counts, block.buckets);
        grow(last, block.buckets);
        parents.clear();
        parents.extend_from_slice(block.docs);
        if let Some(way) = way {
            way.parents(parents, wide);
        }
        // They come in ascending order, so those of a bucket that are the
        // same follow each other.
        for (at, &parent) in parents.iter().enumerate() {
            let owner = block.owners.of(at);
            let last = &mut last[owner as usize];
            if *last != parent + 1 {
                *last = parent + 1;
                room.push(parent, owner, block.scores.map(|scores| scores[at]));
            }
        }
        let weights = doc_counts.as_ref().map(|counts| {
            counts.of(&room.docs, weights);
            &weights[..]
        });
        for (at, owner) in room.owners.iter().enumerate() {
            room.counts[*owner as usize] += weights.map_or(1, |weights| u64::from(weights[at]));
        }
        room.hand_on(block.buckets, weights)
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        self.room.finish(owners)
    }

    fn peek(&mut self, owners: &[u32], steps: &[usize], property: Option<&str>) -> Result<Vec<f64>> {
        self.room.peek(owners, steps, property)
    }
}
