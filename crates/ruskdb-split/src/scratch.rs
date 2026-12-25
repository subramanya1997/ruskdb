//! A folder in which an index is put together before it becomes a split.
//!
//! Whoever made the folder is the only one to use it, and throws it away.
//! What must survive a crash is the split in the bucket. So nothing in here
//! is synced, which tantivy does with every file, and as long as the index is
//! small there are no files at all. Creating and syncing a dozen of them
//! would take longer than all else when a few documents are written.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;
use ruskdb_common::Error;
use tantivy::directory::error::{DeleteError, LockError, OpenReadError, OpenWriteError};
use tantivy::directory::{
    AntiCallToken, Directory, DirectoryLock, FileHandle, Lock, MmapDirectory, OwnedBytes, TerminatingWrite,
    WatchCallback, WatchHandle, WritePtr,
};

use crate::index_err;

/// How much of an index is held in memory. What comes on top goes to files.
const ROOM: usize = 8 << 20;

#[derive(Debug, Clone)]
pub struct ScratchDirectory(Arc<Inner>);

#[derive(Debug)]
struct Inner {
    root: PathBuf,
    disk: MmapDirectory,
    room: usize,
    held: Mutex<Held>,
}

/// The files in memory. If there is one of that name on disk as well, that
/// has been replaced.
#[derive(Debug, Default)]
struct Held {
    files: HashMap<PathBuf, OwnedBytes>,
    bytes: usize,
}

impl Held {
    fn remove(&mut self, path: &Path) -> bool {
        let before = self.files.remove(path);
        self.bytes -= before.as_ref().map_or(0, |data| data.len());
        before.is_some()
    }
}

impl ScratchDirectory {
    /// Holds the first of what is written in memory. `root` has to exist.
    pub fn open(root: &Path) -> ruskdb_common::Result<Self> {
        Self::with_room(root, ROOM)
    }

    /// Leaves everything in files, for whoever looks for them there.
    pub fn on_disk(root: &Path) -> ruskdb_common::Result<Self> {
        Self::with_room(root, 0)
    }

    fn with_room(root: &Path, room: usize) -> ruskdb_common::Result<Self> {
        let disk = MmapDirectory::open(root).map_err(index_err)?;
        Ok(Self(Arc::new(Inner { root: root.to_path_buf(), disk, room, held: Mutex::default() })))
    }

    /// Whether so many more bytes may be held, and are counted from now on.
    fn reserve(&self, bytes: usize) -> bool {
        let mut held = self.0.held.lock();
        let fits = bytes <= self.0.room.saturating_sub(held.bytes);
        held.bytes += if fits { bytes } else { 0 };
        fits
    }

    fn held(&self, path: &Path) -> Option<OwnedBytes> {
        self.0.held.lock().files.get(path).cloned()
    }

    pub(crate) fn has(&self, path: &Path) -> bool {
        self.0.held.lock().files.contains_key(path) || self.0.root.join(path).is_file()
    }

    /// Writes a file, in place of one there may be.
    pub(crate) fn put(&self, path: &Path, data: Vec<u8>) -> io::Result<()> {
        if self.reserve(data.len()) {
            let mut held = self.0.held.lock();
            held.remove(path);
            held.files.insert(path.to_path_buf(), OwnedBytes::new(data));
            return Ok(());
        }
        // Whoever reads the file meanwhile sees it as it was or as it will be.
        let target = self.0.root.join(path);
        let mut next = target.clone().into_os_string();
        next.push(".next");
        std::fs::write(&next, data)?;
        std::fs::rename(next, target)?;
        self.0.held.lock().remove(path);
        Ok(())
    }

    /// Writes a new file of `length` bytes. Fails if there are less.
    pub(crate) fn receive(
        &self,
        path: &Path,
        length: u64,
        from: &mut impl Read,
    ) -> ruskdb_common::Result<()> {
        let received = match usize::try_from(length).is_ok_and(|length| self.reserve(length)) {
            true => {
                let mut data = Vec::with_capacity(length as usize);
                from.read_to_end(&mut data).map_err(index_err)?;
                let received = data.len() as u64;
                self.0.held.lock().files.insert(path.to_path_buf(), OwnedBytes::new(data));
                received
            }
            false => {
                let mut file = File::create(self.0.root.join(path)).map_err(index_err)?;
                io::copy(from, &mut file).map_err(index_err)?
            }
        };
        match received == length {
            true => Ok(()),
            false => Err(Error::Index(format!("split file is truncated at {}", path.display()))),
        }
    }

