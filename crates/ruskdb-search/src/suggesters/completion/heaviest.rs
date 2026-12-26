//! Finds the heaviest texts among stretches of terms, across all segments,
//! without looking at the others.

use std::cmp::Ordering;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use ruskdb_common::{Error, Result};
use ruskdb_split::completion::{Chunk, Key, Weights};
use tantivy::schema::IndexRecordOption;
use tantivy::{DocId, DocSet, InvertedIndexReader, SegmentReader, TERMINATED};

use super::contexts::Within;
use super::walk::Stretch;

/// How much a text counts of which more is wanted than its weight.
fn score(weight: u32, boost: u32) -> f32 {
    match (weight, boost) {
        (weight, 0) => weight as f32,
        (0, boost) => boost as f32,
        _ => weight as f32 * boost as f32,
    }
}

/// A term, or a chunk of which none counts more.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Next {
    score: f32,
    /// The first one of a chunk.
    term: u64,
    /// The place of the chunk among those of the run.
    chunk: Option<usize>,
}

impl Eq for Next {}

impl Ord for Next {
    fn cmp(&self, other: &Self) -> Ordering {
        let order = self.score.total_cmp(&other.score);
        order.then(other.term.cmp(&self.term)).then(self.chunk.is_some().cmp(&other.chunk.is_some()))
    }
}

impl PartialOrd for Next {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// The field of a segment.
pub(super) struct Segment<'a> {
    pub reader: &'a SegmentReader,
    pub index: Arc<InvertedIndexReader>,
    pub weights: Weights,
}

/// The terms of a segment that are wanted, all with the same context. They
/// come one after the other, the heaviest first.
pub(super) struct Run {
    within: Option<Within>,
    stretches: Vec<Stretch>,
    /// The chunks that they lie in, each with the stretches it has part of.
    chunks: Vec<(Chunk, Range<usize>)>,
    next: BinaryHeap<Next>,
}

impl Run {
    /// `stretches` are in the order of their terms, and there are some.
    pub fn new(segment: &Segment<'_>, within: Option<Within>, stretches: Vec<Stretch>) -> Result<Self> {
        let mut run = Self { within, stretches, chunks: Vec::new(), next: BinaryHeap::new() };
        let (Some(first), Some(last)) = (run.stretches.first(), run.stretches.last()) else { return Ok(run) };
        let mut from = 0;
        for chunk in segment.weights.chunks(first.terms.start..last.terms.end)? {
            while run.stretches[from].terms.end <= chunk.terms.start {
                from += 1;
            }
            let among = run.stretches[from..].iter().take_while(|some| some.terms.start < chunk.terms.end);
            let (mut end, mut boost) = (from, None);
            for some in among {
                boost = boost.max(Some(some.boost));
                end += 1;
            }
            if let Some(boost) = boost {
                let term = run.stretches[from].terms.start.max(chunk.terms.start);
                let place = Some(run.chunks.len());
                run.next.push(Next { score: score(chunk.greatest, boost), term, chunk: place });
                run.chunks.push((chunk, from..end));
            }
        }
        Ok(run)
    }

    /// The best term that has not been taken.
    fn best(&mut self, segment: &Segment<'_>) -> Result<Option<Next>> {
        while let Some(&next) = self.next.peek() {
            let Some(place) = next.chunk else { break };
            self.next.pop();
            let (chunk, among) = &self.chunks[place];
            let weights = segment.weights.of(chunk)?;
            for Stretch { terms, boost } in &self.stretches[among.clone()] {
                let terms = terms.start.max(chunk.terms.start)..terms.end.min(chunk.terms.end);
                self.next.extend(terms.map(|term| {
                    let weight = weights[(term - chunk.terms.start) as usize];
                    Next { score: score(weight, *boost), term, chunk: None }
                }));
            }
        }
        Ok(self.next.peek().copied())
    }

    /// The best term, taken apart far enough to be compared with those of
    /// others.
    pub fn head(&mut self, segment: &Segment<'_>) -> Result<Option<Head>> {
        let Some(best) = self.best(segment)? else { return Ok(None) };
        self.next.pop();
        let mut term = Vec::new();
        if !segment.index.terms().ord_to_term(best.term, &mut term).map_err(unreadable)? {
            return Err(Error::Index("a suggestion is not among the terms".into()));
        }
        let start = self.within.as_ref().map_or(0, |within| within.start.len());
        Ok(Some(Head { score: best.score, term, start, segment: 0, run: 0 }))
    }
}

