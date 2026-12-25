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
use tantivy::directory::{Directory, MmapDirectory};
use tantivy::{Index, ReloadPolicy};

use crate::deletes::DeletedDocs;
use crate::directory::RecordingDirectory;
use crate::index_err;
use crate::numbers::{HOT_TABLE_BYTES, table_path};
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
}

/// A split written to a local file, ready to upload.
pub struct BuiltSplitFile {
    pub path: PathBuf,
    pub size_bytes: u64,
    pub footer_offset: u64,
    pub num_docs: u64,
}

/// Packs the committed tantivy index in `dir` into a split held in memory.
/// For large indexes use [`build_split_file`], which never holds the split
/// in memory.
pub fn build_split(dir: &Path) -> Result<BuiltSplit> {
    let mut data = Vec::new();
    let layout = write_split(dir, &mut data)?;
    Ok(BuiltSplit { data: Bytes::from(data), footer_offset: layout.footer_offset, num_docs: layout.num_docs })
}

/// Packs the committed tantivy index in `dir` into a split at `out`,
/// streaming from the index files.
pub fn build_split_file(dir: &Path, out: &Path) -> Result<BuiltSplitFile> {
    let mut writer = BufWriter::with_capacity(1 << 20, File::create(out).map_err(index_err)?);
    let layout = write_split(dir, &mut writer)?;
    // No fsync: this is a scratch file, read back once and deleted. The
    // bucket is what makes the split durable.
    writer.into_inner().map_err(index_err)?;
    Ok(BuiltSplitFile {
        path: out.to_path_buf(),
        size_bytes: layout.size_bytes,
        footer_offset: layout.footer_offset,
        num_docs: layout.num_docs,
    })
}

struct Layout {
    size_bytes: u64,
    footer_offset: u64,
    num_docs: u64,
}

fn write_split(dir: &Path, out: &mut impl Write) -> Result<Layout> {
    let recorder = RecordingDirectory::new(MmapDirectory::open(dir).map_err(index_err)?);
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
    names.retain(|name| dir.join(name).is_file());
    names.sort();

    // Replay what a searcher does on open, recording every byte range read.
    let reader = index.reader_builder().reload_policy(ReloadPolicy::Manual).try_into().map_err(index_err)?;
    let searcher: tantivy::Searcher = reader.searcher();
    for segment in searcher.segment_readers() {
        for (field, entry) in index.schema().fields() {
            if entry.is_indexed() {
                segment.inverted_index(field).map_err(index_err)?;
            }
        }
        segment.get_store_reader(1).map_err(index_err)?;
        let table = table_path(&segment.segment_id().uuid_string());
        if std::fs::metadata(dir.join(&table)).is_ok_and(|table| table.len() <= HOT_TABLE_BYTES) {
            recorder.atomic_read(&table).map_err(index_err)?;
        }
        SegmentVectors::open(index.directory(), &segment.segment_id().uuid_string())?;
    }
    let recorded = recorder.take();
    drop(searcher);

    let mut written = 0u64;
    let mut files = Vec::with_capacity(names.len());
    for name in &names {
        let mut file = File::open(dir.join(name)).map_err(index_err)?;
        let len = std::io::copy(&mut file, out).map_err(index_err)?;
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
    let mut buffer = Vec::new();
    for (i, mut ranges) in by_file {
        ranges.sort_by_key(|r| r.start);
        let mut merged: Vec<Range<usize>> = Vec::new();
        for r in ranges {
            match merged.last_mut() {
                Some(last) if r.start <= last.end => last.end = last.end.max(r.end),
                _ => merged.push(r),
            }
        }
        let mut file = File::open(dir.join(&names[i])).map_err(index_err)?;
        for r in merged {
            buffer.resize(r.len(), 0);
            file.seek(SeekFrom::Start(r.start as u64)).map_err(index_err)?;
            file.read_exact(&mut buffer).map_err(index_err)?;
            out.write_all(&buffer).map_err(index_err)?;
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

    Ok(Layout { size_bytes: written, footer_offset, num_docs })
}

/// Marks `deleted` as deleted in the index files a split was unpacked to, so
/// merging leaves those documents out. `meta` is what unpacking returned;
/// the result takes its place.
pub fn apply_deletes(meta: &[u8], deleted: &DeletedDocs, dir: &Path) -> Result<Vec<u8>> {
    let mut changed = meta.to_vec();
    for (path, data) in deleted.overlay(meta)? {
        if path == Path::new("meta.json") {
            changed = data;
        } else {
            std::fs::write(dir.join(path), data).map_err(index_err)?;
        }
    }
    Ok(changed)
}

/// Writes a split's index files into `dir`, except `meta.json`, which is
/// returned so the caller can combine several splits into one index.
pub fn unpack_split(data: &[u8], footer_offset: u64, dir: &Path) -> Result<Vec<u8>> {
    let (footer, _) = Footer::parse(&data[footer_offset as usize..])?;
    let mut meta = None;
    for file in &footer.files {
        let bytes = &data[file.start as usize..file.end as usize];
        if file.name == "meta.json" {
            meta = Some(bytes.to_vec());
        } else {
            std::fs::write(dir.join(&file.name), bytes).map_err(index_err)?;
        }
    }
    meta.ok_or_else(|| Error::Index("split has no meta.json".into()))
}

/// Like [`unpack_split`], reading the split from a local file without
/// loading it into memory.
pub fn unpack_split_file(split: &Path, footer_offset: u64, dir: &Path) -> Result<Vec<u8>> {
    let mut source = File::open(split).map_err(index_err)?;
    let mut tail = Vec::new();
    source.seek(SeekFrom::Start(footer_offset)).map_err(index_err)?;
    source.read_to_end(&mut tail).map_err(index_err)?;
    let (footer, _) = Footer::parse(&tail)?;
    drop(tail);
    let mut meta = None;
    for file in &footer.files {
        source.seek(SeekFrom::Start(file.start)).map_err(index_err)?;
        let mut section = (&mut source).take(file.end - file.start);
        if file.name == "meta.json" {
            let mut bytes = Vec::new();
            section.read_to_end(&mut bytes).map_err(index_err)?;
            meta = Some(bytes);
        } else {
            let mut target = File::create(dir.join(&file.name)).map_err(index_err)?;
            let copied = std::io::copy(&mut section, &mut target).map_err(index_err)?;
            if copied != file.end - file.start {
                return Err(Error::Index(format!("split file is truncated at {}", file.name)));
            }
        }
    }
    meta.ok_or_else(|| Error::Index("split has no meta.json".into()))
}
