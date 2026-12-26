//! Shingles that are looked for as the words of a field.
//!
//! A field may have shingles and no single words, and where it has both a
//! shingle can be asked for by itself. The index holds words and where they
//! stand, so a shingle is found as its words side by side. Where words were
//! dropped from the typed text, Elasticsearch has a filler in the shingles
//! beside them. The index does not tell what was dropped, so here anything
//! may stand in such a gap.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use tantivy::fieldnorm::FieldNormReader;
use tantivy::query::Bm25StatisticsProvider;
use tantivy::schema::{Field, Schema};
use tantivy::{DocId, Score, SegmentReader, TERMINATED, Term};

use super::full_text::Typed;
use super::phrases::{Loose, few_repeats};
use super::places::{Detail, Words};
use super::positions::{Pattern, Shape, Wanted, seek_all};
use super::shingles::{ENOUGH_LOOKED_AT, MOST_ASKED, Made, held_in, lengths_by_shingles, tokens_in};
use super::similarity::{FieldStats, Similarity, idf, lengths};
use super::sums::{Known, mark};
use crate::describe::value_of;
use crate::together::Segments;

/// Longer shingles add nothing to a score, unless none is shorter.
const LONGEST: usize = 16;

/// Documents of a segment that are looked at for how common a beginning is.
const LOOKED_AT: u32 = 4096;

/// How many beginnings a word has together with those after it, or nearly.
/// It hardly matters to a length of one.
const BEGINNINGS: Score = 16.0;

/// Ways to write one shingle whose documents are counted.
const MOST_WAYS: usize = 64;

/// The typed shingles that begin in one place.
#[derive(Debug, Clone)]
pub(super) struct Start {
    /// How far into the typed text.
    at: usize,
    /// The words of the longest, and how far into it they are.
    pub words: Vec<(usize, Wanted)>,
    each: Vec<Size>,
}

#[derive(Debug, Clone, Copy)]
struct Size {
    places: usize,
    /// How many of these have a word.
    words: usize,
}

impl Start {
    /// A single shingle as the index would have it as a word.
    pub fn written(field: Field, text: &str, indexed: Made) -> Self {
        let places = text.split(' ').count();
        let words = text.split(' ').enumerate().filter(|(_, word)| *word != FILLER);
        let term = |(at, word)| (at, Wanted::These(vec![Term::from_field_text(field, word)]));
        let words: Vec<_> = words.map(term).collect();
        let is_one = places > 1 && indexed.has(places) && !words.is_empty();
        let each = is_one.then_some(Size { places, words: words.len() }).into_iter().collect();
        Self { at: 0, words, each }
    }

    /// The same for a word that was typed.
    pub fn of_step(field: Field, step: &Typed, indexed: Made) -> Self {
        let mut place = match word(step).map(Wanted::terms) {
            Some([only]) => Self::written(field, &value_of(only), indexed),
            _ => Self { at: 0, words: Vec::new(), each: Vec::new() },
        };
        place.at = step.at;
        place
    }

    /// How many places the shortest has.
    pub fn size(&self) -> usize {
        self.each.first().map_or(0, |size| size.places)
    }

    /// Each shingle as one word.
    pub fn joined(&self, field: Field) -> Vec<Term> {
        self.texts().map(|text| Term::from_field_text(field, &text)).collect()
    }

    /// Whether no document can have any of them.
    pub fn is_empty(&self) -> bool {
        self.each.is_empty()
    }

    /// The words every document with one of them has.
    fn shortest(&self) -> &[(usize, Wanted)] {
        &self.words[..self.each.first().map_or(0, |size| size.words)]
    }

    fn shingles(&self) -> impl Iterator<Item = &[(usize, Wanted)]> {
        self.each.iter().map(|size| &self.words[..size.words])
    }

    fn texts(&self) -> impl Iterator<Item = String> {
        self.each.iter().map(|size| {
            let mut places = vec![FILLER.to_string(); size.places.min(100)];
            for (at, word) in &self.words[..size.words] {
                if let Some(place) = places.get_mut(*at) {
                    *place = word.text();
                }
            }
            places.join(" ")
        })
    }

    /// How long the shortest is as it was typed, if its words are known or
    /// are the beginnings of others.
    pub fn letters(&self) -> usize {
        let text = self.texts().next().unwrap_or_default();
        text.strip_suffix('*').unwrap_or(&text).chars().count()
    }

