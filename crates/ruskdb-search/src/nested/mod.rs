//! Nested objects, which are searched in the index that each split has of
//! them. Here the numbers of objects and of the documents they are in become
//! each other.

pub(crate) mod given;
pub(crate) mod inner;
pub(crate) mod inside;
pub(crate) mod levels;
pub(crate) mod query;
pub(crate) mod sort;
mod wide;
