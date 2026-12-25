//! The documents with a point in an area.
//!
//! An index has a word for each cell of a grid over the earth that has
//! points, with the documents they are of. Cells inside of the area are
//! taken as they are, and of those across its edge the points are looked at.
//! The cells next to each other mostly are so in the dictionary as well, so
//! a few runs of words have all of an area and a little more.
//!
//! Where that would be more work than looking at every point, because the
//! area or the cells in between are many, every point is looked at. And if
//! another clause leaves few documents, only theirs are.

use std::ops::{Bound, RangeInclusive};
use std::sync::Arc;

use ruskdb_geo::{Area, Lies, Sieve};
use tantivy::columnar::{Cardinality, Column};
use tantivy::postings::TermInfo;
use tantivy::query::{
    BitSetDocSet, ConstScorer, EmptyScorer, EnableScoring, Explanation, Query, Scorer, Weight,
};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{
    COLLECT_BLOCK_BUFFER_LEN, DocId, DocSet, InvertedIndexReader, Score, SeekDangerResult, SegmentReader,
    TERMINATED, Term,
};
use tantivy_common::{BitSet, HasLen};

use crate::query::constant::no_match;
use crate::query::mishap::Mishap;
use crate::turn::Pace;

/// What things cost, in nanoseconds. Only how they compare matters.
mod cost {
    /// To begin a run of words in the dictionary.
    pub const SPAN: u64 = 40_000;
    /// To read a word and begin its documents.
    pub const CELL: u64 = 120;
    /// To take a document from a list.
    pub const DOC: u64 = 5;
    /// To find a document's point and look at it.
    pub const CHECK: u64 = 20;
    /// The same where all of them are looked at, one after another.
    pub const NEXT: u64 = 5;
}

#[derive(Debug, Clone)]
pub(crate) struct WithinQuery {
    /// The column with the points.
    column: String,
    /// Where cells are looked up, if they are.
    cells: Option<Field>,
    area: Arc<Area>,
    /// In words.
    text: Arc<str>,
    mishap: Mishap,
}

impl WithinQuery {
    pub fn new(column: &str, cells: Option<Field>, area: Area, text: String, mishap: Mishap) -> Self {
        Self { column: column.into(), cells, area: Arc::new(area), text: text.into(), mishap }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// `None` if no document of the segment has a point in the area.
    fn open(&self, segment: &SegmentReader) -> tantivy::Result<Option<Docs>> {
        let Some(column) = segment.fast_fields().column_opt::<i64>(&self.column)? else { return Ok(None) };
        let latitudes = self.area.latitudes();
        let is_apart = *latitudes.start() > column.max_value() || *latitudes.end() < column.min_value();
        if self.area.is_nothing() || is_apart {
            return Ok(None);
        }
        let points = Points { is_multi: column.get_cardinality() == Cardinality::Multivalued, column };
        let end = segment.max_doc();
        let every = u64::from(end) * cost::NEXT;
        let plan = match self.cells {
            // For so little it is not even worth to ask.
            Some(field) if every > cost::SPAN => {
                Plan::of(segment.inverted_index(field)?, field, &self.area, end)
                    .filter(|plan| plan.cost < every)
            }
            _ => None,
        };
        let (docs, patience) = match &plan {
            Some(plan) => (plan.docs.min(end), (plan.cost / cost::CHECK) as u32),
            None => (end, 0),
        };
        Ok(Some(Docs {
            area: self.area.clone(),
            points,
            end,
            plan,
            docs,
            patience,
            doc: 0,
            found: None,
            mishap: self.mishap.clone(),
            pace: Pace::new(),
        }))
    }
}

impl Query for WithinQuery {
    fn weight(&self, _: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(self.clone()))
    }
}

impl Weight for WithinQuery {
    fn scorer(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let Some(mut docs) = self.open(segment)? else { return Ok(Box::new(EmptyScorer)) };
        docs.go_on_from(0);
        Ok(Box::new(ConstScorer::new(docs, boost)))
    }

    fn scorer_danger(
        &self,
        segment: &SegmentReader,
        target: DocId,
        boost: Score,
    ) -> tantivy::Result<(SeekDangerResult, Box<dyn Scorer>)> {
        let Some(mut docs) = self.open(segment)? else {
            return Ok((SeekDangerResult::SeekLowerBound(TERMINATED), Box::new(EmptyScorer)));
        };
        let found = docs.seek_danger(target);
        Ok((found, Box::new(ConstScorer::new(docs, boost))))
    }