    fn try_map<E>(&self, map: impl Fn(&Wanted) -> Result<Wanted, E>) -> Result<Self, E> {
        let words = self.words.iter().map(|(at, words)| Ok((*at, map(words)?)));
        Ok(Self { at: self.at, words: words.collect::<Result<_, E>>()?, each: self.each.clone() })
    }
}

/// Stands for a dropped word.
pub(super) const FILLER: &str = "_";

impl Typed {
    pub fn is_one_word(&self) -> bool {
        word(self).is_some()
    }
}

/// What was typed in one step, if no way to write it takes several words.
fn word(step: &Typed) -> Option<&Wanted> {
    match (step.length, &step.ways[..]) {
        (1, [way]) => match &way[..] {
            [(0, word)] => Some(word),
            _ => None,
        },
        _ => None,
    }
}

/// The shingles that `typed` makes of a text which takes up so many places,
/// by where they begin. Only those that are `indexed` too are any use, but a
/// place counts as one also where there are none of these. Words that stand
/// for several others are in no shingle.
pub(super) fn starts(steps: &[Typed], end: usize, typed: Made, indexed: Made) -> Vec<Start> {
    let reach = typed.sizes.max;
    let mut out = Vec::new();
    let mut begin = 0;
    for run in steps.split_inclusive(|step| word(step).is_none()) {
        let (is_first, is_last) = (begin == 0, begin + run.len() == steps.len());
        begin += run.len();
        let words: Vec<(usize, &Wanted)> =
            run.iter().filter_map(|step| Some((step.at, word(step)?))).collect();
        let (Some((first, _)), Some((last, _))) = (words.first(), words.last()) else { continue };
        let from = if is_first { first.saturating_sub(reach - 1) } else { *first };
        let to = if is_last && words.len() == run.len() { end.max(last + 1) } else { last + 1 };
        for at in from..=*last {
            let words = &words[words.partition_point(|(place, _)| *place < at)..];
            let sizes = typed.each().take_while(|size| at + size <= to);
            let has_words = |size: &usize| words.first().is_some_and(|(place, _)| *place < at + size);
            let sizes: Vec<usize> = sizes.filter(has_words).collect();
            if sizes.is_empty() {
                continue;
            }
            let within = |size: usize| words.partition_point(|(place, _)| *place < at + size);
            let sizes = sizes.into_iter().filter(|size| indexed.has(*size));
            let mut each: Vec<Size> = sizes.map(|size| Size { places: size, words: within(size) }).collect();
            let shortest = each.first().map_or(0, |size| size.words);
            each.retain(|size| size.words <= shortest.max(LONGEST));
            let longest = each.last().map_or(0, |size| size.words);
            let words = words[..longest].iter().map(|(place, word)| (place - at, (*word).clone()));
            out.push(Start { at, words: words.collect(), each });
        }
    }
    out
}

/// Words side by side that are one or more words of a field with shingles.
/// Each of these takes up one place, however many it is made of.
pub(super) struct Run {
    /// How far into the typed text.
    pub at: usize,
    /// How far into the run each is. None if no document can have it.
    pub words: Vec<(usize, Wanted)>,
    /// How many words of the field they may be.
    pub tokens: Vec<usize>,
    /// How few would say the same, if they could.
    pub fewest: usize,
}

impl From<Start> for Run {
    fn from(start: Start) -> Self {
        let words = if start.is_empty() { Vec::new() } else { start.words };
        Self { at: start.at, words, tokens: vec![1], fewest: 1 }
    }
}

