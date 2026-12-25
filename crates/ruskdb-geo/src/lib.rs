//! Places on the earth: how documents and queries write them, and what an
//! index holds of them.

mod geohash;
mod point;
mod read;

pub use geohash::{geohash, point_of_geohash};
pub use point::Point;
pub use read::{Rules, is_point_list, read_point};
