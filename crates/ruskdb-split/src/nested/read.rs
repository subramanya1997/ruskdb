//! The nested objects of a split that is being read.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use ruskdb_common::Result;
use tantivy::Index;
use tantivy::directory::Directory;

use super::{LEVELS_FILE, LevelDirectory, LevelFile, LevelsFile, Links};
use crate::directory::{SplitDirectory, widen};
use crate::mapper::DocMapper;
use crate::{index_err, read_error};

/// The objects of a split at one nested path.
#[derive(Debug, Clone)]
pub struct SplitLevel {
    pub path: Arc<str>,
    /// The path of the level around it. `None` if that is the documents.
    pub above: Option<Arc<str>>,
    meta: Vec<u8>,
    segments: BTreeMap<String, String>,
    directory: SplitDirectory,
}

impl SplitDirectory {
    /// The nested objects of the split. Each level comes after the one around
    /// it, and one without objects is not among them.
    pub fn levels(&self) -> Result<Vec<SplitLevel>> {
        let path = Path::new(LEVELS_FILE);
        if !self.exists(path).map_err(read_error)? {
            return Ok(Vec::new());
        }
        let file = LevelsFile::parse(&self.atomic_read(path).map_err(read_error)?)?;
        let level = |LevelFile { path, above, meta, segments }| {
            Ok(SplitLevel {
                path: path.into(),
                above: above.map(Arc::from),
                meta: serde_json::to_vec(&meta).map_err(index_err)?,
                segments,
                directory: self.clone(),
            })
        };
        file.levels.into_iter().map(level).collect()
    }
}

impl SplitLevel {
    /// The index of the objects, seen with the schema of the `mapper` for
    /// them, which may have come to have more fields. Its segments are
    /// opened as those of a split are. Call from a blocking thread.
    pub fn open(&self, mapper: &DocMapper) -> Result<Index> {
        let meta = widen(&self.meta, mapper.schema())?.unwrap_or_else(|| self.meta.clone());
        let directory = LevelDirectory::with_meta(self.directory.clone(), meta);
        let mut index = Index::open(directory).map_err(read_error)?;
        index.set_tokenizers(mapper.tokenizers().clone());
        Ok(index)
    }

    /// The segments of the level around this that have such objects, each
    /// with the one that has them.
    pub fn segments(&self) -> impl Iterator<Item = (&str, &str)> {
        self.segments.iter().map(|(around, segment)| (around.as_str(), segment.as_str()))
    }

    /// The segment that has the objects of those in a segment of the level
    /// around this, if they have any.
    pub fn segment_in(&self, around: &str) -> Option<&str> {
        self.segments.get(around).map(String::as_str)
    }

    /// The links of one of its segments.
    pub fn links(&self, segment: &str) -> Result<Links> {
        Links::open(&self.directory, segment)
    }
}
