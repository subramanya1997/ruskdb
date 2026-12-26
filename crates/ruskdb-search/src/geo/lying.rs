//! The documents whose shapes lie to a figure in some way.
//!
//! An index lists a document under the few cells that have all of its shape,
//! and has two corners of what the shape lies in. The cells tell which
//! documents to look at, unless they are so many that all are looked at. The
//! corners tell of most of them whether they are found, and of large shapes
//! a coarse map does. Only of the others the shapes themselves are read.
//!
//! That is done for many documents at once: shapes close to each other are
//! next to each other in the column, and are read together. But as long as
//! another clause leaves few documents, only theirs are looked at.

use std::io;
use std::ops::RangeInclusive;
use std::sync::Arc;

use ruskdb_geo::{
    Area, Block, Figure, Lies, Plane, Relation, Sieve, Sketch, Stopped, Toll, shape_cells_around,
};
use ruskdb_split::{maps_of, shapes_of, upper_ends};
use tantivy::columnar::{BytesColumn, Column};
use tantivy::postings::TermInfo;
use tantivy::query::{ConstScorer, EmptyScorer, EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::schema::Field;
use tantivy::{DocId, DocSet, Score, SeekDangerResult, SegmentReader, TERMINATED};

use super::cells::{Cells, Gathered, Sorted};
use super::effort::Effort;
use crate::query::constant::no_match;
use crate::query::mishap::Mishap;

/// What things cost, in the measure of [`cost`](super::cells::cost).
mod cost {
    /// To take a document from a list and look at its corners.
    pub const LISTED: u64 = 25;
    /// The same where all of them are looked at, one after another.
    pub const NEXT: u64 = 12;
    /// To look at a document that others ask about, whose shape may have to
    /// be read by itself.
    pub const ASKED: u64 = 2_000;
}

/// What documents are looked for.
#[derive(Debug)]
struct Asked {
    figure: Figure,
    /// Where it is. The figure has all of it.
    area: Arc<Area>,
    plane: Plane,
    relation: Relation,
    /// What the figure lies in.
    around: Block,
    /// If the figure is no more than a place, that place.
    place: Option<i64>,
}

impl Asked {
    /// The cells of which a document that is found has at least one.
    fn cells(&self) -> Vec<RangeInclusive<u64>> {
        if self.relation != Relation::Contains {
            return self.area.shape_cells();
        }
        // Wherever a part of the figure is, the document is too.
        let place = self.plane.hold(self.figure.first().unwrap_or(self.figure.frame().low));
        let mut cells = shape_cells_around(place);
        cells.sort_unstable();
        cells.into_iter().map(|cell| cell..=cell).collect()
    }
}

/// See [`Relation`]. Documents are never found for being apart from a figure:
/// others leave out those that are not.
#[derive(Debug, Clone)]
pub(crate) struct LyingQuery {
    /// The column with the south-western corners.
    column: String,
    /// Where cells are looked up, if they are.
    cells: Option<Field>,
    asked: Arc<Asked>,
    /// In words.
    text: Arc<str>,
    mishap: Mishap,
}

impl LyingQuery {
    /// `None` if there is no place in the figure. The area is where it is.
    pub fn new(
        (column, cells): (&str, Option<Field>),
        (figure, area): (Figure, Area),
        plane: Plane,
        relation: Relation,
        text: String,
        mishap: Mishap,
    ) -> Option<Self> {
        if figure.is_nothing() {
            return None;
        }
        let (low, high) = (plane.hold(figure.frame().low), plane.hold(figure.frame().high));
        let place = (low == high && figure.places().is_some()).then_some(low);
        let around = Block::between(low, high);
        let asked = Asked { figure, area: area.into(), plane, relation, around, place };
        Some(Self { column: column.into(), cells, asked: asked.into(), text: text.into(), mishap })
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// `None` if no document of the segment has anything there.
    fn open(&self, segment: &SegmentReader) -> tantivy::Result<Option<Docs>> {
        let columns = segment.fast_fields();
        let corner = |name: &str| columns.column_opt::<i64>(name);
        let (Some(low), Some(high)) = (corner(&self.column)?, corner(&upper_ends(&self.column))?) else {
            return Ok(None);
        };
        let latitudes = self.asked.area.latitudes();
        if *latitudes.end() < low.min_value() || *latitudes.start() > high.max_value() {
            return Ok(None);
        }
        let shapes = Shapes {
            low,
            high,
            figures: columns.bytes(&shapes_of(&self.column))?,
            maps: columns.column_opt(&maps_of(&self.column))?,
            asked: self.asked.clone(),
            sieve: None,
        };
        let end = segment.max_doc();
        let every = u64::from(end) * cost::NEXT;
        let plan = match self.cells {
            // For so little it is not even worth to ask.
            Some(field) if every > super::cells::cost::SPAN => {
                Cells::of(segment.inverted_index(field)?, field, self.asked.cells(), end)
                    .filter(|plan| plan.cost < every)
            }
            _ => None,
        };
        Ok(Some(Docs {
            shapes,
            end,
            docs: plan.as_ref().map_or(end, |plan| plan.docs.min(end)),
            patience: plan.as_ref().map_or(0, |plan| (plan.cost / cost::ASKED) as u32),
            plan,
            listed: None,
            batch: Batch::default(),
            next: 0,
            stretch: FIRST_STRETCH,
            seen: 0,
            doc: 0,
            effort: Effort::new(&self.mishap),
        }))
    }
}

impl Query for LyingQuery {
    fn weight(&self, _: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        self.mishap.expect_shapes();
        Ok(Box::new(self.clone()))
    }
}

impl Weight for LyingQuery {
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
        match self.open(segment)?.is_some_and(|mut docs| docs.is_found(doc)) {
            true => Ok(Explanation::new_with_string(self.text.to_string(), 1.0)),
            false => Err(no_match(doc)),
        }
    }
}

/// What a segment has of the shapes in a field.
struct Shapes {
    low: Column<i64>,
    high: Column<i64>,
    /// Of those that are more than a place.
    figures: Option<BytesColumn>,
    /// Of the large ones.
    maps: Option<Column<u64>>,
    asked: Arc<Asked>,
    /// Once there have been many.
    sieve: Option<Sieve>,
}

/// What the corners of a shape tell about it.
enum Glance {
    Found,
    NotFound,
    /// Its shape has to be looked at.
    Unsure,
}

impl Shapes {
    fn glance(&self, low: i64, high: i64, effort: &mut Effort) -> Result<Glance, Stopped> {
        let (asked, block) = (&*self.asked, Block::between(low, high));
        if asked.relation == Relation::Contains {
            let may_have_it = block.has_all_of(&asked.around);
            return Ok(if may_have_it { Glance::Unsure } else { Glance::NotFound });
        }
        if asked.relation == Relation::Within && !asked.around.has_all_of(&block) {
            return Ok(Glance::NotFound);
        }
        let lies = match &self.sieve {
            Some(sieve) => sieve.lies(low, high, effort)?,
            None => asked.area.lies_between(low, high, effort)?,
        };
        match lies {
            Lies::Inside => return Ok(Glance::Found),
            Lies::Outside => return Ok(Glance::NotFound),
            Lies::Across => {}
        }
        // The shape has a place on each side of what it lies in.
        let (telling, told) = match asked.relation {
            Relation::Within => (Lies::Outside, Glance::NotFound),
            _ => (Lies::Inside, Glance::Found),
        };
        for side in block.sides() {
            if asked.area.lies_to(&side, effort)? == telling {
                return Ok(told);
            }
        }
        Ok(Glance::Unsure)
    }

    /// The same for what the map of a shape tells, if it has one.
    fn glance_at_map(
        &self,
        doc: DocId,
        (low, high): (i64, i64),
        words: &mut Vec<u64>,
        effort: &mut Effort,
    ) -> Result<Glance, Stopped> {
        let Some(maps) = &self.maps else { return Ok(Glance::Unsure) };
        words.clear();
        words.extend(maps.values_for_doc(doc));
        if words.is_empty() {
            return Ok(Glance::Unsure);
        }
        let Asked { figure, area, plane, relation, .. } = &*self.asked;
        let map = Sketch { words, block: Block::between(low, high) };
        Ok(match map.is_found((figure, area), *plane, *relation, effort)? {
            Some(true) => Glance::Found,
            Some(false) => Glance::NotFound,
            None => Glance::Unsure,
        })
    }

    /// Whether a document is found that is just a place.
    fn has_place(&self, held: i64, effort: &mut Effort) -> Result<bool, Stopped> {
        match self.asked.relation {
            Relation::Contains => Ok(self.asked.place == Some(held)),
            _ => self.asked.area.look(held, effort),
        }
    }

    fn has_figure(&self, bytes: &[u8], effort: &mut Effort) -> Result<bool, Stopped> {
        effort.pay(bytes.len() as u32)?;
        let Some(figure) = Figure::of_bytes(bytes, self.asked.plane) else {
            effort.fail("a shape in the index cannot be read");
            return Err(Stopped);
        };
        self.asked.figure.finds(&figure, self.asked.relation, effort)
    }

    /// The numbers of the pieces of a document's figure.
    fn pieces(&self, doc: DocId) -> impl Iterator<Item = u64> {
        self.figures.iter().flat_map(move |figures| figures.term_ords(doc))
    }

    /// The same for a figure that is read by itself.
    fn has_pieces(&self, pieces: impl Iterator<Item = u64>, effort: &mut Effort) -> Result<bool, Stopped> {
        let Some(figures) = &self.figures else { return Ok(false) };
        let (mut whole, mut piece) = (Vec::new(), Vec::new());
        for ord in pieces {
            if let Err(why) = figures.ord_to_bytes(ord, &mut piece) {
                effort.fail(why);
                return Err(Stopped);
            }
            effort.pay(piece.len() as u32)?;
            // They are in order, and the first byte says so.
            whole.extend_from_slice(piece.get(1..).unwrap_or_default());
        }
        self.has_figure(&whole, effort)
    }

    /// Whether one document is found.
    fn is_found(&self, doc: DocId, effort: &mut Effort) -> Result<bool, Stopped> {
        let (Some(low), Some(high)) = (self.low.first(doc), self.high.first(doc)) else { return Ok(false) };
        let glance = match self.glance(low, high, effort)? {
            Glance::Unsure => self.glance_at_map(doc, (low, high), &mut Vec::new(), effort)?,
            glance => glance,
        };
        Ok(match glance {
            Glance::Found => true,
            Glance::NotFound => false,
            Glance::Unsure => match self.pieces(doc).next() {
                Some(_) => self.has_pieces(self.pieces(doc), effort)?,
                None => self.has_place(low, effort)?,
            },
        })
    }

    /// Which of the documents of a batch are found.
    fn look(&self, batch: &mut Batch, effort: &mut Effort) -> Result<(), Stopped> {
        let Batch { docs, found, low, high, words, unsure, ords, .. } = batch;
        for (corners, column) in [(&mut *low, &self.low), (&mut *high, &self.high)] {
            corners.clear();
            corners.resize(docs.len(), None);
            column.first_vals(docs, corners);
        }
        unsure.clear();
        for (doc, corners) in docs.iter().zip(low.iter().zip(&*high)) {
            let (Some(low), Some(high)) = corners else { continue };
            let glance = match self.glance(*low, *high, effort)? {
                Glance::Unsure => self.glance_at_map(*doc, (*low, *high), words, effort)?,
                glance => glance,
            };
            match glance {
                Glance::Found => found.push(*doc),
                Glance::NotFound => {}
                Glance::Unsure => {
                    let mut pieces = self.pieces(*doc);
                    match (pieces.next(), pieces.next()) {
                        (Some(ord), None) => unsure.push((ord, *doc)),
                        (Some(_), Some(_)) if !self.has_pieces(self.pieces(*doc), effort)? => {}
                        (None, _) if !self.has_place(*low, effort)? => {}
                        _ => found.push(*doc),
                    }
                }
            }
        }
        if let Some(figures) = &self.figures
            && !unsure.is_empty()
        {
            unsure.sort_unstable();
            ords.clear();
            ords.extend(unsure.iter().map(|(ord, _)| *ord));
            // Many documents may have the same shape.
            let (mut docs, mut last) = (unsure.iter(), None);
            let mut done = Ok(());
            let read = figures.dictionary().sorted_ords_to_term_cb(ords, |bytes| {
                let Some((ord, doc)) = docs.next().filter(|_| done.is_ok()) else { return };
                let is_found = match last {
                    Some((other, is_found)) if other == ord => Ok(is_found),
                    _ => self.has_figure(bytes.get(1..).unwrap_or_default(), effort),
                };
                match is_found {
                    Ok(is_found) => {
                        last = Some((ord, is_found));
                        if is_found {
                            found.push(*doc);
                        }
                    }
                    Err(stopped) => done = Err(stopped),
                }
            });
            done?;
            if let Err(why) = read {
                effort.fail(why);
                return Err(Stopped);
            }
        }
        found.sort_unstable();
        Ok(())
    }
}

/// Documents that are looked at together.
const FIRST_STRETCH: usize = 128;
const LONGEST_STRETCH: usize = 1 << 14;

/// So many documents are looked at before a map of the area is drawn.
const FEW: usize = 4096;

#[derive(Default)]
struct Batch {
    docs: Vec<DocId>,
    /// Those of them that are found, from the one at hand on.
    found: Vec<DocId>,
    at: usize,
    low: Vec<Option<i64>>,
    high: Vec<Option<i64>>,
    /// Of the map at hand.
    words: Vec<u64>,
    /// Those whose shapes have to be looked at, and the numbers of these.
    unsure: Vec<(u64, DocId)>,
    ords: Vec<u64>,
}

/// Which documents to look at.
enum Listed {
    Every,
    These(Sorted),
}

struct Docs {
    shapes: Shapes,
    /// After the last document.
    end: DocId,
    plan: Option<Cells>,
    /// How many there may be.
    docs: u32,
    /// Documents to look at one by one before the index is asked.
    patience: u32,
    /// Known once somebody wants all of them.
    listed: Option<Listed>,
    batch: Batch,
    /// The first document that was not in a batch yet.
    next: DocId,
    stretch: usize,
    seen: usize,
    doc: DocId,
    effort: Effort,
}

/// The documents in the cells of a plan. `None` if they are so many that it
/// is better to look at every one.
fn listed(
    plan: &Cells,
    spans: &[RangeInclusive<u64>],
    end: DocId,
    effort: &mut Effort,
) -> io::Result<Listed> {
    let limit = u64::from(end) * cost::NEXT;
    let (mut spent, mut most) = (plan.cost_to_begin(), 0u64);
    let mut taken: Vec<TermInfo> = Vec::new();
    let mut spans = spans.iter().peekable();
    let is_done = plan.each(|cell, docs| {
        spent += super::cells::cost::CELL;
        while spans.next_if(|span| *span.end() < cell).is_some() {}
        if spans.peek().is_some_and(|span| span.contains(&cell)) {
            most += u64::from(docs.doc_freq);
            spent += u64::from(docs.doc_freq) * cost::LISTED;
            taken.push(docs.clone());
        }
        spent <= limit && !effort.is_over()
    })?;
    if !is_done {
        return Ok(Listed::Every);
    }
    let mut found = Gathered::with_room(most, end);
    for cell in taken {
        let mut docs = plan.docs(&cell)?;
        while !docs.docs().is_empty() && !effort.is_over() {
            found.add(docs.docs());
            docs.advance();
        }
    }
    Ok(Listed::These(found.sorted()))
}

impl Docs {
    fn is_found(&mut self, doc: DocId) -> bool {
        self.shapes.is_found(doc, &mut self.effort) == Ok(true)
    }

    /// The first document from `first` on that is found.
    fn go_on_from(&mut self, first: DocId) -> DocId {
        self.doc = loop {
            let Batch { found, at, .. } = &mut self.batch;
            while found.get(*at).is_some_and(|doc| *doc < first) {
                *at += 1;
            }
            if let Some(doc) = found.get(*at) {
                break *doc;
            }
            let from = first.max(self.next);
            if from >= self.end || self.effort.is_over() || self.look_on(from).is_err() {
                break TERMINATED;
            }
        };
        self.doc
    }

    /// Looks at some more documents.
    fn look_on(&mut self, from: DocId) -> Result<(), Stopped> {
        let Self { shapes, end, plan, listed: known, batch, next, stretch, seen, effort, .. } = self;
        let listed = known.get_or_insert_with(|| {
            // Without the index there still are the corners.
            let listed = plan.take().map(|plan| listed(&plan, &shapes.asked.cells(), *end, effort));
            listed.and_then(Result::ok).unwrap_or(Listed::Every)
        });
        if from > *next {
            // They are not asked for one after another.
            *stretch = FIRST_STRETCH;
        }
        batch.docs.clear();
        batch.found.clear();
        batch.at = 0;
        match listed {
            Listed::Every => {
                *next = from.saturating_add(*stretch as u32).min(*end);
                batch.docs.extend(from..*next);
            }
            Listed::These(docs) => {
                let mut doc = docs.go_on_from(from);
                while doc != TERMINATED && batch.docs.len() < *stretch {
                    batch.docs.push(doc);
                    doc = docs.go_on_from(doc + 1);
                }
                *next = doc.min(*end);
            }
        }
        *stretch = (*stretch * 2).min(LONGEST_STRETCH);
        *seen += batch.docs.len();
        if *seen > FEW && shapes.sieve.is_none() && shapes.asked.relation != Relation::Contains {
            shapes.sieve = Some(Sieve::new(shapes.asked.area.clone(), effort)?);
        }
        shapes.look(batch, effort)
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
        if target >= self.end || self.effort.is_over() {
            self.doc = TERMINATED;
            return SeekDangerResult::SeekLowerBound(TERMINATED);
        }
        // Where every document is looked at anyway, it is just this one.
        let is_asked = match self.listed {
            None => self.plan.is_none() || self.patience > 0,
            Some(Listed::Every) => true,
            Some(Listed::These(_)) => false,
        };
        if is_asked {
            self.patience = self.patience.saturating_sub(1);
            if !self.is_found(target) {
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

    fn doc(&self) -> DocId {
        self.doc
    }

    /// As many as there are to look at: others should go first.
    fn size_hint(&self) -> u32 {
        match &self.listed {
            Some(Listed::These(docs)) => docs.count(),
            _ => self.docs,
        }
    }
}

#[cfg(test)]
mod tests {
    use ruskdb_geo::{Budget, Reading};
    use tantivy::query::{BooleanQuery, Occur, TermQuery};
    use tantivy::schema::{BytesOptions, FAST, INDEXED, IndexRecordOption, NumericOptions, Schema};
    use tantivy::{Index, IndexWriter, ReloadPolicy, Searcher, TantivyDocument, Term};

    use super::*;

    /// The same numbers each time.
    struct Dice(u64);

    impl Dice {
        fn between(&mut self, low: f64, high: f64) -> f64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            low + (high - low) * (self.0 >> 11) as f64 / (1u64 << 53) as f64
        }

        /// A place, a line, a triangle or several things, mostly small ones.
        /// Some have many corners.
        fn shape(&mut self, most: f64) -> String {
            let (x, y) = (self.between(-40.0, 40.0), self.between(-40.0, 40.0));
            let size = 10f64.powf(self.between(-3.0, most));
            if self.between(0.0, 12.0) < 1.0 {
                let at = |n: u32| {
                    let (angle, far) = (f64::from(n % 90) * 0.0698, size * f64::from(9 + n % 90 % 2) / 10.0);
                    format!("{:.4} {:.4}", x + far * angle.cos(), y + far * angle.sin())
                };
                return format!("POLYGON (({}))", (0..=90).map(at).collect::<Vec<_>>().join(", "));
            }
            let mut at = || format!("{:.4} {:.4}", x + self.between(0.0, size), y + self.between(0.0, size));
            let (a, b, c, d) = (at(), at(), at(), at());
            match self.between(0.0, 5.0) as usize {
                0 => format!("POINT ({a})"),
                1 => format!("LINESTRING ({a}, {b}, {c})"),
                2 => format!("GEOMETRYCOLLECTION (POINT ({d}), POLYGON (({a}, {b}, {c}, {a})))"),
                _ => format!("POLYGON (({a}, {b}, {c}, {a}))"),
            }
        }
    }

    fn figure(text: &str, plane: Plane) -> Figure {
        let given = Reading::default().value(&text.into()).unwrap();
        given.settled(plane, false, &mut Budget(u64::MAX)).unwrap().figure(plane)
    }

    /// Two segments, of which one is large enough for cells to pay. Every
    /// tenth document has no shape, some figures come in two pieces, and one
    /// document in fifty says so in `rare`.
    fn searcher(dice: &mut Dice, plane: Plane) -> (Searcher, Vec<Vec<Option<Figure>>>, Field, Field) {
        let mut schema = Schema::builder();
        let low = schema.add_i64_field("g", NumericOptions::default().set_fast());
        let high = schema.add_i64_field(&upper_ends("g"), NumericOptions::default().set_fast());
        let bytes = schema.add_bytes_field(&shapes_of("g"), BytesOptions::default().set_fast());
        let maps = schema.add_u64_field(&maps_of("g"), NumericOptions::default().set_fast());
        let cells = schema.add_u64_field("g..cells", INDEXED);
        let rare = schema.add_u64_field("rare", INDEXED | FAST);
        let index = Index::create_in_ram(schema.build());
        let mut writer: IndexWriter = index.writer_with_num_threads(1, 50_000_000).unwrap();
        writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
        let mut all = Vec::new();
        for count in [20_000, 300] {
            let mut figures = Vec::new();
            for n in 0..count {
                let mut doc = TantivyDocument::new();
                let figure = (n % 10 > 0).then(|| figure(&dice.shape(1.3), plane));
                if let Some(figure) = &figure {
                    let frame = figure.frame();
                    doc.add_i64(low, plane.hold(frame.low));
                    doc.add_i64(high, plane.hold(frame.high));
                    if figure.places().is_none() {
                        let whole = figure.to_bytes(plane);
                        let size = if n % 7 == 0 { 10 } else { whole.len() };
                        for (number, piece) in whole.chunks(size).enumerate() {
                            doc.add_bytes(bytes, &[&[number as u8], piece].concat());
                        }
                        let map = figure.sketch(plane, whole.len());
                        map.into_iter().for_each(|word| doc.add_u64(maps, word));
                    }
                    figure.cells(plane).into_iter().for_each(|cell| doc.add_u64(cells, cell));
                }
                if n % 50 == 1 {
                    doc.add_u64(rare, 1);
                }
                writer.add_document(doc).unwrap();
                figures.push(figure);
            }
            writer.commit().unwrap();
            all.push(figures);
        }
        let reader = index.reader_builder().reload_policy(ReloadPolicy::Manual).try_into().unwrap();
        let searcher: Searcher = reader.searcher();
        let maps: Column<u64> = searcher.segment_reader(0).fast_fields().u64(&maps_of("g")).unwrap();
        assert!((0..20_000).filter(|doc| maps.first(*doc).is_some()).count() > 500);
        (searcher, all, cells, rare)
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

    /// By cells, without them, and beside a clause that leaves few documents,
    /// the same are found as by looking at all shapes.
    #[test]
    fn every_way_finds_the_same() {
        let mut dice = Dice(0x9E37_79B9_7F4A_7C15);
        for plane in [Plane::Earth, Plane::Flat] {
            let (searcher, documents, cells, rare) = searcher(&mut dice, plane);
            let is_rare = TermQuery::new(Term::from_field_u64(rare, 1), IndexRecordOption::Basic);
            let (mut some, mut by_cells) = (0, 0);
            for round in 0..60 {
                let relation = [Relation::Intersects, Relation::Within, Relation::Contains][round % 3];
                let asked = match relation {
                    // What is in a document, or not far from it.
                    Relation::Contains if round % 2 == 0 => {
                        let near = documents[0].iter().flatten().nth(dice.between(0.0, 9000.0) as usize);
                        let place = near.and_then(Figure::first).unwrap();
                        let (x, y) = if plane == Plane::Earth {
                            let point = ruskdb_geo::Point::of_held(plane.hold(place));
                            (point.lon, point.lat)
                        } else {
                            (place.x, place.y)
                        };
                        figure(&format!("POINT ({x} {y})"), plane)
                    }
                    Relation::Contains => figure(&dice.shape(-2.0), plane),
                    _ => figure(&dice.shape(1.9), plane),
                };
                let mut wanted = Vec::new();
                for (ord, figures) in documents.iter().enumerate() {
                    for (doc, figure) in figures.iter().enumerate() {
                        let has =
                            |figure: &Figure| asked.finds(figure, relation, &mut Budget(u64::MAX)).unwrap();
                        if figure.as_ref().is_some_and(has) {
                            wanted.push((ord as u32, doc as DocId));
                        }
                    }
                }
                some += usize::from(!wanted.is_empty());
                for cells in [Some(cells), None] {
                    let area = Area::figure(asked.clone(), plane);
                    let query = LyingQuery::new(
                        ("g", cells),
                        (asked.clone(), area),
                        plane,
                        relation,
                        String::new(),
                        Mishap::default(),
                    )
                    .unwrap();
                    assert_eq!(found(&searcher, &query), wanted, "{asked:?} {relation:?} {cells:?}");
                    assert_eq!(Query::count(&query, &searcher).unwrap(), wanted.len());
                    let both = BooleanQuery::new(vec![
                        (Occur::Must, Box::new(query.clone()) as Box<dyn Query>),
                        (Occur::Must, Box::new(is_rare.clone())),
                    ]);
                    let few: Vec<_> = wanted.iter().copied().filter(|(_, doc)| doc % 50 == 1).collect();
                    assert_eq!(found(&searcher, &both), few, "{asked:?} {relation:?} {cells:?}");
                    let docs = query.open(searcher.segment_reader(0)).unwrap();
                    by_cells += usize::from(docs.is_some_and(|docs| docs.plan.is_some()));
                }
            }
            // Otherwise this has shown nothing.
            assert!(some > 30 && (14..60).contains(&by_cells), "{some} {by_cells}");
        }
    }
}
