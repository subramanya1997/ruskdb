//! What documents have been given for their nested objects, for scripts,
//! which know no more than the segment that the objects are in.

use std::ops::ControlFlow;
use std::sync::Arc;

use ruskdb_common::{Error, Result};
use ruskdb_split::read_error;
use serde_json::{Map, Value};
use tantivy::index::SegmentId;
use tantivy::store::StoreReader;
use tantivy::{DocId, TantivyDocument};

use super::inner::{each_object, rest_of, wrapped};
use super::levels::{Levels, Way};

/// Blocks of stored documents that are at hand.
const STORE_BLOCKS: usize = 2;

/// The objects in a segment of a level. They are best asked for in order.
pub(crate) struct Given {
    levels: Arc<Levels>,
    way: Way,
    store: StoreReader,
    path: String,
    /// The paths that lead there, each from the one before.
    steps: Vec<String>,
    /// A document with its objects.
    last: Option<(DocId, Vec<Map<String, Value>>)>,
}

impl Given {
    pub fn open(levels: Arc<Levels>, level: usize, segment: SegmentId) -> Result<Self> {
        let missing = || Error::Index("a nested object is in no document".into());
        let ordinal = levels.ordinal(level, segment).ok_or_else(missing)?;
        let (around, way) = levels.home(level, ordinal)?.ok_or_else(missing)?;
        let store = levels.documents().segment_reader(around).get_store_reader(STORE_BLOCKS);
        let store = store.map_err(read_error)?;
        let mut paths = vec![&*levels.mapper().levels()[level].path];
        let mut above = levels.mapper().levels()[level].above;
        while let Some(number) = above {
            paths.push(&levels.mapper().levels()[number].path);
            above = levels.mapper().levels()[number].above;
        }
        let path = paths[0].to_string();
        let outer = paths.iter().skip(1).map(|path| Some(*path)).chain([None]);
        let step = |(path, outer): (&&str, Option<&str>)| {
            outer.and_then(|outer| rest_of(path, outer)).unwrap_or(path).to_string()
        };
        let mut steps: Vec<String> = paths.iter().zip(outer).map(step).collect();
        steps.reverse();
        Ok(Self { way, store, path, steps, last: None, levels })
    }

    /// An object within what says where it is. Without anything in it if the
    /// source is not kept.
    pub fn of(&mut self, object: DocId) -> Result<Value> {
        let document = self.way.parent(object);
        if self.last.as_ref().is_none_or(|(last, _)| *last != document) {
            self.last = Some((document, self.read(document)?));
        }
        let place = (object - self.way.first(document)) as usize;
        let found = self.last.as_ref().and_then(|(_, objects)| objects.get(place));
        Ok(found.map_or_else(|| Map::new().into(), |found| wrapped(&self.path, found)))
    }

    /// The objects of a document in the order in which they are indexed.
    fn read(&self, document: DocId) -> Result<Vec<Map<String, Value>>> {
        let stored: TantivyDocument = self.store.get(document).map_err(read_error)?;
        let Some(raw) = self.levels.mapper().source_of(&stored) else { return Ok(Vec::new()) };
        let mut objects = vec![serde_json::from_str(raw).map_err(Error::internal)?];
        for step in &self.steps {
            let mut further = Vec::new();
            for object in &objects {
                let _ = each_object(object, step, &mut |object| {
                    further.push(object.into_owned());
                    ControlFlow::Continue(())
                });
            }
            objects = further;
        }
        Ok(objects)
    }
}