    /// Appends a file to `out`, and returns its length.
    pub(crate) fn copy_to(&self, path: &Path, out: &mut impl Write) -> io::Result<u64> {
        match self.held(path) {
            Some(data) => out.write_all(&data).map(|()| data.len() as u64),
            None => io::copy(&mut File::open(self.0.root.join(path))?, out),
        }
    }
}

/// A file being written. It moves to disk when there is no more room.
struct Writer {
    path: PathBuf,
    directory: ScratchDirectory,
    held: Vec<u8>,
    file: Option<File>,
}

impl Writer {
    fn create(&self) -> io::Result<File> {
        OpenOptions::new().write(true).create_new(true).open(self.directory.0.root.join(&self.path))
    }
}

impl Write for Writer {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.file.is_none() {
            if self.directory.reserve(data.len()) {
                self.held.extend_from_slice(data);
                return Ok(data.len());
            }
            let mut file = self.create()?;
            file.write_all(&self.held)?;
            let mut all = self.directory.0.held.lock();
            all.bytes -= std::mem::take(&mut self.held).len();
            all.remove(&self.path);
            self.file = Some(file);
        }
        self.file.as_mut().expect("has just been created").write(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl TerminatingWrite for Writer {
    fn terminate_ref(&mut self, _: AntiCallToken) -> io::Result<()> {
        if self.file.is_none() {
            let data = OwnedBytes::new(std::mem::take(&mut self.held));
            self.directory.0.held.lock().files.insert(self.path.clone(), data);
        }
        Ok(())
    }
}

impl Directory for ScratchDirectory {
    fn get_file_handle(&self, path: &Path) -> Result<Arc<dyn FileHandle>, OpenReadError> {
        match self.held(path) {
            Some(data) => Ok(Arc::new(data)),
            None => self.0.disk.get_file_handle(path),
        }
    }

    fn exists(&self, path: &Path) -> Result<bool, OpenReadError> {
        Ok(self.0.held.lock().files.contains_key(path) || self.0.disk.exists(path)?)
    }

    fn atomic_read(&self, path: &Path) -> Result<Vec<u8>, OpenReadError> {
        match self.held(path) {
            Some(data) => Ok(data.to_vec()),
            None => self.0.disk.atomic_read(path),
        }
    }

    fn delete(&self, path: &Path) -> Result<(), DeleteError> {
        let was_held = self.0.held.lock().remove(path);
        // It may have taken the place of one on disk.
        match self.0.disk.delete(path) {
            Err(DeleteError::FileDoesNotExist(_)) if was_held => Ok(()),
            result => result,
        }
    }

    fn open_write(&self, path: &Path) -> Result<WritePtr, OpenWriteError> {
        let failed = |error: io::Error| match error.kind() {
            io::ErrorKind::AlreadyExists => OpenWriteError::FileAlreadyExists(path.to_path_buf()),
            _ => OpenWriteError::wrap_io_error(error, path.to_path_buf()),
        };
        if self.has(path) {
            return Err(OpenWriteError::FileAlreadyExists(path.to_path_buf()));
        }
        let (held, file) = (Vec::new(), None);
        let mut writer = Writer { path: path.to_path_buf(), directory: self.clone(), held, file };
        match self.0.room {
            0 => writer.file = Some(writer.create().map_err(failed)?),
            // There from now on, as a file would be.
            _ => _ = self.0.held.lock().files.insert(path.to_path_buf(), OwnedBytes::empty()),
        }
        Ok(BufWriter::new(Box::new(writer)))
    }

    fn atomic_write(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        self.put(path, data.to_vec())
    }

    fn sync_directory(&self) -> io::Result<()> {
        Ok(())
    }

    /// There is nobody to keep out.
    fn acquire_lock(&self, _: &Lock) -> Result<DirectoryLock, LockError> {
        Ok(DirectoryLock::from(Box::new(())))
    }

    fn watch(&self, callback: WatchCallback) -> tantivy::Result<WatchHandle> {
        self.0.disk.watch(callback)
    }
}

#[cfg(test)]
mod tests {
    use tantivy::schema::{STORED, Schema, TEXT};
    use tantivy::{Index, IndexWriter, doc};

    use super::*;

    fn files(folder: &Path) -> usize {
        std::fs::read_dir(folder).unwrap().count()
    }

    #[test]
    fn an_index_is_the_same_in_memory_in_files_and_in_both() {
        for room in [0, 500, 2000, ROOM] {
            let folder = tempfile::tempdir().unwrap();
            let directory = ScratchDirectory::with_room(folder.path(), room).unwrap();
            let mut schema = Schema::builder();
            let text = schema.add_text_field("text", TEXT | STORED);
            let index = Index::builder().schema(schema.build()).open_or_create(directory.clone()).unwrap();
            let mut writer: IndexWriter = index.writer_with_num_threads(1, 15_000_000).unwrap();
            for word in ["one", "two"] {
                writer.add_document(doc!(text => word)).unwrap();
                writer.commit().unwrap();
            }
            writer.merge(&index.searchable_segment_ids().unwrap()).wait().unwrap();
            writer.garbage_collect_files().wait().unwrap();
            writer.wait_merging_threads().unwrap();

            let again = Index::open(directory.clone()).unwrap();
            assert_eq!(again.searchable_segment_ids().unwrap().len(), 1, "{room}");
            assert_eq!(again.reader().unwrap().searcher().num_docs(), 2, "{room}");
            assert!(again.validate_checksum().unwrap().is_empty(), "{room}");
            assert_eq!(files(folder.path()) == 0, room == ROOM, "{room}");
            let held = directory.0.held.lock();
            assert_eq!(held.bytes, held.files.values().map(|data| data.len()).sum::<usize>(), "{room}");
            assert!(held.bytes <= room, "{room}");
        }
    }

    #[test]
    fn a_file_moves_to_disk_when_there_is_no_more_room() {
        let folder = tempfile::tempdir().unwrap();
        let directory = ScratchDirectory::with_room(folder.path(), 20_000).unwrap();
        let (path, data) = (Path::new("a"), (0..30_000).map(|n| n as u8).collect::<Vec<_>>());
        let mut writer = directory.open_write(path).unwrap();
        assert!(directory.exists(path).unwrap());
        assert!(matches!(directory.open_write(path), Err(OpenWriteError::FileAlreadyExists(_))));
        data.chunks(1000).for_each(|part| writer.write_all(part).unwrap());
        writer.terminate().unwrap();
        assert!(matches!(directory.open_write(path), Err(OpenWriteError::FileAlreadyExists(_))));
        assert_eq!((files(folder.path()), directory.0.held.lock().bytes), (1, 0));
        assert_eq!(directory.open_read(path).unwrap().read_bytes().unwrap().as_slice(), data);
        directory.delete(path).unwrap();
        assert!(!directory.exists(path).unwrap());
        assert!(directory.delete(path).is_err());
    }

    #[test]
    fn what_is_replaced_is_gone_wherever_it_was() {
        let folder = tempfile::tempdir().unwrap();
        let directory = ScratchDirectory::with_room(folder.path(), 10).unwrap();
        let path = Path::new("a");
        for data in ["short", "much longer than there is room", "x", "again longer than there is room"] {
            directory.atomic_write(path, data.as_bytes()).unwrap();
            assert_eq!(directory.atomic_read(path).unwrap(), data.as_bytes());
            let mut out = Vec::new();
            assert_eq!(directory.copy_to(path, &mut out).unwrap(), data.len() as u64);
            assert_eq!(out, data.as_bytes());
        }
        assert_eq!((files(folder.path()), directory.0.held.lock().bytes), (1, 0));
    }

    #[test]
    fn a_file_that_ends_early_is_refused() {
        let folder = tempfile::tempdir().unwrap();
        for room in [0, 100] {
            let directory = ScratchDirectory::with_room(folder.path(), room).unwrap();
            directory.receive(Path::new("whole"), 3, &mut &b"abc"[..]).unwrap();
            assert_eq!(directory.atomic_read(Path::new("whole")).unwrap(), b"abc");
            assert!(directory.receive(Path::new("cut"), 4, &mut &b"abc"[..]).is_err());
        }
    }
}