    fn explain(&self, segment: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        match self.open(segment)?.is_some_and(|docs| docs.points.any(doc, &docs.area)) {
            true => Ok(Explanation::new_with_string(self.text.to_string(), 1.0)),
            false => Err(no_match(doc)),
        }
    }
}

struct Points {
    column: Column<i64>,
    is_multi: bool,
}

impl Points {
    fn any(&self, doc: DocId, area: &Area) -> bool {
        match self.is_multi {
            true => self.column.values_for_doc(doc).any(|held| area.has(held)),
            false => self.column.first(doc).is_some_and(|held| area.has(held)),
        }
    }
}

/// How to find the documents by cells, and what it may cost.
struct Plan {
    index: Arc<InvertedIndexReader>,
    field: Field,
    spans: Vec<RangeInclusive<u64>>,
    /// Documents there may be. A guess, as many as there are on average.
    docs: u32,
    cost: u64,
}

impl Plan {
    fn of(index: Arc<InvertedIndexReader>, field: Field, area: &Area, end: DocId) -> Option<Self> {
        let words = index.terms();
        let count = words.num_terms() as u64;
        let whole = words.file_slice_for_range(.., None).len() as u64;
        // How many words are read for the cells from one to another. It is
        // read in parts, of some hundred words or more.
        let read = |first: u64, last: u64| {
            let key = |cell: u64| Term::from_field_u64(field, cell).serialized_value_bytes().to_vec();
            let (first, last) = (key(first), key(last));
            let ends = (Bound::Included(&first[..]), Bound::Included(&last[..]));
            (words.file_slice_for_range(ends, None).len() as u64 * count).div_ceil(whole.max(1))
        };
        let mut spans: Vec<RangeInclusive<u64>> = Vec::new();
        for span in area.spans() {
            match spans.last_mut() {
                // It is in the part that is read already.
                Some(last) if read(*last.end(), *span.start()) == read(*last.end(), *last.end()) => {
                    *last = *last.start()..=*span.end();
                }
                _ => spans.push(span),
            }
        }
        let (mut cost, mut cells) = (0, 0);
        for span in &spans {
            let (first, last) = (*span.start(), *span.end());
            let (all, possible) = (read(first, last), last - first + 1);
            cells += all.min(possible);
            // To begin includes the first part.
            cost += cost::SPAN + (all - read(first, first)).min(possible) * cost::CELL;
        }
        let docs = (cells.min(count) * u64::from(end)).div_ceil(count.max(1));
        let docs = docs.min(end.into());
        (count > 0).then(|| Self { index, field, spans, docs: docs as u32, cost: cost + docs * cost::DOC })
    }

    /// `None` if this turns out to be more work than looking at every point.
    fn docs(
        &self,
        area: &Area,
        points: &Points,
        end: DocId,
        mut is_over: impl FnMut() -> bool,
    ) -> std::io::Result<Option<Found>> {
        let limit = u64::from(end) * cost::NEXT;
        let key = |cell: u64| Term::from_field_u64(self.field, cell);
        let mut cells: Vec<(TermInfo, bool)> = Vec::new();
        let (mut spent, mut most) = (0, 0u64);
        for span in &self.spans {
            spent += cost::SPAN;
            let words = self.index.terms().range();
            let words = words.ge(key(*span.start()).serialized_value_bytes());
            let mut words = words.le(key(*span.end()).serialized_value_bytes()).into_stream()?;
            while words.advance() {
                let Ok(cell) = words.key().try_into().map(u64::from_be_bytes) else { continue };
                spent += cost::CELL;
                let lies = area.lies(cell);
                if lies != Lies::Outside {
                    let docs = u64::from(words.value().doc_freq);
                    most += docs;
                    spent += docs * if lies == Lies::Inside { cost::DOC } else { cost::CHECK };
                    cells.push((words.value().clone(), lies == Lies::Inside));
                }
                if spent > limit || is_over() {
                    return Ok(None);
                }
            }
        }
        // One bit for each document, or a list of a few.
        let mut set = (most > u64::from(end) / 64).then(|| BitSet::with_max_value(end));
        let mut list = Vec::with_capacity(if set.is_some() { 0 } else { most as usize });
        let mut few = Vec::new();
        for (cell, is_inside) in cells {
            let mut docs = self.index.read_block_postings_from_terminfo(&cell, IndexRecordOption::Basic)?;
            while !docs.docs().is_empty() && !is_over() {
                let mut block = docs.docs();
                if !is_inside {
                    few.clear();
                    few.extend(block.iter().copied().filter(|doc| points.any(*doc, area)));
                    block = &few;
                }
                match &mut set {
                    Some(set) => {
                        for doc in block {
                            set.insert(*doc);
                        }
                    }
                    None => list.extend_from_slice(block),
                }
                docs.advance();
            }
        }
        Ok(Some(match set {
            Some(set) => Found::Set(BitSetDocSet::from(set)),
            None => {
                list.sort_unstable();
                // One document may have points in several cells.
                list.dedup();
                Found::List { docs: list, at: 0 }
            }
        }))
    }
}

