//! The nested objects of an open split.

use std::collections::HashMap;
use std::ops::Range;
use std::path::Path;
use std::sync::{Arc, LazyLock, OnceLock, Weak};

use parking_lot::RwLock;
use ruskdb_common::{Error, Result};
use ruskdb_split::{DocMapper, Links, SplitDirectory, SplitLevel, read_error};
use tantivy::directory::Directory;
use tantivy::index::SegmentId;
use tantivy::{DocId, Executor, ReloadPolicy, Searcher, SegmentOrdinal, SegmentReader};

use crate::leaf::SplitStats;
use crate::together::Split;

/// Queries are given a searcher and nothing else, so what belongs to one is
/// found by where it is in memory. Only splits with nested objects are here.
static ATTACHED: LazyLock<RwLock<HashMap<usize, Weak<Levels>>>> = LazyLock::new(Default::default);

fn place_of(searcher: &Searcher) -> usize {
    std::ptr::from_ref(searcher.index()) as usize
}

/// Keeps the nested objects of a split known to queries on `searcher`.
pub(crate) struct Attached {
    place: usize,
    levels: Weak<Levels>,
    /// Keeps the place from being given to another one.
    _searcher: Searcher,
}

impl Attached {
    fn new(searcher: &Searcher, levels: Weak<Levels>) -> Self {
        let place = place_of(searcher);
        ATTACHED.write().insert(place, levels.clone());
        Self { place, levels, _searcher: searcher.clone() }
    }

    pub fn levels(&self) -> Option<Arc<Levels>> {
        self.levels.upgrade()
    }
}

impl Drop for Attached {
    fn drop(&mut self) {
        ATTACHED.write().remove(&self.place);
    }
}

/// The nested objects of the split that `searcher` is of, or in which its
/// objects are. `None` if there are none.
pub(crate) fn levels_of(searcher: &Searcher) -> tantivy::Result<Option<Arc<Levels>>> {
    if let Some(levels) = ATTACHED.read().get(&place_of(searcher)).and_then(Weak::upgrade) {
        return Ok(Some(levels));
    }
    // Better than to find nothing where there is something.
    match searcher.index().directory().exists(Path::new(ruskdb_split::LEVELS_FILE))? {
        true => {
            Err(tantivy::TantivyError::InternalError("the nested objects of a split are not open".into()))
        }
        false => Ok(None),
    }
}

/// The nested objects of a split, by the numbers their levels have in the
/// mapping. A level is opened once somebody asks for it.
pub(crate) struct Levels {
    mapper: Arc<DocMapper>,
    documents: Searcher,
    pool: Option<Arc<rayon::ThreadPool>>,
    /// `None` where the split has no such objects.
    levels: Vec<Option<(SplitLevel, OnceLock<Arc<OpenLevel>>)>>,
    this: Weak<Self>,
}

/// The objects at one path.
pub(crate) struct OpenLevel {
    pub stats: Arc<SplitStats>,
    /// The segments with the objects of those of the level around.
    segments: HashMap<SegmentId, (SegmentOrdinal, Links)>,
}

impl Levels {
    pub fn open(
        directory: &SplitDirectory,
        documents: &Searcher,
        mapper: &Arc<DocMapper>,
        pool: Option<Arc<rayon::ThreadPool>>,
    ) -> Result<Option<Arc<Self>>> {
        if mapper.levels().is_empty() {
            return Ok(None);
        }
        let held = directory.levels()?;
        if held.is_empty() {
            return Ok(None);
        }
        let mut levels = Vec::with_capacity(mapper.levels().len());
        for level in mapper.levels() {
            let held = held.iter().find(|held| held.path == level.path);
            levels.push(held.map(|held| (held.clone(), OnceLock::new())));
        }
        let (mapper, documents) = (mapper.clone(), documents.clone());
        Ok(Some(Arc::new_cyclic(|this| Self { mapper, documents, pool, levels, this: this.clone() })))
    }

    /// Lets queries on `searcher` find them.
    pub fn attach(&self, searcher: &Searcher) -> Attached {
        Attached::new(searcher, self.this.clone())
    }

    /// What the objects are in.
    pub fn documents(&self) -> &Searcher {
        &self.documents
    }

    pub fn mapper(&self) -> &DocMapper {
        &self.mapper
    }

    /// The segments of the levels that somebody has asked for.
    pub fn opened(&self) -> impl Iterator<Item = SegmentId> {
        let opened = self.levels.iter().flatten().filter_map(|(_, opened)| opened.get());
        let segments = opened.flat_map(|level| level.stats.searcher().segment_readers());
        segments.map(SegmentReader::segment_id)
    }

    /// The place of an open segment of a level, if it is one of this split.
    pub fn ordinal(&self, level: usize, segment: SegmentId) -> Option<SegmentOrdinal> {
        let (_, opened) = self.levels.get(level)?.as_ref()?;
        let segments = opened.get()?.stats.searcher().segment_readers().iter().zip(0..);
        segments.into_iter().find(|(reader, _)| reader.segment_id() == segment).map(|(_, at)| at)
    }

