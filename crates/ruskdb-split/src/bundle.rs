//! The on-bucket layout of a split.
//!
//! ```text
//! [ index files, concatenated ]
//! [ hotcache: byte ranges tantivy reads while opening the index ]   <- footer_offset
//! [ footer: JSON file table and hotcache table ]
//! [ footer length: u32 LE ][ magic "RSK1" ]
//! ```
//!
//! `footer_offset` is recorded in the manifest, so a searcher fetches
//! everything from there to the end in one request and can open the index
//! without touching the bucket again.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};

use bytes::Bytes;
use ruskdb_common::{Error, Result};
use serde::{Deserialize, Serialize};
use tantivy::directory::Directory;
use tantivy::{Index, ReloadPolicy};

use crate::completion::{CompletionField, Weights, count_bytes, weights_path, write_weights};
use crate::deletes::DeletedDocs;
use crate::directory::RecordingDirectory;
use crate::index_err;
use crate::nested::{LEVELS_FILE, LevelDirectory, LevelsFile, path_of_links};
use crate::numbers::{HOT_TABLE_BYTES, table_path};
use crate::scratch::ScratchDirectory;
use crate::vectors::{SegmentVectors, vectors_path};

pub(crate) const MAGIC: &[u8; 4] = b"RSK1";
const FORMAT_VERSION: u32 = 1;
/// Open-time reads larger than this are left out of the hotcache and fetched
/// on demand, so one oversized read cannot bloat every split open.
const MAX_HOT_RANGE: usize = 4 << 20;

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct FileEntry {
    pub name: String,
    pub start: u64,
    pub end: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct HotEntry {
    /// Index into `Footer::files`.
    pub file: u32,
    /// Range within that file.
    pub start: u64,
    pub end: u64,
    /// Where the bytes sit, relative to `footer_offset`.
    pub offset: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Footer {
    pub version: u32,
    pub files: Vec<FileEntry>,
    pub hot: Vec<HotEntry>,
}

impl Footer {
    /// Parses the tail of a split: everything from `footer_offset` to the end.
    /// Returns the footer and the length of the hotcache region before it.
    pub(crate) fn parse(tail: &[u8]) -> Result<(Footer, usize)> {
        let corrupt = |why: &str| Error::Index(format!("corrupt split footer: {why}"));
        if tail.len() < 8 || &tail[tail.len() - 4..] != MAGIC {
            return Err(corrupt("bad magic"));
        }
        let len_at = tail.len() - 8;
        let footer_len = u32::from_le_bytes(tail[len_at..len_at + 4].try_into().unwrap()) as usize;
        let json_start = len_at.checked_sub(footer_len).ok_or_else(|| corrupt("bad length"))?;
        let footer: Footer =
            serde_json::from_slice(&tail[json_start..len_at]).map_err(|e| corrupt(&e.to_string()))?;
        if footer.version != FORMAT_VERSION {
            return Err(corrupt(&format!("unsupported version {}", footer.version)));
        }
        Ok((footer, json_start))
    }
}

pub struct BuiltSplit {
    pub data: Bytes,
    pub footer_offset: u64,
    pub num_docs: u64,
    /// Bytes of each field of suggestions.
    pub suggested_bytes: BTreeMap<String, u64>,
}

/// A split written to a local file, ready to upload.
pub struct BuiltSplitFile {
    pub path: PathBuf,
    pub size_bytes: u64,
    pub footer_offset: u64,
    pub num_docs: u64,
    /// Bytes of each field of suggestions.
    pub suggested_bytes: BTreeMap<String, u64>,
}

/// Packs the committed tantivy index in `scratch` into a split held in memory.
/// For large indexes use [`build_split_file`], which never holds the split
/// in memory.
pub fn build_split(scratch: &ScratchDirectory) -> Result<BuiltSplit> {
    let mut data = Vec::new();
    let layout = write_split(scratch, &mut data)?;
    let Layout { footer_offset, num_docs, suggested_bytes, .. } = layout;
    Ok(BuiltSplit { data: Bytes::from(data), footer_offset, num_docs, suggested_bytes })
}

/// Packs the committed tantivy index in `scratch` into a split at `out`,
/// streaming from the index files.
pub fn build_split_file(scratch: &ScratchDirectory, out: &Path) -> Result<BuiltSplitFile> {
    let mut writer = BufWriter::with_capacity(1 << 20, File::create(out).map_err(index_err)?);
    let layout = write_split(scratch, &mut writer)?;
    // No fsync: this is a scratch file, read back once and deleted. The
    // bucket is what makes the split durable.
    writer.into_inner().map_err(index_err)?;
    Ok(BuiltSplitFile {
        path: out.to_path_buf(),
        size_bytes: layout.size_bytes,
        footer_offset: layout.footer_offset,
        num_docs: layout.num_docs,
        suggested_bytes: layout.suggested_bytes,
    })
}

struct Layout {
    size_bytes: u64,
    footer_offset: u64,
    num_docs: u64,
    suggested_bytes: BTreeMap<String, u64>,
}

fn write_split(scratch: &ScratchDirectory, out: &mut impl Write) -> Result<Layout> {
    let recorder = RecordingDirectory::new(scratch.clone());
    let index = Index::open(recorder.clone()).map_err(index_err)?;

    // Only files the committed segments reference; leftovers from in-flight
    // merges or uncollected garbage stay out.
    let mut names: Vec<PathBuf> = vec![PathBuf::from("meta.json")];
    let mut num_docs = 0u64;
    let metas = index.load_metas().map_err(index_err)?;
    for segment in &metas.segments {
        num_docs += u64::from(segment.num_docs());
    }
    names.extend(metas.list_segment_files());
    let tables = metas.segments.iter().map(|segment| table_path(&segment.id().uuid_string()));
    names.extend(tables);
    names.extend(metas.segments.iter().map(|segment| vectors_path(&segment.id().uuid_string())));
    let suggests =
        index.schema().fields().any(|(_, entry)| CompletionField::is_called(entry.name()).is_some());
    if suggests {
        write_weights(scratch)?;
        names.extend(metas.segments.iter().map(|segment| weights_path(&segment.id().uuid_string())));
    }
    let searcher = replay(&index, scratch, &recorder, table_path)?;
    for segment in &metas.segments {
        let segment = segment.id().uuid_string();
        SegmentVectors::open(index.directory(), &segment)?;
        if suggests {
            Weights::open(index.directory(), &segment, "")?;
        }
    }
    let levels = Path::new(LEVELS_FILE);
    if scratch.has(levels) {
        names.push(levels.to_path_buf());
        let file = LevelsFile::parse(&recorder.atomic_read(levels).map_err(index_err)?)?;
        for level in file.levels {
            let meta = level.meta.to_string().into_bytes();
            let index = Index::open(LevelDirectory::with_meta(recorder.clone(), meta)).map_err(index_err)?;
            names.extend(index.load_metas().map_err(index_err)?.list_segment_files());
            names.extend(level.segments.values().map(|segment| path_of_links(segment)));
            names.extend(level.segments.values().map(|segment| vectors_path(segment)));
            for segment in level.segments.values() {
                SegmentVectors::open(index.directory(), segment)?;
            }
            replay(&index, scratch, &recorder, path_of_links)?;
        }
    }
    names.retain(|name| scratch.has(name));
    names.sort();
    let recorded = recorder.take();
    let mut suggested_bytes = BTreeMap::new();
    for segment in searcher.segment_readers().iter().filter(|_| suggests) {
        count_bytes(index.directory(), segment, &mut suggested_bytes)?;
    }
    drop(searcher);

    let mut written = 0u64;
    let mut files = Vec::with_capacity(names.len());
    for name in &names {
        let len = scratch.copy_to(name, out).map_err(index_err)?;
        files.push(FileEntry {
            name: name.to_string_lossy().into_owned(),
            start: written,
            end: written + len,
        });
        written += len;
    }
    let footer_offset = written;

    // Coalesce recorded ranges per file, then copy them after the files.
    let mut by_file: BTreeMap<usize, Vec<Range<usize>>> = BTreeMap::new();
    for (path, range) in recorded {
        if let Some(i) = names.iter().position(|n| n == &path)
            && range.len() <= MAX_HOT_RANGE
            && !range.is_empty()
        {
            by_file.entry(i).or_default().push(range);
        }
    }
    let mut hot = Vec::new();
    for (i, mut ranges) in by_file {
        ranges.sort_by_key(|r| r.start);
        let mut merged: Vec<Range<usize>> = Vec::new();
        for r in ranges {
            match merged.last_mut() {
                Some(last) if r.start <= last.end => last.end = last.end.max(r.end),
                _ => merged.push(r),
            }
        }
        let file = scratch.open_read(&names[i]).map_err(index_err)?;
        for r in merged {
            out.write_all(&file.slice(r.clone()).read_bytes().map_err(index_err)?).map_err(index_err)?;
            hot.push(HotEntry {
                file: i as u32,
                start: r.start as u64,
                end: r.end as u64,
                offset: written - footer_offset,
            });
            written += r.len() as u64;
        }
    }

    let footer =
        serde_json::to_vec(&Footer { version: FORMAT_VERSION, files, hot }).map_err(Error::internal)?;
    out.write_all(&footer).map_err(index_err)?;
    out.write_all(&(footer.len() as u32).to_le_bytes()).map_err(index_err)?;
    out.write_all(MAGIC).map_err(index_err)?;
    written += footer.len() as u64 + 8;
    out.flush().map_err(index_err)?;

    Ok(Layout { size_bytes: written, footer_offset, num_docs, suggested_bytes })
}

/// Does what a searcher does when it opens an index, so that every range of
/// bytes that takes is recorded. `beside` has the name of the file that goes
/// with each segment.
fn replay(
    index: &Index,
    scratch: &ScratchDirectory,
    recorder: &RecordingDirectory,
    beside: fn(&str) -> PathBuf,
) -> Result<tantivy::Searcher> {
    let reader = index.reader_builder().reload_policy(ReloadPolicy::Manual).try_into().map_err(index_err)?;
    let searcher: tantivy::Searcher = reader.searcher();
    for segment in searcher.segment_readers() {
        for (field, entry) in index.schema().fields() {
            if entry.is_indexed() {
                segment.inverted_index(field).map_err(index_err)?;
            }
        }
        segment.get_store_reader(1).map_err(index_err)?;
        let table = beside(&segment.segment_id().uuid_string());
        if scratch.get_file_handle(&table).is_ok_and(|table| table.len() as u64 <= HOT_TABLE_BYTES) {
            recorder.atomic_read(&table).map_err(index_err)?;
        }
    }
    Ok(searcher)
}

/// Marks `deleted` as deleted in the index files a split was unpacked to, so
/// merging leaves those documents out. `meta` is what unpacking returned;
/// the result takes its place.
pub fn apply_deletes(meta: &[u8], deleted: &DeletedDocs, scratch: &ScratchDirectory) -> Result<Vec<u8>> {
    let mut changed = meta.to_vec();
    for (path, data) in deleted.overlay(meta)? {
        if path == Path::new("meta.json") {
            changed = data;
        } else {
            scratch.put(&path, data).map_err(index_err)?;
        }
    }
    Ok(changed)
}

/// The files of a split that others have by the same name.
#[derive(Debug, Default)]
pub struct Unpacked {
    /// `meta.json`
    pub meta: Vec<u8>,
    /// What it says about its nested objects, if it has any.
    pub levels: Option<Vec<u8>>,
}

impl Unpacked {
    /// Where to put the file `name`, if it is one of them.
    fn place(&mut self, name: &str) -> Option<&mut Vec<u8>> {
        match name {
            "meta.json" => Some(&mut self.meta),
            LEVELS_FILE => Some(self.levels.insert(Vec::new())),
            _ => None,
        }
    }

    fn complete(self) -> Result<Self> {
        match self.meta.is_empty() {
            true => Err(Error::Index("split has no meta.json".into())),
            false => Ok(self),
        }
    }
}

/// Writes a split's index files into `scratch`, except those that are returned
/// so the caller can combine several splits into one index.
pub fn unpack_split(data: &[u8], footer_offset: u64, scratch: &ScratchDirectory) -> Result<Unpacked> {
    let (footer, _) = Footer::parse(&data[footer_offset as usize..])?;
    let mut unpacked = Unpacked::default();
    for file in &footer.files {
        let bytes = &data[file.start as usize..file.end as usize];
        match unpacked.place(&file.name) {
            Some(place) => *place = bytes.to_vec(),
            None => scratch.put(Path::new(&file.name), bytes.to_vec()).map_err(index_err)?,
        }
    }
    unpacked.complete()
}

/// Like [`unpack_split`], reading the split from a local file without
/// loading it into memory.
pub fn unpack_split_file(split: &Path, footer_offset: u64, scratch: &ScratchDirectory) -> Result<Unpacked> {
    let mut source = File::open(split).map_err(index_err)?;
    let mut tail = Vec::new();
    source.seek(SeekFrom::Start(footer_offset)).map_err(index_err)?;
    source.read_to_end(&mut tail).map_err(index_err)?;
    let (footer, _) = Footer::parse(&tail)?;
    drop(tail);
    let mut unpacked = Unpacked::default();
    for file in &footer.files {
        source.seek(SeekFrom::Start(file.start)).map_err(index_err)?;
        let mut section = (&mut source).take(file.end - file.start);
        match unpacked.place(&file.name) {
            Some(place) => {
                section.read_to_end(place).map_err(index_err)?;
            }
            None => scratch.receive(Path::new(&file.name), file.end - file.start, &mut section)?,
        }
    }
    unpacked.complete()
}