fn unreadable(error: std::io::Error) -> Error {
    Error::Index(error.to_string())
}

/// The best term of a run.
pub(super) struct Head {
    score: f32,
    term: Vec<u8>,
    /// Where it goes on after its context.
    start: usize,
    segment: usize,
    run: usize,
}

impl Head {
    /// Says which run it is of.
    pub fn of(self, segment: usize, run: usize) -> Self {
        Self { segment, run, ..self }
    }

    /// Its words, weight and text.
    fn tail(&self) -> &[u8] {
        &self.term[self.start..]
    }

    /// What says the same in two segments, or in two contexts.
    fn is_same(&self, other: &Self) -> bool {
        self.score == other.score && self.tail() == other.tail()
    }
}

impl PartialEq for Head {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Head {}

impl Ord for Head {
    fn cmp(&self, other: &Self) -> Ordering {
        let place = |head: &Self| (head.segment, head.run);
        let order = self.score.total_cmp(&other.score);
        order.then_with(|| other.tail().cmp(self.tail())).then_with(|| place(other).cmp(&place(self)))
    }
}

impl PartialOrd for Head {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// A text that is suggested, and the document that has it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Chosen {
    pub text: String,
    pub score: f32,
    /// The segment and the document in it.
    pub place: (usize, DocId),
    /// Which of the contexts asked for it has, by their place in the mapping.
    pub contexts: BTreeSet<(u8, String)>,
}

/// The best `size` texts, of each document only its best. If `once` is set,
/// each text comes once, and a document that would have had it may come with
/// another. A text also counts as having come if its document has a better one.
pub(super) fn heaviest(
    segments: &[Segment<'_>],
    runs: Vec<Run>,
    heads: Vec<Head>,
    size: usize,
    once: bool,
) -> Result<Vec<Chosen>> {
    let mut runs = runs;
    let mut heads = BinaryHeap::from(heads);
    let mut chosen: Vec<Chosen> = Vec::new();
    let mut places: BTreeMap<(usize, DocId), usize> = BTreeMap::new();
    let mut texts: HashSet<String> = HashSet::new();
    let mut last: Option<Head> = None;
    while let Some(head) = heads.pop() {
        if chosen.len() == size && !last.as_ref().is_some_and(|last| last.is_same(&head)) {
            break;
        }
        let run = &mut runs[head.run];
        let segment = &segments[head.segment];
        heads.extend(run.head(segment)?.map(|next| next.of(head.segment, head.run)));
        let Key { text, .. } = Key::read(&head.term, run.within.is_some())?;
        let context = run.within.as_ref().map(|within| (within.place, within.value.clone()));
        let index = &segment.index;
        let Some(info) = index.terms().get(&head.term).map_err(unreadable)? else { continue };
        let postings = index.read_postings_from_terminfo(&info, IndexRecordOption::Basic);
        let mut postings = postings.map_err(|error| Error::Index(error.to_string()))?;
        let alive = segment.reader.alive_bitset();
        while postings.doc() != TERMINATED && chosen.len() < size && !(once && texts.contains(text)) {
            let doc = postings.doc();
            postings.advance();
            if alive.is_some_and(|alive| !alive.is_alive(doc)) {
                continue;
            }
            if once {
                texts.insert(text.to_string());
            }
            match places.entry((head.segment, doc)) {
                Entry::Occupied(known) => chosen[*known.get()].contexts.extend(context.clone()),
                Entry::Vacant(free) => {
                    let place = *free.key();
                    free.insert(chosen.len());
                    let contexts = context.iter().cloned().collect();
                    chosen.push(Chosen { text: text.to_string(), score: head.score, place, contexts });
                }
            }
        }
        // Of the others only those matter that have been chosen: they have
        // this context too.
        if let Some(context) = context {
            let from = (head.segment, postings.doc());
            for ((_, doc), known) in places.range(from..(head.segment, TERMINATED)) {
                if postings.doc() == *doc || (postings.doc() < *doc && postings.seek(*doc) == *doc) {
                    chosen[*known].contexts.insert(context.clone());
                }
            }
        }
        last = Some(head);
    }
    chosen.sort_by(|a, b| {
        b.score.total_cmp(&a.score).then_with(|| a.text.cmp(&b.text)).then_with(|| a.place.cmp(&b.place))
    });
    Ok(chosen)
}
