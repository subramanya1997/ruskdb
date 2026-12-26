//! Shapes as documents and queries write them.

use super::figure::{Figure, Part, Region};
use super::path::Path;
use super::place::Place;
use super::plane::Plane;
use super::round::Round;
use crate::Point;

/// A place as it was written.
#[derive(Debug, Clone, Copy)]
pub struct Position {
    pub x: f64,
    pub y: f64,
    /// Not a number if there is none.
    pub z: f64,
}

impl PartialEq for Position {
    fn eq(&self, other: &Self) -> bool {
        self.x == other.x && self.y == other.y && (self.z == other.z || self.z.is_nan() && other.z.is_nan())
    }
}

/// The outer ring first, and then the holes. Each ends where it begins.
pub type Rings = Vec<Vec<Position>>;

#[derive(Debug, Clone, PartialEq)]
pub enum Geometry {
    /// Such as `POINT EMPTY`.
    Nothing(Kind),
    Point(Position),
    MultiPoint(Vec<Position>),
    Line(Vec<Position>),
    MultiLine(Vec<Vec<Position>>),
    Polygon(Rings),
    MultiPolygon(Vec<Rings>),
    Collection(Vec<Geometry>),
    Box {
        west: f64,
        east: f64,
        north: f64,
        south: f64,
    },
    /// The radius is in metres on the earth.
    Circle {
        centre: Position,
        radius: f64,
    },
}

/// The names of shapes, in the order that they are looked up in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Point,
    MultiPoint,
    Line,
    MultiLine,
    Polygon,
    MultiPolygon,
    Collection,
    Box,
    Circle,
}

impl Kind {
    pub(super) const ALL: [(Self, &'static str); 9] = [
        (Self::Point, "Point"),
        (Self::MultiPoint, "MultiPoint"),
        (Self::Line, "LineString"),
        (Self::MultiLine, "MultiLineString"),
        (Self::Polygon, "Polygon"),
        (Self::MultiPolygon, "MultiPolygon"),
        (Self::Collection, "GeometryCollection"),
        (Self::Box, "Envelope"),
        (Self::Circle, "Circle"),
    ];

    pub(super) fn name(self) -> &'static str {
        Self::ALL.iter().find(|(kind, _)| *kind == self).map_or("", |(_, name)| name)
    }
}

impl From<Place> for Geometry {
    fn from(Place { x, y }: Place) -> Self {
        Self::Point(Position { x, y, z: f64::NAN })
    }
}

impl Geometry {
    pub fn kind(&self) -> Kind {
        match self {
            Self::Nothing(kind) => *kind,
            Self::Point(_) => Kind::Point,
            Self::MultiPoint(_) => Kind::MultiPoint,
            Self::Line(_) => Kind::Line,
            Self::MultiLine(_) => Kind::MultiLine,
            Self::Polygon(_) => Kind::Polygon,
            Self::MultiPolygon(_) => Kind::MultiPolygon,
            Self::Collection(_) => Kind::Collection,
            Self::Box { .. } => Kind::Box,
            Self::Circle { .. } => Kind::Circle,
        }
    }

    /// Whether `is` is true of it, or of something in it.
    pub fn any(&self, is: &impl Fn(&Self) -> bool) -> bool {
        is(self) || matches!(self, Self::Collection(all) if all.iter().any(|one| one.any(is)))
    }

    /// The height of one of its places, if any has one.
    pub fn height(&self) -> Option<f64> {
        let place = |at: &Position| (!at.z.is_nan()).then_some(at.z);
        let line = |line: &Vec<Position>| line.iter().find_map(place);
        match self {
            Self::Nothing(_) | Self::Box { .. } => None,
            Self::Point(at) | Self::Circle { centre: at, .. } => place(at),
            Self::MultiPoint(places) | Self::Line(places) => line(places),
            Self::MultiLine(lines) | Self::Polygon(lines) => lines.iter().find_map(line),
            Self::MultiPolygon(all) => all.iter().flatten().find_map(line),
            Self::Collection(all) => all.iter().find_map(Self::height),
        }
    }

    /// The same with a place at 0, 0 for every point and box that has none.
    /// Elasticsearch has them there in its indexes.
    pub fn grounded(self) -> Self {
        let zero = Position { x: 0.0, y: 0.0, z: f64::NAN };
        match self {
            Self::Nothing(Kind::Point | Kind::Box) => Self::Point(zero),
            Self::Collection(all) => Self::Collection(all.into_iter().map(Self::grounded).collect()),
            other => other,
        }
    }

    /// As a query looks for it, or as an index holds it.
    pub fn figure(&self, plane: Plane) -> Figure {
        let mut parts = Vec::new();
        self.add_to(plane, &mut parts);
        Figure::new(parts)
    }

    fn add_to(&self, plane: Plane, parts: &mut Vec<Part>) {
        let place = |at: &Position| plane.place(plane.held(at.x, at.y));
        let path = |line: &[Position]| {
            let mut places: Vec<Place> = line.iter().map(place).collect();
            // Close to each other they are the same.
            places.dedup();
            Path::new(places)
        };
        let region = |rings: &Rings| {
            let mut rings = rings.iter().map(|ring| path(ring));
            rings.next().map(|outer| Part::Region(Region::new(outer, rings.collect())))
        };
        match self {
            Self::Nothing(_) => {}
            Self::Point(at) => parts.push(Part::Place(place(at))),
            Self::MultiPoint(all) => parts.extend(all.iter().map(|at| Part::Place(place(at)))),
            Self::Line(line) => parts.push(Part::Line(path(line))),
            Self::MultiLine(lines) => parts.extend(lines.iter().map(|line| Part::Line(path(line)))),
            Self::Polygon(rings) => parts.extend(region(rings)),
            Self::MultiPolygon(all) => parts.extend(all.iter().filter_map(region)),
            Self::Collection(all) => all.iter().for_each(|one| one.add_to(plane, parts)),
            Self::Box { west, east, north, south } => {
                let sides = match (west > east, plane) {
                    (true, Plane::Earth) => vec![(*west, 180.0), (-180.0, *east)],
                    // There is no way around a flat map.
                    (true, Plane::Flat) => vec![(*east, *west)],
                    (false, _) => vec![(*west, *east)],
                };
                parts.extend(sides.into_iter().filter_map(|(west, east)| {
                    let corners = [(west, *south), (east, *south), (east, *north), (west, *north)];
                    let corners = corners.iter().chain(&corners[..1]);
                    region(&vec![corners.map(|(x, y)| Position { x: *x, y: *y, z: f64::NAN }).collect()])
                }));
            }
            Self::Circle { centre, radius } => parts.push(Part::Round(match plane {
                Plane::Earth => Round::on_earth(Point::new(centre.y, centre.x), *radius),
                Plane::Flat => Round::Flat { centre: Place::new(centre.x, centre.y), radius: *radius },
            })),
        }
    }
}