/// The documents, once it is known which they are.
enum Found {
    List {
        docs: Vec<DocId>,
        at: usize,
    },
    Set(BitSetDocSet),
    /// They are found as they are asked for, a stretch at a time.
    Next(Next),
}

/// Goes through all points.
struct Next {
    docs: Vec<DocId>,
    at: usize,
    /// The first document after the stretch at hand.
    next: DocId,
    stretch: u32,
    /// Once there have been many.
    sieve: Option<Sieve>,
    /// Points looked at until then, and those of them that were on the
    /// latitudes of the area.
    seen: usize,
    level: usize,
    /// Points of the stretch, and where those of them are that are on the
    /// latitudes of the area.
    held: Vec<i64>,
    near: Vec<u32>,
}

impl Next {
    fn new() -> Self {
        Self {
            docs: Vec::new(),
            at: 0,
            next: 0,
            stretch: FIRST_STRETCH,
            sieve: None,
            seen: 0,
            level: 0,
            held: Vec::new(),
            near: Vec::new(),
        }
    }

    /// Looks at the points of the documents from `first` on, and tells
    /// whether there are any left.
    fn go_on(&mut self, first: DocId, area: &Arc<Area>, column: &Column<i64>, end: DocId) -> bool {
        let from = first.max(self.next);
        if from >= end {
            return false;
        }
        if first > self.next {
            // They are not asked for one after another.
            self.stretch = FIRST_STRETCH;
        }
        self.next = from.saturating_add(self.stretch).min(end);
        if self.stretch < LONGEST_STRETCH {
            self.stretch *= 2;
        } else if self.sieve.is_none() {
            self.sieve = Some(Sieve::new(area.clone()));
        }
        let rows = column.index.docid_range_to_rowids(from..self.next);
        let Self { docs, near, held, sieve, .. } = self;
        self.at = 0;
        docs.clear();
        if let Some(sieve) = sieve
            && self.level * 3 > self.seen
        {
            held.resize(rows.len(), 0);
            column.values.get_range(rows.start.into(), held);
            sieve.sift(rows, held, docs);
        } else {
            // To compare all with two numbers is faster than to read them.
            near.clear();
            self.seen += rows.len();
            column.values.get_row_ids_for_value_range(area.latitudes(), rows, near);
            self.level += near.len();
            held.resize(near.len(), 0);
            column.values.get_vals(near, held);
            let near = near.iter().copied();
            match sieve {
                Some(sieve) => sieve.sift(near, held, docs),
                None => {
                    docs.extend(near.zip(&*held).filter(|(_, held)| area.has(**held)).map(|(row, _)| row))
                }
            }
        }
        column.index.select_batch_in_place(from, &mut self.docs);
        self.docs.dedup();
        true
    }
}

/// Documents that are looked at together.
const FIRST_STRETCH: u32 = 128;
const LONGEST_STRETCH: u32 = 8192;

/// Which documents have a point in the area. As long as others lead and only
/// ask about some of them, their points are looked at, and what the index
/// knows is found out once that would have cost less.
struct Docs {
    area: Arc<Area>,
    points: Points,
    /// After the last document.
    end: DocId,
    plan: Option<Plan>,
    /// How many there may be.
    docs: u32,
    /// Documents to look at one by one before the index is asked.
    patience: u32,
    doc: DocId,
    found: Option<Found>,
    mishap: Mishap,
    pace: Pace,
}

