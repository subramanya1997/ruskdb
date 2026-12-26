//! What documents have been given for their nested objects, for scripts,
//! which know no more than the segment that the objects are in.

use std::ops::ControlFlow;
use std::sync::Arc;

use ruskdb_common::{Error, Result};
use ruskdb_split::{SourceVectors, read_error};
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
    last: Option<Last>,
    around: SegmentId,
    vectors: Option<Arc<SourceVectors>>,
}

/// A document that has been read.
struct Last {
    document: DocId,
    /// Whether the objects have their vectors.
    is_whole: bool,
    objects: Vec<Map<String, Value>>,
}

impl Given {
    pub fn open(levels: Arc<Levels>, level: usize, segment: SegmentId) -> Result<Self> {
        let missing = || Error::Index("a nested object is in no document".into());
        let ordinal = levels.ordinal(level, segment).ok_or_else(missing)?;
        let (around, way) = levels.home(level, ordinal)?.ok_or_else(missing)?;
        let around = levels.documents().segment_reader(around);
        let store = around.get_store_reader(STORE_BLOCKS);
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
        Ok(Self { way, store, path, steps, last: None, around: around.segment_id(), vectors: None, levels })
    }

    /// An object within what says where it is. Without anything in it if the
    /// source is not kept, and without vectors unless it is to be `whole`.
    pub fn of(&mut self, object: DocId, whole: bool) -> Result<Value> {
        let document = self.way.parent(object);
        let is_known = |last: &Last| last.document == document && last.is_whole >= whole;
        if !self.last.as_ref().is_some_and(is_known) {
            self.last = Some(Last { document, is_whole: whole, objects: self.read(document, whole)? });
        }
        let place = (object - self.way.first(document)) as usize;
        let found = self.last.as_ref().and_then(|last| last.objects.get(place));
        Ok(found.map_or_else(|| Map::new().into(), |found| wrapped(&self.path, found)))
    }

    /// The objects of a document in the order in which they are indexed.
    fn read(&mut self, document: DocId, whole: bool) -> Result<Vec<Map<String, Value>>> {
        let stored: TantivyDocument = self.store.get(document).map_err(read_error)?;
        let (levels, vectors) = (&self.levels, &mut self.vectors);
        let open = || {
            if let Some(vectors) = vectors {
                return Ok(vectors.clone());
            }
            let directory = levels.documents().index().directory();
            let opened = SourceVectors::open(directory, &self.around.uuid_string())?;
            Ok(vectors.insert(Arc::new(opened)).clone())
        };
        let mapper = levels.mapper();
        let wanted = |name: &str| whole || mapper.is_shared(name);
        let Some(raw) = mapper.source_of(&stored, document, wanted, open)? else { return Ok(Vec::new()) };
        let mut objects = vec![serde_json::from_str(&raw).map_err(Error::internal)?];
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
