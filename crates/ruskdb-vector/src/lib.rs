//! Clustered (IVF) vector index designed for object storage.
//!
//! Centroids live in the split hotcache; each cluster is one contiguous range
//! of quantized codes, reranked against full-precision vectors.