impl Docs {
    /// The first document from `first` on that has one.
    fn go_on_from(&mut self, first: DocId) -> DocId {
        if first >= self.end {
            self.doc = TERMINATED;
            return TERMINATED;
        }
        let Self { area, points, end, plan, found, mishap, pace, .. } = self;
        // A look at a point may take long if a polygon has many corners.
        let mut is_over = || {
            pace.step(mishap);
            mishap.is_set()
        };
        let found = found.get_or_insert_with(|| {
            // Without the index there still are the points.
            let by_cells =
                plan.take().and_then(|plan| plan.docs(area, points, *end, &mut is_over).ok().flatten());
            by_cells.unwrap_or_else(|| Found::Next(Next::new()))
        });
        self.doc = match found {
            Found::Set(docs) => match docs.doc() {
                doc if doc >= first => doc,
                _ => docs.seek(first),
            },
            Found::List { docs, at } => {
                // Most often it is the next one.
                while docs.get(*at).is_some_and(|doc| *doc < first) {
                    *at += 1;
                    if docs.get(*at + 8).is_some_and(|doc| *doc < first) {
                        *at += docs[*at..].partition_point(|doc| *doc < first);
                    }
                }
                docs.get(*at).copied().unwrap_or(TERMINATED)
            }
            Found::Next(stretch) => loop {
                let Next { docs, at, .. } = stretch;
                while docs.get(*at).is_some_and(|doc| *doc < first) {
                    *at += 1;
                }
                if let Some(doc) = docs.get(*at) {
                    break *doc;
                }
                if is_over() || !stretch.go_on(first, area, &points.column, *end) {
                    break TERMINATED;
                }
            },
        };
        self.doc
    }
}

impl DocSet for Docs {
    fn advance(&mut self) -> DocId {
        match self.doc {
            TERMINATED => TERMINATED,
            doc => self.go_on_from(doc + 1),
        }
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if target <= self.doc { self.doc } else { self.go_on_from(target) }
    }

    fn seek_danger(&mut self, target: DocId) -> SeekDangerResult {
        self.pace.step(&self.mishap);
        if target >= self.end || self.mishap.is_set() {
            self.doc = TERMINATED;
            return SeekDangerResult::SeekLowerBound(TERMINATED);
        }
        // Where every point is looked at anyway, it is just this one.
        let is_asked = match self.found {
            None => self.plan.is_none() || self.patience > 0,
            Some(Found::Next(_)) => true,
            Some(_) => false,
        };
        if is_asked {
            self.patience = self.patience.saturating_sub(1);
            if !self.points.any(target, &self.area) {
                return SeekDangerResult::SeekLowerBound(target + 1);
            }
            self.doc = target;
            return SeekDangerResult::Found;
        }
        match self.go_on_from(target) {
            doc if doc == target => SeekDangerResult::Found,
            doc => SeekDangerResult::SeekLowerBound(doc),
        }
    }

    fn fill_buffer(&mut self, buffer: &mut [DocId; COLLECT_BLOCK_BUFFER_LEN]) -> usize {
        let mut filled = 0;
        while filled < buffer.len() && self.doc != TERMINATED {
            buffer[filled] = self.doc;
            filled += 1;
            // Those behind it that are known already.
            if let Some(Found::List { docs, at } | Found::Next(Next { docs, at, .. })) = &mut self.found
                && docs.get(*at) == Some(&self.doc)
            {
                let more = &docs[*at + 1..];
                let more = &more[..more.len().min(buffer.len() - filled)];
                buffer[filled..][..more.len()].copy_from_slice(more);
                filled += more.len();
                *at += more.len();
                self.doc = docs[*at];
            }
            self.advance();
        }
        filled
    }

    fn doc(&self) -> DocId {
        self.doc
    }

