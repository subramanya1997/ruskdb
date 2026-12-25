//! Tantivy directories: one that reads a split from object storage, and one
//! that records reads so the hotcache can be built.

use std::collections::HashMap;
use std::io;
use std::ops::{Deref, Range};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use bytes::Bytes;
use parking_lot::Mutex;
use ruskdb_common::Result;
use ruskdb_storage::Storage;
use stable_deref_trait::StableDeref;
use tantivy::Directory;
use tantivy::HasLen;
use tantivy::directory::error::{DeleteError, LockError, OpenReadError, OpenWriteError};
use tantivy::directory::{DirectoryLock, FileHandle, Lock, OwnedBytes, WatchCallback, WatchHandle, WritePtr};
use tantivy::schema::Schema;

use crate::bundle::Footer;
use crate::deletes::DeletedDocs;

/// `Bytes` as a tantivy `OwnedBytes` backing store, without copying.
struct StableBytes(Bytes);

impl Deref for StableBytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.0
    }
}

// SAFETY: `Bytes` points at heap or static memory that does not move when the
// handle is moved, which is all `StableDeref` requires.
#[allow(unsafe_code)]
unsafe impl StableDeref for StableBytes {}

fn owned(bytes: Bytes) -> OwnedBytes {
    OwnedBytes::new(StableBytes(bytes))
}

fn read_only(path: &Path) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, format!("split is read-only: {path:?}"))
}

struct SplitFile {
    /// Position of the file within the split object.
    range: Range<u64>,
    /// Preloaded pieces of the file, sorted by start, non-overlapping.
    hot: Vec<(Range<u64>, Bytes)>,
}

struct Inner {
    storage: Storage,
    key: Arc<str>,
    size: u64,
    files: HashMap<PathBuf, Arc<SplitFile>>,
    runtime: tokio::runtime::Handle,
    /// The whole split, memory-mapped from local disk, once it is there.
    local: OnceLock<OwnedBytes>,
    /// Files that replace, or are missing from, those in the split.
    overlay: HashMap<PathBuf, Bytes>,
}

/// A read-only tantivy directory over one split object.
///
/// Reads are synchronous because tantivy's are: call into tantivy only from
/// blocking threads (`spawn_blocking`), never from an async task.
#[derive(Clone)]
pub struct SplitDirectory {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for SplitDirectory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SplitDirectory({})", self.inner.key)
    }
}

impl SplitDirectory {
    /// Fetches the footer and hotcache in one request.
    pub async fn open(storage: Storage, key: &str, size: u64, footer_offset: u64) -> Result<Self> {
        let tail = storage.get_range(key, footer_offset..size).await?;
        Self::from_tail(storage, key, size, tail, None)
    }

    /// Opens a split whose bytes are already mapped from local disk. Makes
    /// no request; `storage` and `key` only name the split.
    pub fn open_local(storage: Storage, key: &str, footer_offset: u64, local: OwnedBytes) -> Result<Self> {
        let size = local.len() as u64;
        if footer_offset > size {
            return Err(crate::index_err(format!("local copy of {key} is truncated")));
        }
        let tail = Bytes::copy_from_slice(&local.as_slice()[footer_offset as usize..]);
        Self::from_tail(storage, key, size, tail, Some(local))
    }

    fn from_tail(
        storage: Storage,
        key: &str,
        size: u64,
        tail: Bytes,
        local: Option<OwnedBytes>,
    ) -> Result<Self> {
        let (footer, _hot_len) = Footer::parse(&tail)?;
        let mut hot: Vec<Vec<(Range<u64>, Bytes)>> = vec![Vec::new(); footer.files.len()];
        for entry in &footer.hot {
            let len = (entry.end - entry.start) as usize;
            let offset = entry.offset as usize;
            hot[entry.file as usize].push((entry.start..entry.end, tail.slice(offset..offset + len)));
        }
        let files = footer
            .files
            .into_iter()
            .zip(hot)
            .map(|(file, mut hot)| {
                hot.sort_by_key(|(r, _)| r.start);
                (PathBuf::from(file.name), Arc::new(SplitFile { range: file.start..file.end, hot }))
            })
            .collect();
        Ok(Self {
            inner: Arc::new(Inner {
                storage,
                key: key.into(),
                size,
                files,
                runtime: tokio::runtime::Handle::current(),
                local: local.map(OnceLock::from).unwrap_or_default(),
                overlay: HashMap::new(),
            }),
        })
    }