/// What stands for a text that takes up so many places, where shingles are
/// looked for one by one. One that is longer than the shortest goes over the
/// place where the next begins, so there all of the text stays together. Only
/// its last word can then be a long one: after it nothing else follows in the
/// next place.
pub(super) fn runs(steps: &[Typed], end: usize, typed: Made, indexed: Made) -> Vec<Run> {
    let words: Option<Vec<(usize, &Wanted)>> =
        steps.iter().map(|step| Some((step.at, word(step)?))).collect();
    let words = words.unwrap_or_default();
    let shortest = if typed.words { 1 } else { typed.sizes.min };
    let (first, end) = match (words.first(), words.last()) {
        (Some((first, _)), Some((last, _))) if typed.words => (*first, last + 1),
        (Some((first, _)), _) => (first.saturating_sub(shortest - 1), end),
        _ => return Vec::new(),
    };
    let places = (end - first + 1).saturating_sub(shortest);
    // How many places a longer shingle goes over.
    let longer = typed.sizes.min.max(shortest + 1) + 1 - shortest..=typed.sizes.max + 1 - shortest;
    if places < *longer.start() || longer.is_empty() {
        return starts(steps, end, typed, indexed).into_iter().map(Run::from).collect();
    }
    let has = |goes_over: usize| indexed.has(shortest + goes_over - 1);
    let last = longer.clone().rev().filter(|last| *last <= places).chain([1]);
    let last = last.filter(|last| has(*last) && (*last == places || has(1)));
    let tokens: Vec<usize> = last.map(|last| places + 1 - last).collect();
    let mut fewest = vec![0; places + 1];
    for place in 1..=places {
        let others = longer.clone().take_while(|over| *over <= place).map(|over| fewest[place - over]);
        fewest[place] = 1 + others.chain([fewest[place - 1]]).min().unwrap_or(0);
    }
    vec![Run {
        at: first,
        words: match tokens.is_empty() {
            false => words.into_iter().map(|(at, word)| (at - first, word.clone())).collect(),
            true => Vec::new(),
        },
        tokens,
        fewest: fewest[places],
    }]
}

/// Shingles in a field: any of those that begin in one place, or some of
/// each place one after the other.
#[derive(Debug, Clone)]
pub(super) struct Shingles {
    field: Field,
    made: Made,
    places: Vec<Start>,
    slop: u32,
    /// Whether the last one only begins, and all that it may become counts
    /// as one word. That is a word of the field which has the beginnings of
    /// all shingles.
    begun: bool,
}

impl Shingles {
    /// `places` are those that have any.
    pub fn new(field: Field, made: Made, places: Vec<Start>, slop: u32) -> Self {
        Self { field, made, places, slop, begun: false }
    }

    pub fn begun(self) -> Self {
        Self { begun: true, ..self }
    }

    /// Whether all it looks for is such a beginning.
    fn only_begins(&self) -> bool {
        self.begun && self.places.len() == 1
    }

    /// The runs of words of which any is enough, with how far into a run
    /// each word is, and how loose they may be.
    pub fn runs(&self) -> (Vec<Vec<(usize, &Wanted)>>, u32) {
        fn run(words: &[(usize, Wanted)]) -> impl Iterator<Item = (usize, &Wanted)> {
            words.iter().map(|(at, word)| (*at, word))
        }
        if let [only] = &self.places[..] {
            return (only.shingles().map(|words| run(words).collect()).collect(), 0);
        }
        let mut words = BTreeMap::new();
        for place in &self.places {
            words.extend(run(&place.words).map(|(at, word)| (place.at + at, word)));
        }
        (vec![words.into_iter().collect()], self.slop)
    }

    /// In how many documents each of the ways to write a shingle is, for the
    /// first of them.
    fn held(
        &self,
        segments: &Segments<'_>,
        stats: &FieldStats<'_>,
        words: &[(usize, Wanted)],
        looked_at: &mut u64,
    ) -> tantivy::Result<Vec<u64>> {
        if let [(_, only)] = words {
            return only.terms().iter().map(|term| stats.doc_freq(term)).collect();
        }
        let mut ways: Vec<Vec<(usize, Term)>> = vec![Vec::new()];
        for (at, words) in words {
            let longer = |way: &Vec<(usize, Term)>, term: &Term| {
                way.iter().cloned().chain([(*at, term.clone())]).collect()
            };
            let all = ways.iter().flat_map(|way| words.terms().iter().map(move |term| longer(way, term)));
            ways = all.take(MOST_WAYS).collect();
        }
        let mut held = Vec::with_capacity(ways.len());
        for way in ways {
            if *looked_at >= ENOUGH_LOOKED_AT {
                break;
            }
            let (documents, looked) = held_in(segments, &way)?;
            *looked_at += looked;
            held.push(documents);
        }
        Ok(held)
    }
}