    /// As many as there are if every point is looked at: others should go
    /// first.
    fn size_hint(&self) -> u32 {
        match &self.found {
            Some(Found::List { docs, .. }) => docs.len() as u32,
            Some(Found::Set(docs)) => docs.size_hint(),
            _ => self.docs,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use ruskdb_geo::{Point, Polygon};
    use tantivy::query::{AllQuery, BooleanQuery, Occur, TermQuery};
    use tantivy::schema::{FAST, INDEXED, NumericOptions, Schema};
    use tantivy::{Index, IndexWriter, ReloadPolicy, Searcher, TantivyDocument};

    use super::*;
    use crate::query::in_time::InTime;

    /// The same numbers each time.
    struct Dice(u64);

    impl Dice {
        fn between(&mut self, low: f64, high: f64) -> f64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            low + (high - low) * (self.0 >> 11) as f64 / (1u64 << 53) as f64
        }

        fn around(&mut self, middle: Point, size: f64) -> Point {
            let lat = (middle.lat + self.between(-size, size)).clamp(-90.0, 90.0);
            let lon = (middle.lon + self.between(-size, size)).clamp(-180.0, 180.0);
            Point::new(lat, lon)
        }
    }

    const TOWNS: [(f64, f64); 5] = [(52.5, 13.4), (0.0, 0.0), (-17.0, 179.9), (89.9, 0.0), (40.7, -74.0)];

    /// Two segments, of which one is large enough for cells to pay. Every
    /// tenth document has no point, some have three, and one in fifty says
    /// so in `rare`.
    fn searcher(dice: &mut Dice) -> (Searcher, Field, Field) {
        let mut schema = Schema::builder();
        let points = schema.add_i64_field("p", NumericOptions::default().set_fast());
        let cells = schema.add_u64_field("p..cells", INDEXED);
        let rare = schema.add_u64_field("rare", INDEXED | FAST);
        let index = Index::create_in_ram(schema.build());
        let mut writer: IndexWriter = index.writer_with_num_threads(1, 50_000_000).unwrap();
        writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
        for count in [30_000, 500] {
            for n in 0..count {
                let mut doc = TantivyDocument::new();
                let several = [0, 1, 1, 1, 1, 1, 1, 1, 1, 3][n % 10];
                for _ in 0..several {
                    let (lat, lon) = TOWNS[dice.between(0.0, 5.0) as usize];
                    let size = [0.01, 0.3, 60.0][dice.between(0.0, 3.0) as usize];
                    let held = dice.around(Point::new(lat, lon), size).held();
                    doc.add_i64(points, held);
                    doc.add_u64(cells, Point::cell(held));
                }
                if n % 50 == 1 {
                    doc.add_u64(rare, 1);
                }
                writer.add_document(doc).unwrap();
            }
            writer.commit().unwrap();
        }
        let reader = index.reader_builder().reload_policy(ReloadPolicy::Manual).try_into().unwrap();
        (reader.searcher(), cells, rare)
    }

    fn area(dice: &mut Dice) -> Area {
        let (lat, lon) = TOWNS[dice.between(0.0, 5.0) as usize];
        let middle = dice.around(Point::new(lat, lon), 0.1);
        let size = 10f64.powf(dice.between(-3.0, 2.0));
        match dice.between(0.0, 3.0) as usize {
            0 => Area::circle(middle, size * 111_000.0),
            1 => {
                let (one, two) = (dice.around(middle, size), dice.around(middle, size));
                let (south, north) = (one.lat.min(two.lat), one.lat.max(two.lat));
                Area::rectangle(Point::new(south, one.lon), Point::new(north, two.lon))
            }
            _ => Area::polygon(Polygon::new((0..5).map(|_| dice.around(middle, size)).collect()).unwrap()),
        }
    }

    fn found(searcher: &Searcher, query: &dyn Query) -> Vec<(u32, DocId)> {
        let weight = query.weight(EnableScoring::disabled_from_searcher(searcher)).unwrap();
        let mut found = Vec::new();
        for (ord, segment) in searcher.segment_readers().iter().enumerate() {
            weight
                .for_each_no_score(segment, &mut |docs| {
                    found.extend(docs.iter().map(|doc| (ord as u32, *doc)))
                })
                .unwrap();
        }
        found
    }

    /// The time is up as soon as it looks at the clock. By itself it finds
    /// nothing then, so what it is to leave out must not be found either.
    #[test]
    fn nothing_gets_past_a_query_that_is_late() {
        let (searcher, cells, _) = searcher(&mut Dice(0x9E37_79B9_7F4A_7C15));
        let world = || Area::rectangle(Point::new(-90.0, -180.0), Point::new(90.0, 180.0));
        let within = |cells, mishap: &Mishap| -> Box<dyn Query> {
            Box::new(WithinQuery::new("p", cells, world(), String::new(), mishap.clone()))
        };
        let but = |query| {
            let all = Box::new(AllQuery) as Box<dyn Query>;
            Box::new(BooleanQuery::new(vec![(Occur::Must, all), (Occur::MustNot, query)]))
        };
        let without_points = searcher.num_docs() as usize / 10;
        for cells in [Some(cells), None] {
            let in_time = but(within(cells, &Mishap::default()));
            assert_eq!(found(&searcher, &*in_time).len(), without_points);
            let late = || Mishap::with_deadline(Some(Instant::now()));
            let alone = but(within(cells, &late()));
            assert!(found(&searcher, &*alone).len() > without_points, "it does not end early");
            for way in 0..4 {
                let mishap = late();
                let query = InTime::around(but(within(cells, &mishap)), &mishap);
                let scoring = EnableScoring::disabled_from_searcher(&searcher);
                let weight = query.weight(scoring).unwrap();
                let segment = searcher.segment_reader(0);
                let mut found = 0;
                match way {
                    0 => weight.for_each_no_score(segment, &mut |docs| found += docs.len()).unwrap(),
                    1 => weight.for_each(segment, &mut |_, _| found += 1).unwrap(),
                    2 => found = weight.count(segment).unwrap() as usize,
                    _ => {
                        let mut scorer = weight.scorer(segment, 1.0).unwrap();
                        while scorer.doc() != TERMINATED {
                            found += 1;
                            scorer.advance();
                        }
                    }
                }
                assert_eq!(found, 0, "{cells:?}, way {way}");
            }
        }
    }

    /// By cells, without them, and beside a clause that leaves few
    /// documents, the same are found as by looking at all points.
    #[test]
    fn every_way_finds_the_same() {
        let mut dice = Dice(0x9E37_79B9_7F4A_7C15);
        let (searcher, cells, rare) = searcher(&mut dice);
        let columns: Vec<Column<i64>> = searcher
            .segment_readers()
            .iter()
            .map(|segment| segment.fast_fields().i64("p").unwrap())
            .collect();
        let is_rare = Term::from_field_u64(rare, 1);
        let is_rare = TermQuery::new(is_rare, IndexRecordOption::Basic);
        let (mut some, mut by_cells) = (0, 0);
        for _ in 0..60 {
            let area = area(&mut dice);
            let mut wanted = Vec::new();
            for (ord, column) in columns.iter().enumerate() {
                let docs = 0..searcher.segment_reader(ord as u32).max_doc();
                let has = |doc: &DocId| column.values_for_doc(*doc).any(|held| area.has(held));
                wanted.extend(docs.filter(has).map(|doc| (ord as u32, doc)));
            }
            some += usize::from(!wanted.is_empty());
            for cells in [Some(cells), None] {
                let query = WithinQuery::new("p", cells, area.clone(), String::new(), Mishap::default());
                assert_eq!(found(&searcher, &query), wanted, "{area:?} {cells:?}");
                let count = Query::count(&query, &searcher).unwrap();
                assert_eq!(count, wanted.len());
                let both = |other: Box<dyn Query>| {
                    BooleanQuery::new(vec![
                        (Occur::Must, Box::new(query.clone()) as Box<dyn Query>),
                        (Occur::Must, other),
                    ])
                };
                assert_eq!(found(&searcher, &both(Box::new(AllQuery))), wanted, "{area:?} {cells:?}");
                let few: Vec<_> = wanted.iter().copied().filter(|(_, doc)| doc % 50 == 1).collect();
                assert_eq!(found(&searcher, &both(Box::new(is_rare.clone()))), few, "{area:?} {cells:?}");
                let docs = query.open(searcher.segment_reader(0)).unwrap();
                by_cells += usize::from(docs.is_some_and(|docs| docs.plan.is_some()));
            }
        }
        // Otherwise this has shown nothing.
        assert!(some > 30 && (10..55).contains(&by_cells), "{some} {by_cells}");
    }
}