    /// The objects at a path, if there are any.
    pub fn at(&self, path: &str) -> Result<Option<&Arc<OpenLevel>>> {
        match self.mapper.levels().iter().position(|level| *level.path == *path) {
            Some(number) => self.level(number),
            None => Ok(None),
        }
    }

    /// The objects of a level, if there are any. Call from a blocking thread.
    pub fn level(&self, number: usize) -> Result<Option<&Arc<OpenLevel>>> {
        let Some(Some((held, opened))) = self.levels.get(number) else { return Ok(None) };
        if let Some(level) = opened.get() {
            return Ok(Some(level));
        }
        let mapper = &self.mapper.levels()[number].mapper;
        let mut index = held.open(mapper)?;
        if let Some(pool) = &self.pool
            && index.searchable_segment_ids().map_err(read_error)?.len() > 1
        {
            index.set_executor(Executor::ThreadPool(pool.clone()));
        }
        let reader = index.reader_builder().reload_policy(ReloadPolicy::Manual).try_into();
        let searcher = reader.map_err(read_error)?.searcher();
        let ids: HashMap<String, SegmentOrdinal> = searcher
            .segment_readers()
            .iter()
            .zip(0..)
            .map(|(segment, ordinal)| (segment.segment_id().uuid_string(), ordinal))
            .collect();
        let mut segments = HashMap::new();
        for (around, segment) in held.segments() {
            let around = SegmentId::from_uuid_string(around).map_err(Error::internal)?;
            let ordinal = *ids.get(segment).ok_or_else(|| {
                Error::Index(format!("the nested objects of segment {} are missing", around.uuid_string()))
            })?;
            segments.insert(around, (ordinal, held.links(segment)?));
        }
        let stats = Arc::new(SplitStats::of(Split::new(searcher)?.among(self)));
        Ok(Some(opened.get_or_init(|| Arc::new(OpenLevel { stats, segments }))))
    }

    /// How to get from what is in `segment`, which is of the level `around`
    /// or of the documents, to the objects of the level `to` in it. `None`
    /// if it has none of these.
    pub fn way(&self, around: Option<usize>, to: usize, segment: SegmentId) -> Result<Option<Way>> {
        // From the inside out.
        let mut numbers = vec![to];
        while let Some(above) = self.mapper.levels()[numbers[numbers.len() - 1]].above {
            if Some(above) == around {
                break;
            }
            numbers.push(above);
        }
        let mut steps = Vec::with_capacity(numbers.len());
        let (mut id, mut last) = (segment, 0);
        for number in numbers.into_iter().rev() {
            let Some(level) = self.level(number)? else { return Ok(None) };
            let Some((ordinal, links)) = level.segments.get(&id) else { return Ok(None) };
            steps.push(links.clone());
            last = *ordinal;
            id = level.stats.searcher().segment_reader(last).segment_id();
        }
        Ok(Some(Way { steps, segment: last }))
    }
}

impl Levels {
    /// The segment of the documents that have the objects in one of a level,
    /// and the way from there.
    pub fn home(&self, level: usize, segment: SegmentOrdinal) -> Result<Option<(SegmentOrdinal, Way)>> {
        for (reader, ordinal) in self.documents.segment_readers().iter().zip(0..) {
            if let Some(way) = self.way(None, level, reader.segment_id())?
                && way.segment == segment
            {
                return Ok(Some((ordinal, way)));
            }
        }
        Ok(None)
    }
}

impl OpenLevel {
    pub fn segment(&self, way: &Way) -> &SegmentReader {
        self.stats.searcher().segment_reader(way.segment)
    }
}

/// The links from the parents in a segment to the objects in them, or to
/// those in the objects in them.
#[derive(Clone)]
pub(crate) struct Way {
    /// From the outside in.
    steps: Vec<Links>,
    /// The segment the objects are in.
    pub segment: SegmentOrdinal,
}

impl Way {
    pub fn parent(&self, object: DocId) -> DocId {
        self.steps.iter().rev().fold(object, |object, links| links.parent(object))
    }

    /// Puts the parents of `objects` in their place.
    pub fn parents(&self, objects: &mut [DocId], room: &mut Vec<u64>) {
        room.resize(objects.len(), 0);
        for links in self.steps.iter().rev() {
            links.parents(objects, room);
            objects.iter_mut().zip(&*room).for_each(|(object, parent)| *object = *parent as DocId);
        }
    }

    /// The first object of `parent` or of one after it, or the number of
    /// objects if there is none.
    pub fn first(&self, parent: DocId) -> DocId {
        self.steps.iter().fold(parent, |parent, links| links.first(parent))
    }

    pub fn objects(&self, parent: DocId) -> Range<DocId> {
        self.first(parent)..self.first(parent.saturating_add(1))
    }

    pub fn num_objects(&self) -> DocId {
        self.steps.last().map_or(0, Links::num_objects)
    }

    /// The places of an object among those in what it is in, from the
    /// outside in.
    pub fn offsets(&self, object: DocId) -> Vec<DocId> {
        let mut offsets = Vec::with_capacity(self.steps.len());
        let mut object = object;
        for links in self.steps.iter().rev() {
            let parent = links.parent(object);
            offsets.push(object - links.first(parent));
            object = parent;
        }
        offsets.reverse();
        offsets
    }
}