    /// The same split with `deleted` left out of everything read from it.
    /// Call before the directory is shared, from a blocking thread.
    pub fn with_deletes(self, deleted: &DeletedDocs) -> Result<Self> {
        if deleted.is_empty() {
            return Ok(self);
        }
        let meta = self.atomic_read(Path::new("meta.json")).map_err(crate::index_err)?;
        let files = deleted.overlay(&meta)?;
        let mut inner =
            Arc::try_unwrap(self.inner).map_err(|_| crate::index_err("split is already in use"))?;
        inner.overlay.extend(files.into_iter().map(|(path, data)| (path, Bytes::from(data))));
        Ok(Self { inner: Arc::new(inner) })
    }

    /// The same split seen with a `schema` that may have come to have more
    /// fields since it was written. None of its documents has those. Call
    /// like [`with_deletes`](Self::with_deletes), and after it.
    pub fn with_schema(self, schema: &Schema) -> Result<Self> {
        let path = Path::new("meta.json");
        let meta = self.atomic_read(path).map_err(crate::index_err)?;
        let Some(meta) = widen(&meta, schema)? else { return Ok(self) };
        let mut inner =
            Arc::try_unwrap(self.inner).map_err(|_| crate::index_err("split is already in use"))?;
        inner.overlay.insert(path.to_path_buf(), Bytes::from(meta));
        Ok(Self { inner: Arc::new(inner) })
    }

    /// Switches reads to a local copy of the split. Readers already open
    /// on this directory use it from their next read.
    pub fn attach_local(&self, local: OwnedBytes) {
        if local.len() as u64 == self.inner.size {
            let _ = self.inner.local.set(local);
        }
    }

    /// Whether reads are served from a local copy.
    pub fn is_local(&self) -> bool {
        self.inner.local.get().is_some()
    }

    fn file(&self, path: &Path) -> Result<&Arc<SplitFile>, OpenReadError> {
        self.inner.files.get(path).ok_or_else(|| OpenReadError::FileDoesNotExist(path.to_path_buf()))
    }
}

/// The `meta.json` of an index with `schema` for its own, unless that has as
/// many fields already.
pub(crate) fn widen(meta: &[u8], schema: &Schema) -> Result<Option<Vec<u8>>> {
    let mut meta: serde_json::Value = serde_json::from_slice(meta).map_err(crate::index_err)?;
    let schema = serde_json::to_value(schema).map_err(crate::index_err)?;
    same_fields(&meta["schema"], &schema)?;
    if fields(&meta["schema"]).len() >= fields(&schema).len() {
        return Ok(None);
    }
    meta["schema"] = schema;
    serde_json::to_vec(&meta).map(Some).map_err(crate::index_err)
}

/// The fields of a schema written as JSON.
pub(crate) fn fields(schema: &serde_json::Value) -> &[serde_json::Value] {
    schema.as_array().map_or(&[], Vec::as_slice)
}

/// Fields are known by their number. If those of two schemas do not agree,
/// as far as both have them, one finds the values of another field or none:
/// better an error than a wrong answer.
pub(crate) fn same_fields(one: &serde_json::Value, other: &serde_json::Value) -> Result<()> {
    for (at, (a, b)) in fields(one).iter().zip(fields(other)).enumerate() {
        if a["name"] != b["name"] || a["type"] != b["type"] {
            return Err(crate::index_err(format!(
                "the split was written for another mapping: its field {at} is {} of type {}, not {} of type {}",
                a["name"], a["type"], b["name"], b["type"]
            )));
        }
    }
    Ok(())
}

#[derive(Debug)]
struct SplitFileHandle {
    dir: SplitDirectory,
    file: Arc<SplitFile>,
}

impl std::fmt::Debug for SplitFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SplitFile({:?})", self.range)
    }
}

impl HasLen for SplitFileHandle {
    fn len(&self) -> usize {
        (self.file.range.end - self.file.range.start) as usize
    }
}

impl FileHandle for SplitFileHandle {
    fn read_bytes(&self, range: Range<usize>) -> io::Result<OwnedBytes> {
        if range.is_empty() {
            return Ok(OwnedBytes::empty());
        }
        let (start, end) = (range.start as u64, range.end as u64);
        // Last hot piece starting at or before `start`.
        let idx = self.file.hot.partition_point(|(r, _)| r.start <= start);
        if idx > 0 {
            let (hot_range, bytes) = &self.file.hot[idx - 1];
            if end <= hot_range.end {
                let lo = (start - hot_range.start) as usize;
                return Ok(owned(bytes.slice(lo..lo + range.len())));
            }
        }
        let inner = &self.dir.inner;
        let absolute = self.file.range.start + start..self.file.range.start + end;
        if let Some(local) = inner.local.get() {
            return Ok(local.slice(absolute.start as usize..absolute.end as usize));
        }
        // Blocks already in memory need no hop onto the runtime.
        if let Some(bytes) = inner.storage.cached(&inner.key, inner.size, absolute.clone()) {
            return Ok(owned(bytes));
        }
        let bytes = inner
            .runtime
            .block_on(inner.storage.read_cached(&inner.key, inner.size, absolute))
            .map_err(io::Error::other)?;
        Ok(owned(bytes))
    }
}

