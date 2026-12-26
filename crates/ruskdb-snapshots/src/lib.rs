//! Snapshots of indexes, and the repositories that they are kept in.
//!
//! The files of an index never change, so a snapshot is a copy of those that
//! the repository does not have yet, and a list of all. What makes it valid is
//! one line in the [`catalogue`]; whoever makes one can stop at any moment and
//! leaves either all of it or something that is seen to be nothing.
//!
//! This crate knows of files, manifests and the clock of the store. What
//! clients ask for, and how, is up to the server.

pub mod catalogue;
mod id;
mod making;
mod neighbours;
mod places;
mod record;
mod removing;
mod repository;

use serde::{Deserialize, Serialize};

pub use catalogue::{Catalogue, Line, State};
pub use id::Id;
pub use making::{Attempt, Order};
pub use neighbours::Place;
pub use places::{Allowed, BUCKET_OPTION, FOLDER_OPTION, Location};
pub use record::{Failure, File, IndexRecord, Kept, Plan, Record, Surroundings};
pub use removing::Cleared;
pub use repository::{Patience, Repository, Terms};

/// How far somebody has come.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Progress {
    pub indexes: usize,
    pub indexes_done: usize,
    /// All that belong to the indexes that were looked at so far.
    pub files: usize,
    pub bytes: u64,
    /// Those that have to be copied.
    pub new_files: usize,
    pub new_bytes: u64,
    pub copied_files: usize,
    pub copied_bytes: u64,
}
