//! Splits kept on local disk and memory-mapped.
//!
//! The bucket stays the only durable copy. A split held here is read with
//! plain memory access: no request, no cache lookup and no copy, and the
//! operating system decides which of its pages stay in memory. That makes a
//! node as fast as one with local storage for the splits it holds, and lets
//! it serve an index larger than its memory.
//!
//! Files are `<dir>/<index>/<split id>.split`. A split is immutable and its
//! id is never reused, so a file found here after a restart is still valid.

use std::collections::HashMap;
use std::fs::File;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use parking_lot::Mutex;
use ruskdb_common::{Error, Result, index_folder, index_in_folder};
use stable_deref_trait::StableDeref;
use tantivy::directory::OwnedBytes;

const EXTENSION: &str = "split";
const STAGING_EXTENSION: &str = "tmp";

struct StableMmap(memmap2::Mmap);

impl Deref for StableMmap {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.0
    }
}

// SAFETY: the mapping's address does not change when the handle is moved,
// which is all `StableDeref` requires.
#[allow(unsafe_code)]
unsafe impl StableDeref for StableMmap {}

fn map(path: &Path) -> Result<OwnedBytes> {
    let file = File::open(path).map_err(io_err)?;
    // SAFETY: a split file is written once under a temporary name, renamed
    // into place and never modified afterwards. Removing it only unlinks
    // the name; the mapping keeps the data until it is dropped.
    #[allow(unsafe_code)]
    let mapped = unsafe { memmap2::Mmap::map(&file) }.map_err(io_err)?;
    Ok(OwnedBytes::new(StableMmap(mapped)))
}

fn io_err(e: std::io::Error) -> Error {
    Error::Storage(format!("split cache: {e}"))
}

struct Entry {
    size: u64,
    /// Mapped on first use.
    bytes: Option<OwnedBytes>,
}

#[derive(Default)]
struct State {
    /// By (index, split id).
    entries: HashMap<(String, String), Entry>,
    bytes: u64,
}

/// What the cache holds, for reporting.
#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
pub struct SplitCacheStats {
    pub splits: usize,
    pub bytes: u64,
    pub max_bytes: u64,
}

pub struct SplitCache {
    dir: PathBuf,
    max_bytes: u64,
    state: Mutex<State>,
    /// While set, [`get`](SplitCache::get) finds nothing, so readers go to
    /// the bucket. For measuring cold reads without deleting the files.
    suspended: AtomicBool,
}

impl std::fmt::Debug for SplitCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SplitCache({:?}, max_bytes={})", self.dir, self.max_bytes)
    }
}

