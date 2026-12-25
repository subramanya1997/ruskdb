//! Places on the earth: how documents and queries write them, and what an
//! index holds of them.

mod distance;
mod geohash;
mod math;
mod point;
mod read;

pub use distance::{EARTH_RADIUS, haversine, plane_distance};
pub use geohash::{geohash, point_of_geohash};
pub use point::Point;
pub use read::{Rules, is_point_list, points_in, read_point};