/// In how many documents any of some words stands in each of these places.
/// Where many documents may be such, it is an estimate from the first.
fn held_together(segments: &Segments<'_>, field: Field, words: &[(usize, Wanted)]) -> tantivy::Result<u64> {
    static HELD: LazyLock<Known<u32>> = LazyLock::new(|| Known::new(|_| 0));
    let mark = mark(&words);
    let count = |segment: &SegmentReader| {
        let mut all = SideBySide::open(segment, words)?;
        let (mut found, mut begin, mut doc) = (0, Vec::new(), 0);
        for _ in 0..LOOKED_AT {
            doc = all.seek_to(doc);
            if doc == TERMINATED {
                return Ok(found);
            }
            all.begin(&mut begin);
            found += u32::from(!begin.is_empty());
            doc += 1;
        }
        Ok((u64::from(found) * u64::from(segment.max_doc()) / u64::from(doc)) as u32)
    };
    let held = segments.recall(
        |segment| HELD.get(segment, field, mark).map(|held| *held),
        |segment| Ok(*HELD.get_or(segment, field, mark, || count(segment))?),
    )?;
    Ok(held.into_iter().map(u64::from).sum())
}

impl Shape for Shingles {
    fn text(&self, schema: &Schema) -> String {
        let field = schema.get_field_name(self.field);
        if let [only] = &self.places[..] {
            let texts: Vec<String> = only.texts().map(|text| format!("{field}:{text}")).collect();
            return if texts.len() == 1 { texts.concat() } else { format!("Synonym({})", texts.join(" ")) };
        }
        let texts = self.places.iter().map(|place| {
            let texts: Vec<String> = place.texts().collect();
            if texts.len() == 1 { texts.concat() } else { format!("({})", texts.join(" ")) }
        });
        let slop = if self.slop > 0 { format!("~{}", self.slop) } else { String::new() };
        format!("{field}:\"{}\"{slop}", texts.collect::<Vec<_>>().join(" "))
    }

    fn field(&self) -> Option<Field> {
        Some(self.field)
    }

    fn is_open(&self) -> bool {
        self.places.iter().any(|place| place.words.iter().any(|(_, words)| words.is_open()))
    }

    fn resolve(&self, segments: &Segments<'_>) -> tantivy::Result<Self> {
        let places = self.places.iter().map(|place| place.try_map(|words| words.resolve(segments)));
        let places = places.collect::<tantivy::Result<_>>()?;
        Ok(Self { places, ..self.clone() })
    }

    fn lengths(&self, segment: &SegmentReader, field: Field) -> tantivy::Result<FieldNormReader> {
        // That field does not keep any.
        if self.only_begins() {
            return Ok(FieldNormReader::constant(segment.max_doc(), 1));
        }
        match self.made.words {
            true => lengths(segment, field),
            false => lengths_by_shingles(segment, field, self.made.sizes.min),
        }
    }

    fn similarity(&self, segments: &Segments<'_>) -> tantivy::Result<Option<Similarity>> {
        let stats = FieldStats::new(segments.searcher(), segments.statistics(), self.field)?;
        let last = self.places.last().filter(|_| self.begun);
        let begun = match last {
            Some(last) => stats.idf(held_together(segments, self.field, last.shortest())?),
            None => 0.0,
        };
        if self.only_begins() {
            return Ok(Some(Similarity::new(begun, stats.average() * BEGINNINGS)));
        }
        let tokens = tokens_in(segments, self.field, self.made.sizes)?;
        let (docs, all) = match self.made.words {
            true => (stats.docs(), stats.tokens() + tokens.shingles),
            false => (tokens.documents, tokens.shingles),
        };
        let mut looked_at = 0;
        // In a single place all documents with a longer shingle have the
        // shortest too.
        let asked: Vec<_> = match &self.places[..] {
            [only] => vec![only.shortest()],
            places => {
                let whole = places.len() - usize::from(self.begun);
                places[..whole].iter().flat_map(Start::shingles).collect()
            }
        };
        let (mut worth, mut counted) = (0.0, 0);
        for shingle in asked.iter().take(MOST_ASKED) {
            let held = self.held(segments, &stats, shingle, &mut looked_at)?;
            if held.is_empty() {
                break;
            }
            counted += 1;
            let weigh = |held: u64| idf(held.min(docs), docs);
            worth += match held.iter().max() {
                // In a single place they are ways to write the same.
                Some(most) if self.places.len() == 1 => weigh(*most),
                // What occurs nowhere counts nothing, as for words.
                _ => held.into_iter().filter(|held| *held > 0).map(weigh).sum(),
            };
        }
        // The rest of a very long phrase is taken to be like its beginning.
        let worth = worth * asked.len() as Score / counted.max(1) as Score + begun;
        let average = all.max(1) as Score / docs.max(1) as Score;
        let lengths = segments.searcher().schema().get_field_entry(self.field).has_fieldnorms();
        let fewer = if self.made.words || !lengths { 0 } else { self.made.sizes.min as u32 - 1 };
        Ok(Some(Similarity::shortened(worth, average, fewer)))
    }

