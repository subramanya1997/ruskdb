//! Places on the earth: how documents and queries write them, and what an
//! index holds of them.

mod area;
mod distance;
mod geohash;
mod grid;
mod math;
mod point;
mod polygon;
mod read;
mod shape;
mod sieve;
mod units;

pub use area::{Area, Block, Lies};
pub use distance::{EARTH_RADIUS, Origin, corner_area, haversine, plane_distance};
pub use geohash::{
    geohash, geohash_corners, geohash_neighbours, geohash_number, letters_for, name_of_geohash,
    point_of_geohash,
};
pub use grid::{GridError, geohash_block, tile_block, tile_of, tiles_in};
pub use point::{Point, wrapped};
pub use polygon::Polygon;
pub use read::{NOT_NUMBERS, Rules, is_point_list, points_in, read_place, read_point, read_unchecked};
pub use shape::{
    Budget, Figure, Frame, Geometry, Kind as ShapeKind, Place, Plane, Position, Reading, Relation, Sketch,
    Stopped, Toll, shape_cells_around, turns_left,
};
pub use sieve::Sieve;
pub use units::{metres_in, metres_of};
