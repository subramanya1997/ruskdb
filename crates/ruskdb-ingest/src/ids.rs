//! Finds documents by `_id` in splits already published.
//!
//! Writing a document whose id exists replaces the old one, so every commit
//! has to know which live splits hold any of its ids. Most hold none: a small
//! filter per split answers that from memory, and only ids it lets through
//! are looked up in the split's dictionary.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;
use std::time::Duration;

use ruskdb_common::{Error, Result};
use ruskdb_metastore::{Metastore, SplitMeta, VersionsMeta, split_key};
use ruskdb_split::{DeletedDocs, ID_FIELD, SplitCache, SplitDirectory, SplitNumbers, Versions, read_error};
use ruskdb_storage::Storage;
use tantivy::schema::{Field, IndexRecordOption, Value};
use tantivy::{DocAddress, DocId, DocSet, Index, ReloadPolicy, Searcher, TERMINATED, TantivyDocument, Term};

/// Memory for the filters of all splits.
const FILTER_BYTES: u64 = 256 << 20;
/// Memory for lists of deleted documents.
const LIST_BYTES: u64 = 64 << 20;

/// A Bloom filter over ids: `false` is certain, `true` is wrong for about
/// one absent id in a hundred.
struct Filter {
    words: Vec<u64>,
}

impl Filter {
    const BITS_PER_ID: usize = 10;
    const PROBES: u64 = 6;

    fn with_capacity(ids: usize) -> Self {
        Self { words: vec![0; (ids.max(1) * Self::BITS_PER_ID).div_ceil(64)] }
    }

    fn bits(&self, id: &str) -> impl Iterator<Item = (usize, u64)> + use<> {
        let mut hasher = DefaultHasher::new();
        id.hash(&mut hasher);
        let first = hasher.finish();
        // The rest of the probes are steps of a second, odd hash.
        0xa5u8.hash(&mut hasher);
        let (step, total) = (hasher.finish() | 1, self.words.len() as u64 * 64);
        (0..Self::PROBES).map(move |i| {
            let bit = first.wrapping_add(i.wrapping_mul(step)) % total;
            ((bit / 64) as usize, 1u64 << (bit % 64))
        })
    }

    fn insert(&mut self, id: &str) {
        for (word, bit) in self.bits(id) {
            self.words[word] |= bit;
        }
    }

    fn may_contain(&self, id: &str) -> bool {
        self.bits(id).all(|(word, bit)| self.words[word] & bit != 0)
    }
}

/// A document found in a split.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct At {
    pub segment: String,
    pub doc: DocId,
    pub version: u64,
}

/// Where documents are in one split, by id. An index from before ids were
/// unique may hold several documents of one id.
pub(crate) type Found = HashMap<String, Vec<At>>;

/// A split open for reading.
#[derive(Clone)]
pub(crate) struct Opened {
    /// Every document of the split, deleted or not.
    pub searcher: Searcher,
    pub numbers: Arc<SplitNumbers>,
}

/// Splits open for looking up ids, shared by the indexers and compactions of
/// a node. Splits never change once they are committed, so nothing here has
/// to be read again.
pub struct SplitLookup {
    storage: Storage,
    metastore: Metastore,
    split_cache: Option<Arc<SplitCache>>,
    open: moka::future::Cache<String, Opened>,
    filters: moka::future::Cache<String, Arc<Filter>>,
    lists: moka::future::Cache<String, Arc<DeletedDocs>>,
}

impl std::fmt::Debug for SplitLookup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SplitLookup").field("open", &self.open.entry_count()).finish_non_exhaustive()
    }
}

impl SplitLookup {
    pub fn new(storage: Storage, metastore: Metastore, split_cache: Option<Arc<SplitCache>>) -> Self {
        Self {
            storage,
            metastore,
            split_cache,
            // An open split keeps its file on disk even once the local cache
            // has deleted it.
            open: moka::future::Cache::builder()
                .max_capacity(1024)
                .time_to_idle(Duration::from_secs(120))
                .build(),
            filters: moka::future::Cache::builder()
                .weigher(|_, filter: &Arc<Filter>| (filter.words.len() * 8).min(u32::MAX as usize) as u32)
                .max_capacity(FILTER_BYTES)
                .build(),
            lists: moka::future::Cache::builder()
                .weigher(|_, list: &Arc<DeletedDocs>| (list.len() * 8 + 64).min(u32::MAX as u64) as u32)
                .max_capacity(LIST_BYTES)
                .build(),
        }
    }

