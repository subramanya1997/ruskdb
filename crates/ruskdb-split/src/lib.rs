//! The split file format and a tantivy `Directory` that reads it from object
//! storage.
//!
//! A split is one immutable object: concatenated tantivy index files, a
//! hotcache of the bytes needed to open it, and a footer locating both.

mod bundle;
pub mod completion;
mod constant;
mod deletes;
mod directory;
mod document;
pub mod features;
mod fielddata;
mod flattened;
mod grow;
mod infer;
mod left_out;
mod local;
mod mapper;
mod marks;
mod nested;
mod numbers;
mod ranges;
mod runtime;
mod scratch;
mod scripted;
mod series;
mod shapes;
mod shingles;
mod synthetic;
mod tokens;
mod values;
mod vectors;
mod written;

pub use bundle::{
    BuiltSplit, BuiltSplitFile, Unpacked, apply_deletes, build_split, build_split_file, unpack_split,
    unpack_split_file,
};
pub use completion::CompletionField;
pub use constant::ConstantField;
pub use deletes::DeletedDocs;
pub use directory::SplitDirectory;
pub use document::Built;
pub use features::FeatureField;
pub use fielddata::{Fielddata, Frequencies};
pub use flattened::{Keyed, column_and_key, value_range, without_keys};
pub use grow::{check_files, combine_metas, complete_lengths, widest_schema};
pub use infer::ChosenTemplates;
pub use left_out::{LeftOut, returns_as_written};
pub use local::{SplitCache, SplitCacheStats};
pub use mapper::{
    DocMapper, ID_FIELD, MappedField, SOURCE_FIELD, SystemFields, maps_of, shapes_of, upper_ends,
    without_words,
};
pub use marks::SourceVectors;
pub use nested::{LEVELS_FILE, Level, Links, MergedSegment, NestedParts, Objects, SplitLevel, write_objects};
pub use numbers::{
    DocNumbers, IGNORED_FIELD, Names, PLACE_FIELD, ROUTING_FIELD, SegmentNumbers, SegmentTable, SplitNumbers,
    Versions,
};
pub use ranges::{End, Span, ip_at, place_of_ip};
pub use runtime::{FieldScript, Lookup, RuntimeField};
pub use scratch::ScratchDirectory;
pub use scripted::{ScriptClock, Tally, as_precise, metadata};
pub use series::{
    Identity, NO_ROUTING, Period, ROUTING_HASH_FIELD, SERIES_FIELD, Series, check_shards, check_times,
    complete, instant, route_by_dimensions,
};
pub use shingles::ToldShingles;
pub use tokens::TokenCounts;
pub use values::{Reading, Scalar, base64_text, ip_text, parse_ip, to_half};
pub use vectors::{
    DocIds, DocVector, FieldVectors, Magnitudes, Part, SegmentVectors, SpooledVectors, VectorField,
    VectorSpool, count_vectors, join_vectors,
};

/// The error for a failed read through tantivy. Trouble with the bucket,
/// which may pass, is told apart from trouble with the data.
pub fn read_error(e: impl Into<tantivy::TantivyError>) -> ruskdb_common::Error {
    use tantivy::TantivyError;
    use tantivy::directory::error::OpenReadError;
    let e = e.into();
    let io = match &e {
        TantivyError::IoError(io) => Some(io),
        TantivyError::OpenReadError(OpenReadError::IoError { io_error, .. }) => Some(io_error),
        _ => None,
    };
    match io.and_then(|io| io.get_ref()).and_then(|inner| inner.downcast_ref()) {
        Some(storage @ ruskdb_common::Error::Storage(_)) => storage.clone(),
        _ => index_err(e),
    }
}

pub(crate) fn index_err(e: impl std::fmt::Display) -> ruskdb_common::Error {
    ruskdb_common::Error::Index(e.to_string())
}
