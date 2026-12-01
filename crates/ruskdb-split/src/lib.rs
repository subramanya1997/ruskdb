//! The split file format and a tantivy `Directory` that reads it from object
//! storage.
//!
//! A split is one immutable object: concatenated tantivy index files, a
//! hotcache of the bytes needed to open it, and a footer locating both.

mod bundle;
mod directory;
mod local;
mod mapper;

pub use bundle::{
    BuiltSplit, BuiltSplitFile, build_split, build_split_file, unpack_split, unpack_split_file,
};
pub use directory::SplitDirectory;
pub use local::{SplitCache, SplitCacheStats};
pub use mapper::{DocMapper, ID_FIELD, SOURCE_FIELD, parse_date_micros};

pub(crate) fn index_err(e: impl std::fmt::Display) -> ruskdb_common::Error {
    ruskdb_common::Error::Index(e.to_string())
}