impl Directory for SplitDirectory {
    fn get_file_handle(&self, path: &Path) -> Result<Arc<dyn FileHandle>, OpenReadError> {
        if let Some(data) = self.inner.overlay.get(path) {
            return Ok(Arc::new(owned(data.clone())));
        }
        let file = self.file(path)?.clone();
        Ok(Arc::new(SplitFileHandle { dir: self.clone(), file }))
    }

    fn exists(&self, path: &Path) -> Result<bool, OpenReadError> {
        Ok(self.inner.overlay.contains_key(path) || self.inner.files.contains_key(path))
    }

    fn atomic_read(&self, path: &Path) -> Result<Vec<u8>, OpenReadError> {
        let handle = self.get_file_handle(path)?;
        let bytes = handle
            .read_bytes(0..handle.len())
            .map_err(|e| OpenReadError::wrap_io_error(e, path.to_path_buf()))?;
        Ok(bytes.as_slice().to_vec())
    }

    fn delete(&self, path: &Path) -> Result<(), DeleteError> {
        Err(DeleteError::IoError { io_error: Arc::new(read_only(path)), filepath: path.to_path_buf() })
    }

    fn open_write(&self, path: &Path) -> Result<WritePtr, OpenWriteError> {
        Err(OpenWriteError::wrap_io_error(read_only(path), path.to_path_buf()))
    }

    fn atomic_write(&self, path: &Path, _data: &[u8]) -> io::Result<()> {
        Err(read_only(path))
    }

    fn sync_directory(&self) -> io::Result<()> {
        Ok(())
    }

    fn acquire_lock(&self, _lock: &Lock) -> Result<DirectoryLock, LockError> {
        // Nothing can write to a split, so there is nothing to lock against.
        Ok(DirectoryLock::from(Box::new(())))
    }

    fn watch(&self, _callback: WatchCallback) -> tantivy::Result<WatchHandle> {
        Ok(WatchHandle::empty())
    }
}

type ReadLog = Arc<Mutex<Vec<(PathBuf, Range<usize>)>>>;

/// Wraps a directory and logs every byte range read through it.
#[derive(Clone, Debug)]
pub(crate) struct RecordingDirectory {
    inner: Box<dyn Directory>,
    log: ReadLog,
}

impl RecordingDirectory {
    pub(crate) fn new(inner: impl Directory) -> Self {
        Self { inner: Box::new(inner), log: Arc::default() }
    }

    pub(crate) fn take(&self) -> Vec<(PathBuf, Range<usize>)> {
        std::mem::take(&mut self.log.lock())
    }
}

#[derive(Debug)]
struct RecordingHandle {
    inner: Arc<dyn FileHandle>,
    path: PathBuf,
    log: ReadLog,
}

impl HasLen for RecordingHandle {
    fn len(&self) -> usize {
        self.inner.len()
    }
}

impl FileHandle for RecordingHandle {
    fn read_bytes(&self, range: Range<usize>) -> io::Result<OwnedBytes> {
        self.log.lock().push((self.path.clone(), range.clone()));
        self.inner.read_bytes(range)
    }
}

impl Directory for RecordingDirectory {
    fn get_file_handle(&self, path: &Path) -> Result<Arc<dyn FileHandle>, OpenReadError> {
        let inner = self.inner.get_file_handle(path)?;
        Ok(Arc::new(RecordingHandle { inner, path: path.to_path_buf(), log: self.log.clone() }))
    }

    fn exists(&self, path: &Path) -> Result<bool, OpenReadError> {
        self.inner.exists(path)
    }

    fn atomic_read(&self, path: &Path) -> Result<Vec<u8>, OpenReadError> {
        let data = self.inner.atomic_read(path)?;
        self.log.lock().push((path.to_path_buf(), 0..data.len()));
        Ok(data)
    }

    fn delete(&self, path: &Path) -> Result<(), DeleteError> {
        self.inner.delete(path)
    }

    fn open_write(&self, path: &Path) -> Result<WritePtr, OpenWriteError> {
        self.inner.open_write(path)
    }

    fn atomic_write(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        self.inner.atomic_write(path, data)
    }

    fn sync_directory(&self) -> io::Result<()> {
        self.inner.sync_directory()
    }

    fn acquire_lock(&self, lock: &Lock) -> Result<DirectoryLock, LockError> {
        self.inner.acquire_lock(lock)
    }

    fn watch(&self, callback: WatchCallback) -> tantivy::Result<WatchHandle> {
        self.inner.watch(callback)
    }
}
