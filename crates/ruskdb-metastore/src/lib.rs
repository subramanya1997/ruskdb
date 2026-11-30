//! The manifest: which splits make up each index.
//!
//! Each version is a new object written with put-if-absent, so concurrent
//! writers cannot both commit the same version. Indexer ownership is fenced
//! by an epoch stored in the manifest.
