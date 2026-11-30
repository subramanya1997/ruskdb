//! Object storage access for R2, S3 and the local filesystem.
//!
//! Adds block-aligned range reads, request coalescing, a memory and NVMe
//! block cache, and per-query request accounting on top of `object_store`.
