//! Objects in `nested` fields, which are indexed one by one.
//!
//! The objects at one path make up a level: an index of their own, with a
//! schema of their own, in the same split as the documents they are in. The
//! files of its segments lie beside those of the others, which they cannot
//! be mistaken for. What else there is to say about the levels is in one more
//! file, which a split without such objects does not have.
//!
//! For each segment of the documents, a level has one with their objects, in
//! the order of the documents, or none if they have no objects there. The
//! same holds between a level and one within it. So the objects of one
//! document lie side by side, and [`Links`] say where.

mod levels;
mod links;
mod merge;
mod read;
mod write;

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;
use ruskdb_common::Result;
use serde::{Deserialize, Serialize};
use tantivy::directory::error::{DeleteError, LockError, OpenReadError, OpenWriteError};
use tantivy::directory::{
    Directory, DirectoryLock, FileHandle, Lock, OwnedBytes, WatchCallback, WatchHandle, WritePtr,
};

use crate::index_err;

pub use levels::{Level, Objects};
pub use links::Links;
pub(crate) use links::path_of as path_of_links;
pub use merge::{MergedSegment, NestedParts};
pub use read::SplitLevel;
pub use write::write_objects;

const META: &str = "meta.json";

/// The file that tells about the levels.
pub(crate) const LEVELS_FILE: &str = "nested.json";

const VERSION: u32 = 1;

#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct LevelsFile {
    version: u32,
    /// Each after the one around it.
    pub levels: Vec<LevelFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct LevelFile {
    pub path: String,
    /// The path of the level around it, unless that is the documents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub above: Option<String>,
    /// The `meta.json` of its index.
    pub meta: serde_json::Value,
    /// Its segments by those of the level around it.
    pub segments: BTreeMap<String, String>,
}

impl LevelsFile {
    fn new(levels: Vec<LevelFile>) -> Self {
        Self { version: VERSION, levels }
    }

    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let file: Self = serde_json::from_slice(bytes).map_err(index_err)?;
        match file.version {
            VERSION => Ok(file),
            other => Err(index_err(format!("nested objects written in an unknown way ({other})"))),
        }
    }
}

/// The files of one level: those of all of them, but a `meta.json` of its
/// own.
#[derive(Clone, Debug)]
pub(crate) struct LevelDirectory {
    files: Box<dyn Directory>,
    own: Arc<Mutex<HashMap<PathBuf, OwnedBytes>>>,
}

impl LevelDirectory {
    /// For an index that is still to be made.
    pub fn new(files: impl Directory) -> Self {
        Self { files: Box::new(files), own: Arc::default() }
    }

    pub fn with_meta(files: impl Directory, meta: Vec<u8>) -> Self {
        let directory = Self::new(files);
        directory.own.lock().insert(META.into(), OwnedBytes::new(meta));
        directory
    }

    pub fn meta(&self) -> Result<serde_json::Value> {
        let meta = self.atomic_read(Path::new(META)).map_err(index_err)?;
        serde_json::from_slice(&meta).map_err(index_err)
    }

    /// Whether what goes by this name differs between levels.
    fn is_own(path: &Path) -> bool {
        path == Path::new(META) || path.as_os_str().as_encoded_bytes().starts_with(b".")
    }
}

impl Directory for LevelDirectory {
    fn get_file_handle(&self, path: &Path) -> Result<Arc<dyn FileHandle>, OpenReadError> {
        if !Self::is_own(path) {
            return self.files.get_file_handle(path);
        }
        match self.own.lock().get(path) {
            Some(data) => Ok(Arc::new(data.clone())),
            None => Err(OpenReadError::FileDoesNotExist(path.to_path_buf())),
        }
    }

    fn exists(&self, path: &Path) -> Result<bool, OpenReadError> {
        match Self::is_own(path) {
            true => Ok(self.own.lock().contains_key(path)),
            false => self.files.exists(path),
        }
    }

    fn atomic_read(&self, path: &Path) -> Result<Vec<u8>, OpenReadError> {
        if !Self::is_own(path) {
            return self.files.atomic_read(path);
        }
        let data = self.own.lock().get(path).cloned();
        data.map(|data| data.to_vec()).ok_or_else(|| OpenReadError::FileDoesNotExist(path.to_path_buf()))
    }

    fn atomic_write(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        if !Self::is_own(path) {
            return self.files.atomic_write(path, data);
        }
        self.own.lock().insert(path.to_path_buf(), OwnedBytes::new(data.to_vec()));
        Ok(())
    }

    fn delete(&self, path: &Path) -> Result<(), DeleteError> {
        if !Self::is_own(path) {
            return self.files.delete(path);
        }
        let deleted = self.own.lock().remove(path);
        deleted.map(|_| ()).ok_or_else(|| DeleteError::FileDoesNotExist(path.to_path_buf()))
    }

    fn open_write(&self, path: &Path) -> Result<WritePtr, OpenWriteError> {
        self.files.open_write(path)
    }

    fn sync_directory(&self) -> io::Result<()> {
        self.files.sync_directory()
    }

    /// There is nobody to keep out: each level is written by one thread, or
    /// only read.
    fn acquire_lock(&self, _: &Lock) -> Result<DirectoryLock, LockError> {
        Ok(DirectoryLock::from(Box::new(())))
    }

    fn watch(&self, _: WatchCallback) -> tantivy::Result<WatchHandle> {
        Ok(WatchHandle::empty())
    }
}

/// Does something to each of `tasks`, on so many threads at most. The results
/// are in the order of the tasks.
fn in_parallel<T: Send, R: Send>(
    threads: usize,
    tasks: Vec<T>,
    run: impl Fn(T) -> Result<R> + Sync,
) -> Result<Vec<R>> {
    if threads < 2 || tasks.len() < 2 {
        return tasks.into_iter().map(run).collect();
    }
    let threads = threads.min(tasks.len());
    let done: Mutex<Vec<Option<Result<R>>>> = Mutex::new(tasks.iter().map(|_| None).collect());
    let tasks = Mutex::new(tasks.into_iter().enumerate());
    let work = || {
        loop {
            let Some((at, task)) = tasks.lock().next() else { break };
            let result = run(task);
            done.lock()[at] = Some(result);
        }
    };
    std::thread::scope(|scope| {
        for _ in 1..threads {
            scope.spawn(work);
        }
        work();
    });
    let missing = || Err(index_err("a thread that was writing nested objects has died"));
    done.into_inner().into_iter().map(|result| result.unwrap_or_else(missing)).collect()
}