impl SplitCache {
    /// Opens the cache at `dir`, keeping complete split files already there
    /// and deleting anything else.
    pub fn open(dir: impl Into<PathBuf>, max_bytes: u64) -> Result<Arc<Self>> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir).map_err(io_err)?;
        let mut state = State::default();
        for index_dir in std::fs::read_dir(&dir).map_err(io_err)?.flatten() {
            let folder = index_dir.file_name();
            let Some(index) = folder.to_str().and_then(index_in_folder) else { continue };
            let Ok(files) = std::fs::read_dir(index_dir.path()) else { continue };
            for file in files.flatten() {
                let path = file.path();
                let id = path.file_stem().and_then(|s| s.to_str());
                let size = file.metadata().map(|m| m.len()).unwrap_or(0);
                let complete = path.extension().is_some_and(|e| e == EXTENSION) && size > 0;
                match (complete, id) {
                    (true, Some(id)) if state.bytes + size <= max_bytes => {
                        state.bytes += size;
                        state.entries.insert((index.clone(), id.to_string()), Entry { size, bytes: None });
                    }
                    _ => {
                        let _ = std::fs::remove_file(&path);
                    }
                }
            }
        }
        Ok(Arc::new(Self { dir, max_bytes, state: Mutex::new(state), suspended: AtomicBool::new(false) }))
    }

    /// The folder of an index. Names are checked long before they get here;
    /// this keeps a mistake there from reaching files outside the cache,
    /// where joining `/` would mean the root of the machine.
    fn folder(&self, index: &str) -> Result<PathBuf> {
        ruskdb_common::validate_index_name(index)?;
        Ok(self.dir.join(&*index_folder(index)))
    }

    fn path(&self, index: &str, id: &str, extension: &str) -> Result<PathBuf> {
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(Error::Storage(format!("split cache: invalid split id [{id}]")));
        }
        Ok(self.folder(index)?.join(format!("{id}.{extension}")))
    }

    pub fn set_suspended(&self, suspended: bool) {
        self.suspended.store(suspended, Relaxed);
    }

    pub fn is_suspended(&self) -> bool {
        self.suspended.load(Relaxed)
    }

    pub fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    pub fn stats(&self) -> SplitCacheStats {
        let state = self.state.lock();
        SplitCacheStats { splits: state.entries.len(), bytes: state.bytes, max_bytes: self.max_bytes }
    }

    /// Ids and sizes of the splits of `index` held here.
    pub fn held(&self, index: &str) -> Vec<(String, u64)> {
        let state = self.state.lock();
        state
            .entries
            .iter()
            .filter(|((i, _), _)| i == index)
            .map(|((_, id), e)| (id.clone(), e.size))
            .collect()
    }

    /// The indexes any split is held of.
    pub fn indexes(&self) -> Vec<String> {
        let mut names: Vec<String> =
            self.state.lock().entries.keys().map(|(index, _)| index.clone()).collect();
        names.sort_unstable();
        names.dedup();
        names
    }

    pub fn contains(&self, index: &str, id: &str) -> bool {
        self.state.lock().entries.contains_key(&(index.to_string(), id.to_string()))
    }

    /// The local file of a split, if it is held. For reading it as a file;
    /// it may be removed at any time, so open it promptly and handle absence.
    pub fn file(&self, index: &str, id: &str) -> Option<PathBuf> {
        if self.contains(index, id) { self.path(index, id, EXTENSION).ok() } else { None }
    }

    /// The split's bytes, mapped into memory, if it is held.
    pub fn get(&self, index: &str, id: &str) -> Option<OwnedBytes> {
        if self.is_suspended() {
            return None;
        }
        let key = (index.to_string(), id.to_string());
        let path = self.path(index, id, EXTENSION).ok()?;
        let mut state = self.state.lock();
        let entry = state.entries.get_mut(&key)?;
        if let Some(bytes) = &entry.bytes {
            return Some(bytes.clone());
        }
        match map(&path) {
            Ok(bytes) if bytes.len() as u64 == entry.size => {
                entry.bytes = Some(bytes.clone());
                Some(bytes)
            }
            // Unreadable or the wrong size: forget it, the bucket has it.
            _ => {
                let size = entry.size;
                state.entries.remove(&key);
                state.bytes -= size;
                let _ = std::fs::remove_file(&path);
                None
            }
        }
    }

    /// Where to write a split before [`commit`](Self::commit) adds it.
    pub fn staging_path(&self, index: &str, id: &str) -> Result<PathBuf> {
        let path = self.path(index, id, STAGING_EXTENSION)?;
        std::fs::create_dir_all(self.folder(index)?).map_err(io_err)?;
        Ok(path)
    }

    /// Adds the file written at [`staging_path`](Self::staging_path).
    pub fn commit(&self, index: &str, id: &str) -> Result<OwnedBytes> {
        let (staged, target) = (self.path(index, id, STAGING_EXTENSION)?, self.path(index, id, EXTENSION)?);
        match std::fs::rename(&staged, &target) {
            Ok(()) => {}
            // Two downloads of the same split raced and the other one won:
            // its file is this split, complete.
            Err(_) if target.exists() => {}
            Err(e) => return Err(io_err(e)),
        }
        self.register(index, id, &target)
    }

    fn register(&self, index: &str, id: &str, path: &Path) -> Result<OwnedBytes> {
        let bytes = map(path)?;
        let size = bytes.len() as u64;
        let mut state = self.state.lock();
        let entry = Entry { size, bytes: Some(bytes.clone()) };
        if let Some(old) = state.entries.insert((index.to_string(), id.to_string()), entry) {
            state.bytes -= old.size;
        }
        state.bytes += size;
        Ok(bytes)
    }

    /// Adds a split this node has just built, by linking to its file, if it
    /// fits. Saves downloading what was uploaded a moment ago.
    pub fn adopt(&self, index: &str, id: &str, source: &Path, size: u64) -> bool {
        if self.state.lock().bytes + size > self.max_bytes {
            return false;
        }
        let Ok(staged) = self.staging_path(index, id) else { return false };
        let _ = std::fs::remove_file(&staged);
        // A link, not a copy: both names are on the scratch volume, and the
        // builder deletes its own name when it is done.
        if std::fs::hard_link(source, &staged).is_err() && std::fs::copy(source, &staged).is_err() {
            return false;
        }
        self.commit(index, id).is_ok()
    }

    pub fn remove(&self, index: &str, id: &str) {
        let mut state = self.state.lock();
        if let Some(entry) = state.entries.remove(&(index.to_string(), id.to_string())) {
            state.bytes -= entry.size;
            if let Ok(path) = self.path(index, id, EXTENSION) {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    pub fn remove_index(&self, index: &str) {
        for (id, _) in self.held(index) {
            self.remove(index, &id);
        }
        if let Ok(folder) = self.folder(index) {
            let _ = std::fs::remove_dir_all(folder);
        }
    }

    /// Removes every split.
    pub fn clear(&self) {
        let keys: Vec<(String, String)> = self.state.lock().entries.keys().cloned().collect();
        for (index, id) in keys {
            self.remove(&index, &id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(cache: &SplitCache, index: &str, id: &str, data: &[u8]) -> OwnedBytes {
        std::fs::write(cache.staging_path(index, id).unwrap(), data).unwrap();
        cache.commit(index, id).unwrap()
    }

    #[test]
    fn commit_get_remove() {
        let dir = tempfile::tempdir().unwrap();
        let cache = SplitCache::open(dir.path(), 1 << 20).unwrap();
        assert!(cache.get("logs", "a").is_none());
        let bytes = write(&cache, "logs", "a", b"hello split");
        assert_eq!(bytes.as_slice(), b"hello split");
        assert_eq!(cache.get("logs", "a").unwrap().as_slice(), b"hello split");
        assert_eq!(cache.stats().bytes, 11);
        assert_eq!(cache.held("logs"), vec![("a".to_string(), 11)]);
        assert!(cache.held("other").is_empty());

        // A mapping outlives the removal of its file.
        cache.remove("logs", "a");
        assert_eq!(bytes.as_slice(), b"hello split");
        assert!(cache.get("logs", "a").is_none());
        assert_eq!(cache.stats().bytes, 0);
    }

    #[test]
    fn reopening_keeps_complete_files_only() {
        let dir = tempfile::tempdir().unwrap();
        {
            let cache = SplitCache::open(dir.path(), 1 << 20).unwrap();
            write(&cache, "logs", "a", b"aaaa");
            write(&cache, "logs", "b", b"bb");
            std::fs::write(cache.staging_path("logs", "c").unwrap(), b"partial").unwrap();
        }
        let cache = SplitCache::open(dir.path(), 1 << 20).unwrap();
        assert_eq!(cache.stats().splits, 2);
        assert_eq!(cache.stats().bytes, 6);
        assert_eq!(cache.get("logs", "b").unwrap().as_slice(), b"bb");
        assert!(!dir.path().join("logs/c.tmp").exists());

        // A smaller budget keeps only what fits.
        drop(cache);
        let cache = SplitCache::open(dir.path(), 4).unwrap();
        assert!(cache.stats().bytes <= 4);
    }

    /// Only the step from a name to a path is tested, never a removal: with
    /// a mistake here, removing one of these would delete real files.
    #[test]
    fn names_give_no_path_outside_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let cache = SplitCache::open(dir.path(), 1 << 20).unwrap();
        for name in ["/", "", ".", "..", "../logs", "logs/", "logs/..", "/etc", "a/b", "logs\0"] {
            assert!(cache.folder(name).is_err(), "{name:?}");
            assert!(cache.path(name, "a", EXTENSION).is_err(), "{name:?}");
        }
        for id in ["", "..", "../a", "a/b", "/a"] {
            assert!(cache.path("logs", id, EXTENSION).is_err(), "{id:?}");
        }
        assert_eq!(cache.folder("logs").unwrap(), dir.path().join("logs"));
        assert_eq!(cache.path("logs", "a", EXTENSION).unwrap(), dir.path().join("logs/a.split"));
    }

    #[test]
    fn adopt_respects_the_budget() {
        let dir = tempfile::tempdir().unwrap();
        let cache = SplitCache::open(dir.path().join("cache"), 10).unwrap();
        let built = dir.path().join("built");
        std::fs::write(&built, b"12345678").unwrap();
        assert!(cache.adopt("logs", "a", &built, 8));
        assert!(!cache.adopt("logs", "b", &built, 8));
        // The builder may delete its file; the cache keeps its own name.
        std::fs::remove_file(&built).unwrap();
        assert_eq!(cache.get("logs", "a").unwrap().as_slice(), b"12345678");
        cache.clear();
        assert_eq!(cache.stats().splits, 0);
    }
}
