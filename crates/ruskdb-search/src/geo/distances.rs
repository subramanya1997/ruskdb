//! How far documents are from somewhere.

use std::sync::Mutex;

use ruskdb_geo::{Area, Origin, Point, plane_distance};
use tantivy::columnar::{Cardinality, Column};
use tantivy::{DocId, SegmentReader};

use crate::query::mishap::Mishap;
use crate::request::Mode;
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
    pub mishap: Mishap,
}

impl PartialEq for Measure {
    fn eq(&self, other: &Self) -> bool {
        self.distance == other.distance
    }
}

/// The distances of the documents of a segment.
pub(crate) struct Distances {
    column: Column<i64>,
    is_multi: bool,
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
        let Some(column) = segment.fast_fields().column_opt::<i64>(column)? else { return Ok(None) };
        let Measure { distance: asked, mishap } = asked;
        Ok(Some(Self {
            is_multi: column.get_cardinality() == Cardinality::Multivalued,
            column,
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
        if let ([origin], false) = (&self.origins[..], self.is_multi) {
            return self.column.first(doc).map(|held| self.between(origin, held));
        }
        self.of_several(doc)
    }

    fn between(&self, origin: &Origin, held: i64) -> f64 {
        let point = Point::of_held(held);
        let metres = match self.is_plane {
            false => origin.metres_to(point),
            true => {
                let origin = origin.point();
                plane_distance(origin.lat, origin.lon, point.lat, point.lon)
            }
        };
        metres / self.unit
    }

    /// The distances between any two of the points of a document and the
    /// places.
    pub fn each(&self, doc: DocId) -> impl Iterator<Item = f64> + '_ {
        // A hundred places and as many points are ten thousand distances.
        if let Ok(mut pace) = self.pace.lock() {
            pace.step(&self.mishap);
        }
        let points = (!self.mishap.is_set()).then(|| self.column.values_for_doc(doc));
        let from_all = move |held| self.origins.iter().map(move |origin| self.between(origin, held));
        points.into_iter().flatten().flat_map(from_all)
    }

    fn of_several(&self, doc: DocId) -> Option<f64> {
        let each = self.each(doc);
        match self.mode {
            Mode::Min => return each.min_by(f64::total_cmp),
            Mode::Max => return each.max_by(f64::total_cmp),
            Mode::Sum | Mode::Avg | Mode::Median => {}
        }
        let mut all: Vec<f64> = each.collect();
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
pub(crate) struct Nearest<'a> {
    distances: &'a Distances,
    /// Everything that is nearer than a distance is in the area, and maybe
    /// some more.
    within: Option<(f64, Area)>,
}

impl<'a> Nearest<'a> {
    pub fn new(distances: &'a Distances) -> Self {
        Self { distances, within: None }
    }

    /// Infinite for documents that are farther away than `worst`.
    #[inline]
    pub fn of(&mut self, doc: DocId, worst: Option<f64>) -> Option<f64> {
        let distances = self.distances;
        let (Some(worst), [origin], false, false) =
            (worst, &distances.origins[..], distances.is_multi, distances.is_plane)
        else {
            return distances.of(doc);
        };
        let held = distances.column.first(doc)?;
        if self.within.as_ref().is_none_or(|(distance, _)| *distance != worst) {
            self.within = Some((worst, Area::around(origin.point(), worst * distances.unit)));
        }
        let is_near = self.within.as_ref().is_some_and(|(_, area)| area.has(held));
        Some(if is_near { distances.between(origin, held) } else { f64::INFINITY })
    }
}