    fn terms(&self) -> Vec<Term> {
        let words = self.places.iter().flat_map(|place| &place.words);
        words.flat_map(|(_, words)| words.terms()).cloned().collect()
    }

    fn typed<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        for (_, words) in self.places.iter().flat_map(|place| &place.words) {
            words.typed(visitor);
        }
    }

    fn open(&self, segment: &SegmentReader) -> tantivy::Result<Box<dyn Pattern>> {
        let [only] = &self.places[..] else { return self.one_after_the_other(segment) };
        let shortest = only.shortest().len();
        let mut longer = Vec::new();
        let mut from = shortest;
        for size in only.each.iter().skip(1) {
            let words = only.words[from..size.words].iter();
            let words =
                words.map(|(at, words)| Ok((*at as u32, Words::open(segment, words, Detail::Places)?)));
            longer.push(words.collect::<tantivy::Result<Vec<_>>>()?);
            from = size.words;
        }
        Ok(Box::new(AnyOfThem {
            shortest: SideBySide::open(segment, only.shortest())?,
            longer,
            doc: TERMINATED,
            begin: Vec::new(),
            read: Vec::new(),
        }))
    }
}

impl Shingles {
    fn one_after_the_other(&self, segment: &SegmentReader) -> tantivy::Result<Box<dyn Pattern>> {
        if self.slop == 0 {
            // Where all of them stand one after the other all words do. The
            // last one may only have begun, which its own place knows.
            let mut words = BTreeMap::new();
            for place in &self.places {
                words.extend(place.words.iter().map(|(at, word)| (place.at + at, word.clone())));
            }
            let first = self.places.first().map_or(0, |place| place.at);
            let words: Vec<_> = words.into_iter().map(|(at, word)| (at - first, word)).collect();
            let times = self.places.first().map_or(1, |place| place.each.len().max(1));
            return Ok(Box::new(AllOfThem {
                all: SideBySide::open(segment, &words)?,
                times: times as u32,
                begin: Vec::new(),
            }));
        }
        let shingles: Vec<Vec<_>> = self.places.iter().map(|place| place.shingles().collect()).collect();
        let shingles: Vec<&[_]> = shingles.iter().map(Vec::as_slice).collect();
        let groups = few_repeats(&shingles)?;
        let first = self.places.first().map_or(0, |place| place.at);
        let offsets = self.places.iter().map(|place| (place.at - first) as i64).collect();
        let each = self.places.iter().map(|place| SideBySide::open(segment, place.shortest()));
        Ok(Box::new(NearEachOther {
            each: each.collect::<tantivy::Result<_>>()?,
            begin: vec![Vec::new(); self.places.len()],
            loose: Loose::new(offsets, (0..self.places.len()).collect(), groups, i64::from(self.slop)),
        }))
    }
}

/// Words that all stand in their places.
struct SideBySide {
    /// How far each is from the beginning. The rarest first, so that the
    /// others are only ever sought.
    words: Vec<(u32, Words)>,
    read: Vec<u32>,
}

impl SideBySide {
    fn open(segment: &SegmentReader, words: &[(usize, Wanted)]) -> tantivy::Result<Self> {
        let words =
            words.iter().map(|(at, words)| Ok((*at as u32, Words::open(segment, words, Detail::Places)?)));
        let mut words = words.collect::<tantivy::Result<Vec<_>>>()?;
        words.sort_by_key(|(_, words)| words.size());
        Ok(Self { words, read: Vec::new() })
    }

    fn seek_to(&mut self, target: DocId) -> DocId {
        seek_all(&mut self.words, target, |(_, words), target| words.seek_to(target))
    }

