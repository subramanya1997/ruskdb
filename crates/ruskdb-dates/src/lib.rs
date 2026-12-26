//! Dates the way Elasticsearch handles them: formats, date math, time zones
//! and the buckets of date histograms.
//!
//! A moment is a number of nanoseconds since 1970-01-01T00:00:00Z. It has
//! 128 bits, because a `date` field may hold years far outside the 584 that
//! 64 bits of nanoseconds cover.

mod civil;
mod epoch;
mod format;
mod iso;
mod math;
mod named;
mod names;
mod parse;
mod pattern;
mod print;
mod resolve;
mod rounding;
mod zone;
mod zone_names;

use std::fmt;

pub use crate::epoch::{to_millis, to_nanos};
pub use crate::format::{DateFormat, Locale};
pub use crate::rounding::{Interval, NotATime, Rounding, duration, parse_offset, time_in_nanos};
pub use crate::zone::TimeZone;

/// Why a format, a text or a time zone was refused, in the words
/// Elasticsearch has for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DateError(String);

impl DateError {
    pub(crate) fn new(text: impl Into<String>) -> DateError {
        DateError(text.into())
    }
}

impl fmt::Display for DateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DateError {}