    /// Lets go of splits that are not, or no longer, part of the index.
    pub(crate) async fn forget(&self, splits: &[SplitMeta]) {
        for split in splits {
            self.open.invalidate(&split.id).await;
            self.filters.invalidate(&split.id).await;
        }
        self.open.run_pending_tasks().await;
    }

    /// Closes every split. They are opened again when needed.
    pub(crate) async fn close_all(&self) {
        self.open.invalidate_all();
        self.open.run_pending_tasks().await;
    }

    /// Whether this node has a copy of the split.
    pub(crate) fn is_local(&self, index: &str, split: &SplitMeta) -> bool {
        let local = self.split_cache.as_ref().and_then(|cache| cache.get(index, &split.id));
        local.is_some_and(|local| local.len() as u64 == split.size_bytes)
    }

    pub(crate) async fn versions(&self, index: &str, split: &SplitMeta) -> Result<Versions> {
        match &split.versions {
            None => Ok(Versions::default()),
            Some(VersionsMeta::Few(runs)) => Ok(Versions::from_runs(runs)),
            Some(VersionsMeta::Listed(id)) => self.metastore.read_list(index, id, Versions::from_bytes).await,
        }
    }

    pub(crate) async fn opened(&self, index: &str, split: &SplitMeta) -> Result<Opened> {
        let open = async {
            let key = split_key(index, &split.id);
            let local = self.split_cache.as_ref().and_then(|cache| cache.get(index, &split.id));
            let storage = self.storage.clone();
            let directory = match local {
                Some(local) if local.len() as u64 == split.size_bytes => {
                    SplitDirectory::open_local(storage, &key, split.footer_offset, local)?
                }
                _ => SplitDirectory::open(storage, &key, split.size_bytes, split.footer_offset).await?,
            };
            let versions = self.versions(index, split).await?;
            let first_seq_no = split.first_seq_no;
            tokio::task::spawn_blocking(move || {
                let index = Index::open(directory.clone()).map_err(read_error)?;
                let reader = index.reader_builder().reload_policy(ReloadPolicy::Manual);
                let reader: tantivy::IndexReader = reader.try_into().map_err(read_error)?;
                let searcher = reader.searcher();
                let segments = searcher.segment_readers();
                let numbers = SplitNumbers::open(&directory, segments, first_seq_no, versions)?;
                Ok(Opened { searcher, numbers: Arc::new(numbers) })
            })
            .await
            .map_err(Error::internal)?
        };
        self.open.try_get_with(split.id.clone(), open).await.map_err(|e: Arc<Error>| (*e).clone())
    }

    /// The documents of the split that hold any of `ids`, which must be
    /// sorted.
    pub(crate) async fn find(&self, index: &str, split: &SplitMeta, ids: Arc<Vec<String>>) -> Result<Found> {
        if ids.is_empty() {
            return Ok(Found::new());
        }
        let opened = self.opened(index, split).await?;
        let reading = opened.searcher.clone();
        let build = async {
            tokio::task::spawn_blocking(move || filter_of(&reading)).await.map_err(Error::internal)?
        };
        let filter =
            self.filters.try_get_with(split.id.clone(), build).await.map_err(|e: Arc<Error>| (*e).clone())?;
        tokio::task::spawn_blocking(move || {
            let likely: Vec<&str> =
                ids.iter().map(String::as_str).filter(|id| filter.may_contain(id)).collect();
            if likely.is_empty() { Ok(Found::new()) } else { locate(&opened, &likely) }
        })
        .await
        .map_err(Error::internal)?
    }

    /// Which of the split's documents are deleted.
    pub(crate) async fn deleted(&self, index: &str, split: &SplitMeta) -> Result<Arc<DeletedDocs>> {
        let Some(meta) = &split.deletes else { return Ok(Arc::default()) };
        let load = async { self.metastore.read_deletes(index, meta, DeletedDocs::read).await.map(Arc::new) };
        self.lists.try_get_with(meta.id.clone(), load).await.map_err(|e: Arc<Error>| (*e).clone())
    }

    /// Remembers a list this node has just written.
    pub(crate) async fn remember(&self, deletes_id: &str, deleted: Arc<DeletedDocs>) {
        self.lists.insert(deletes_id.to_string(), deleted).await;
    }