    fn size(&self) -> u32 {
        self.words.first().map_or(0, |(_, words)| words.size())
    }

    fn at_most(&self) -> u32 {
        self.words.iter().map(|(_, words)| words.frequency()).min().unwrap_or(0)
    }

    /// Where they do in the current document.
    fn begin(&mut self, begin: &mut Vec<u32>) {
        begin.clear();
        let Some(((offset, first), rest)) = self.words.split_first_mut() else { return };
        first.positions(&mut self.read);
        begin.extend(self.read.iter().filter_map(|at| at.checked_sub(*offset)));
        begin.dedup();
        for (offset, words) in rest {
            if begin.is_empty() {
                return;
            }
            words.positions(&mut self.read);
            keep_followed(begin, &self.read, *offset);
        }
    }
}

/// Keeps the places with a word so far after them.
fn keep_followed(begin: &mut Vec<u32>, words: &[u32], offset: u32) {
    let mut next = 0;
    begin.retain(|start| {
        let wanted = start + offset;
        while words.get(next).is_some_and(|at| *at < wanted) {
            next += 1;
        }
        words.get(next) == Some(&wanted)
    });
}

/// Any of the shingles that begin in one place. A document with one of them
/// has the shortest.
struct AnyOfThem {
    shortest: SideBySide,
    /// The words each has more than the one before.
    longer: Vec<Vec<(u32, Words)>>,
    doc: DocId,
    begin: Vec<u32>,
    read: Vec<u32>,
}

impl Pattern for AnyOfThem {
    fn seek_to(&mut self, target: DocId) -> DocId {
        self.doc = self.shortest.seek_to(target);
        self.doc
    }

    fn size(&self) -> u32 {
        self.shortest.size()
    }

    fn at_most(&self) -> Score {
        self.shortest.at_most() as Score * (1 + self.longer.len()) as Score
    }

    fn frequency(&mut self) -> Score {
        self.shortest.begin(&mut self.begin);
        let mut frequency = self.begin.len();
        for more in &mut self.longer {
            for (offset, words) in more {
                if self.begin.is_empty() || words.seek_to(self.doc) != self.doc {
                    return frequency as Score;
                }
                words.positions(&mut self.read);
                keep_followed(&mut self.begin, &self.read, *offset);
            }
            frequency += self.begin.len();
        }
        frequency as Score
    }

    fn matches(&mut self) -> bool {
        self.shortest.begin(&mut self.begin);
        !self.begin.is_empty()
    }
}

/// The shingles of all places where they were typed. Each of those that
/// begin first counts.
struct AllOfThem {
    all: SideBySide,
    times: u32,
    begin: Vec<u32>,
}

impl Pattern for AllOfThem {
    fn seek_to(&mut self, target: DocId) -> DocId {
        self.all.seek_to(target)
    }

    fn size(&self) -> u32 {
        self.all.size()
    }

    fn at_most(&self) -> Score {
        self.all.at_most() as Score * self.times as Score
    }

    fn frequency(&mut self) -> Score {
        self.all.begin(&mut self.begin);
        self.begin.len() as Score * self.times as Score
    }
}

/// A shingle of each place, not far from where it was typed.
struct NearEachOther {
    each: Vec<SideBySide>,
    begin: Vec<Vec<u32>>,
    loose: Loose,
}

impl NearEachOther {
    fn read(&mut self) {
        for (each, begin) in self.each.iter_mut().zip(&mut self.begin) {
            each.begin(begin);
        }
    }
}

impl Pattern for NearEachOther {
    fn seek_to(&mut self, target: DocId) -> DocId {
        seek_all(&mut self.each, target, SideBySide::seek_to)
    }

    fn size(&self) -> u32 {
        self.each.iter().map(SideBySide::size).min().unwrap_or(0)
    }

    fn at_most(&self) -> Score {
        // Every match uses up one shingle of a place.
        self.loose.at_most(self.each.iter().map(|each| u64::from(each.at_most())).sum())
    }

    fn frequency(&mut self) -> Score {
        self.read();
        self.loose.frequency(&self.begin, Score::INFINITY)
    }

    fn matches(&mut self) -> bool {
        self.read();
        self.loose.frequency(&self.begin, 0.0) > 0.0
    }
}
