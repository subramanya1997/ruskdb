//! How far documents are from somewhere.

use std::sync::Mutex;

use ruskdb_geo::{Area, Origin, Point, plane_distance};
use tantivy::columnar::Column;
use tantivy::{DocId, SegmentReader};

use super::Points;
use crate::query::mishap::Mishap;
use crate::request::Mode;
use crate::scripts::Computed;
use crate::turn::Pace;

/// Places to measure the points of a field from.
#[derive(Debug, Clone, PartialEq)]
pub struct Distance {
    pub origins: Vec<Point>,
    /// As if the earth was flat.
    pub is_plane: bool,
    /// The metres in one of the unit that distances are given in.
    pub unit: f64,
}

impl Distance {
    /// In metres from one place.
    pub fn from(origin: Point) -> Self {
        Self { origins: vec![origin], is_plane: false, unit: 1.0 }
    }
}

/// The same, for a search that may be over before all are measured.
#[derive(Debug, Clone)]
pub(crate) struct Measure {
    pub distance: Distance,
    /// The runtime field that has the points, instead of a column.
    pub computed: Option<Computed>,
    pub mishap: Mishap,
}

impl PartialEq for Measure {
    fn eq(&self, other: &Self) -> bool {
        self.distance == other.distance && self.computed == other.computed
    }
}

/// The metres between a place and a point as a column holds it.
#[inline]
pub(crate) fn distance(origin: &Origin, held: i64, is_plane: bool) -> f64 {
    let point = Point::of_held(held);
    if is_plane {
        let origin = origin.point();
        return plane_distance(origin.lat, origin.lon, point.lat, point.lon);
    }
    origin.metres_to(point)
}

/// The distances of the documents of a segment.
pub(crate) struct Distances {
    points: Points,
    origins: Vec<Origin>,
    is_plane: bool,
    unit: f64,
    /// Which of several distances counts.
    mode: Mode,
    mishap: Mishap,
    /// Used by one thread at a time.
    pace: Mutex<Pace>,
}

impl Distances {
    /// `None` if no document of the segment has a point. Of several points
    /// and places, `mode` says what is made of the distances between any two
    /// of them.
    pub fn open(
        segment: &SegmentReader,
        column: &str,
        asked: &Measure,
        mode: Mode,
    ) -> tantivy::Result<Option<Self>> {
        let Measure { distance: asked, computed, mishap } = asked;
        let Some(points) = Points::open(segment, column, computed.as_ref())? else { return Ok(None) };
        Ok(Some(Self {
            points,
            origins: asked.origins.iter().copied().map(Origin::new).collect(),
            is_plane: asked.is_plane,
            unit: asked.unit,
            mode,
            mishap: mishap.clone(),
            pace: Mutex::new(Pace::new()),
        }))
    }

    /// `None` for a document without a point.
    #[inline]
    pub fn of(&self, doc: DocId) -> Option<f64> {
        match self.single() {
            Some((origin, column)) => column.first(doc).map(|held| self.between(origin, held)),
            None => self.of_several(doc),
        }
    }

    /// From where all is measured, if that is one place on a round earth.
    pub fn place(&self) -> Option<Point> {
        match &self.origins[..] {
            [origin] if !self.is_plane => Some(origin.point()),
            _ => None,
        }
    }

    /// If there is only one distance for each document, from where it is
    /// measured to what.
    #[inline]
    fn single(&self) -> Option<(&Origin, &Column<i64>)> {
        let [origin] = &self.origins[..] else { return None };
        self.points.single().map(|column| (origin, column))
    }

    /// To be called by the thread that has read them, once it is done.
    pub fn rest(&self) {
        self.points.rest();
    }

    fn between(&self, origin: &Origin, held: i64) -> f64 {
        distance(origin, held, self.is_plane) / self.unit
    }

    /// The distances between any two of the points of a document and the
    /// places.
    pub fn each(&self, doc: DocId, mut see: impl FnMut(f64)) {
        // A hundred places and as many points are ten thousand distances.
        if let Ok(mut pace) = self.pace.lock() {
            pace.step(&self.mishap);
        }
        if !self.mishap.is_set() {
            self.points.each(doc, |held| {
                self.origins.iter().for_each(|origin| see(self.between(origin, held)));
            });
        }
    }

    fn of_several(&self, doc: DocId) -> Option<f64> {
        if let Mode::Min | Mode::Max = self.mode {
            let mut best: Option<f64> = None;
            let better = if self.mode == Mode::Min { f64::min } else { f64::max };
            self.each(doc, |distance| best = Some(best.map_or(distance, |best| better(best, distance))));
            return best;
        }
        let mut all = Vec::new();
        self.each(doc, |distance| all.push(distance));
        all.sort_by(f64::total_cmp);
        let middle = all.len() / 2;
        Some(match self.mode {
            _ if all.is_empty() => return None,
            Mode::Median if all.len() % 2 == 1 => all[middle],
            Mode::Median => (all[middle - 1] + all[middle]) / 2.0,
            Mode::Sum => all.iter().sum(),
            _ => all.iter().sum::<f64>() / all.len() as f64,
        })
    }
}

/// The same for those who only want the nearest documents: how far away the
/// others are is not worked out.
#[derive(Default)]
pub(crate) struct Nearest {
    /// Everything that is nearer than a distance is in the area, and maybe
    /// some more.
    within: Option<(f64, Area)>,
}

impl Nearest {
    /// Infinite for documents that are farther away than `worst`.
    #[inline]
    pub fn of(&mut self, distances: &Distances, doc: DocId, worst: Option<f64>) -> Option<f64> {
        let (Some(worst), Some((origin, column)), false) = (worst, distances.single(), distances.is_plane)
        else {
            return distances.of(doc);
        };
        let held = column.first(doc)?;
        if self.within.as_ref().is_none_or(|(distance, _)| *distance != worst) {
            self.within = Some((worst, Area::around(origin.point(), worst * distances.unit)));
        }
        let is_near = self.within.as_ref().is_some_and(|(_, area)| area.has(held));
        Some(if is_near { distances.between(origin, held) } else { f64::INFINITY })
    }
}
