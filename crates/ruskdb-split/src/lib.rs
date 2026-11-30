//! The split file format and a tantivy `Directory` that reads it from object
//! storage.
//!
//! A split is one immutable object: concatenated tantivy segment files, a
//! hotcache of the bytes needed to open it, and a footer locating both.