    /// The ids of some of the split's documents, sorted.
    pub(crate) async fn ids_of(
        &self,
        index: &str,
        split: &SplitMeta,
        docs: DeletedDocs,
    ) -> Result<Vec<String>> {
        let searcher = self.opened(index, split).await?.searcher;
        tokio::task::spawn_blocking(move || {
            let field = id_field(&searcher)?;
            let segments = searcher.segment_readers().iter().enumerate();
            let ordinals: HashMap<String, u32> =
                segments.map(|(ordinal, s)| (s.segment_id().uuid_string(), ordinal as u32)).collect();
            let mut ids = Vec::with_capacity(docs.len() as usize);
            for (segment, doc) in docs.iter() {
                let ordinal = ordinals.get(segment).ok_or_else(|| Error::Index("unknown segment".into()))?;
                let doc: TantivyDocument =
                    searcher.doc(DocAddress::new(*ordinal, doc)).map_err(read_error)?;
                ids.extend(doc.get_first(field).and_then(|v| v.as_str()).map(str::to_owned));
            }
            ids.sort_unstable();
            ids.dedup();
            Ok(ids)
        })
        .await
        .map_err(Error::internal)?
    }
}

fn id_field(searcher: &Searcher) -> Result<Field> {
    searcher.schema().get_field(ID_FIELD).map_err(read_error)
}

fn filter_of(searcher: &Searcher) -> Result<Arc<Filter>> {
    let field = id_field(searcher)?;
    let docs: usize = searcher.segment_readers().iter().map(|s| s.max_doc() as usize).sum();
    let mut filter = Filter::with_capacity(docs);
    for segment in searcher.segment_readers() {
        let inverted = segment.inverted_index(field).map_err(read_error)?;
        let mut terms = inverted.terms().stream().map_err(read_error)?;
        while terms.advance() {
            if let Ok(id) = std::str::from_utf8(terms.key()) {
                filter.insert(id);
            }
        }
    }
    Ok(Arc::new(filter))
}

fn locate(opened: &Opened, ids: &[&str]) -> Result<Found> {
    let Opened { searcher, numbers } = opened;
    let field = id_field(searcher)?;
    let mut found = Found::new();
    for segment in searcher.segment_readers() {
        let versions = (!numbers.all_first_versions()).then(|| numbers.of(segment)).transpose()?;
        let name = segment.segment_id().uuid_string();
        let inverted = segment.inverted_index(field).map_err(read_error)?;
        let mut record = |id: &str, info: &tantivy::postings::TermInfo| -> Result<()> {
            let mut docs =
                inverted.read_postings_from_terminfo(info, IndexRecordOption::Basic).map_err(read_error)?;
            while docs.doc() != TERMINATED {
                let doc = docs.doc();
                let version = versions.as_ref().map_or(1, |versions| versions.get(doc).version);
                found.entry(id.to_string()).or_default().push(At { segment: name.clone(), doc, version });
                docs.advance();
            }
            Ok(())
        };
        // Each lookup unpacks a block of the dictionary; past a point it is
        // cheaper to read the whole dictionary alongside the sorted ids.
        if ids.len() * 32 > segment.max_doc() as usize {
            let mut terms = inverted.terms().stream().map_err(read_error)?;
            let mut wanted = ids.iter().peekable();
            while terms.advance() {
                while wanted.next_if(|id| str::as_bytes(id) < terms.key()).is_some() {}
                let Some(id) = wanted.peek() else { break };
                if str::as_bytes(id) == terms.key() {
                    record(id, terms.value())?;
                }
            }
        } else {
            for id in ids {
                let term = Term::from_field_text(field, id);
                if let Some(info) = inverted.get_term_info(&term).map_err(read_error)? {
                    record(id, &info)?;
                }
            }
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::Filter;

    #[test]
    fn filters_never_miss_and_rarely_cry_wolf() {
        let mut filter = Filter::with_capacity(10_000);
        (0..10_000).for_each(|i| filter.insert(&format!("sku-{i}")));
        assert!((0..10_000).all(|i| filter.may_contain(&format!("sku-{i}"))));
        let wrong = (10_000..60_000).filter(|i| filter.may_contain(&format!("sku-{i}"))).count();
        assert!(wrong < 1_500, "{wrong} of 50000");
        assert!(!Filter::with_capacity(0).may_contain("anything"));
    }
}
