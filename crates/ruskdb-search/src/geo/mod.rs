//! Points and shapes: which documents have one in an area, and how far points
//! are from somewhere.

mod cells;
mod distances;
mod effort;
mod lying;
mod nearby;
mod options;
mod points;
mod sides;
mod within;

pub(crate) use self::distances::{Distance, Distances, Measure, Nearest, distance};
pub(crate) use self::effort::Effort;
pub(crate) use self::lying::LyingQuery;
pub(crate) use self::nearby::{nearby, nth};
pub(crate) use self::options::{
    Beyond, around, asked_point, invalid, is_plane, no_point, off_the_earth, unit,
};
pub(crate) use self::points::Points;
pub(crate) use self::sides::Sides;
pub(crate) use self::within::{Wanted, WithinQuery};
