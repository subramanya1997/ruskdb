//! What the data of an index takes up, by field and kind.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use ruskdb_common::{Error, FieldType, Result};
use ruskdb_metastore::Manifest;
use ruskdb_split::SegmentVectors;
use tantivy::space_usage::PerFieldSpaceUsage;

use super::{SearchService, join_err};

/// Bytes of an index, summed over its splits.
#[derive(Debug, Default)]
pub struct DiskUsage {
    /// The compressed documents.
    pub store: u64,
    /// Everything listed here.
    pub total: u64,
    pub fields: BTreeMap<String, FieldUsage>,
}

/// Bytes of a field.
#[derive(Debug, Default, Clone, Copy)]
pub struct FieldUsage {
    /// The dictionary of terms.
    pub terms: u64,
    /// The lists of documents per term.
    pub postings: u64,
    /// Where words are in a text.
    pub positions: u64,
    /// For sorting and aggregations.
    pub columns: u64,
    /// How long each text is.
    pub norms: u64,
    pub vectors: u64,
    /// Whether its terms are numbers, moments, addresses or places.
    pub is_number: bool,
}

impl DiskUsage {
    /// The same with what is kept under a name of its own counted for the
    /// field it belongs to.
    pub fn by_field(&self) -> BTreeMap<&str, FieldUsage> {
        let mut fields: BTreeMap<&str, FieldUsage> = BTreeMap::new();
        for (name, sizes) in &self.fields {
            fields.entry(part_of(name)).or_default().add(sizes);
        }
        fields
    }
}

impl FieldUsage {
    /// What it is searched with, except for vectors.
    pub fn index(&self) -> u64 {
        self.terms + self.postings + self.positions
    }

    pub fn total(&self) -> u64 {
        self.index() + self.columns + self.norms + self.vectors
    }

    pub fn add(&mut self, other: &Self) {
        self.terms += other.terms;
        self.postings += other.postings;
        self.positions += other.positions;
        self.columns += other.columns;
        self.norms += other.norms;
        self.vectors += other.vectors;
        self.is_number |= other.is_number;
    }
}

impl SearchService {
    /// Looks through all splits of an index, but not at what they hold.
    pub async fn disk_usage(&self, manifest: &Arc<Manifest>) -> Result<DiskUsage> {
        let ctx = self.context(manifest).await?;
        let mapper = ctx.builder.mapper();
        let opened = AtomicUsize::new(0);
        let mut usage = DiskUsage::default();
        for split in &manifest.splits {
            let open = self.reader(&manifest.config.name, split, mapper.schema(), &opened).await?;
            let searcher = open.searcher.clone();
            let look = move || -> Result<_> {
                let failed = |e: std::io::Error| Error::Index(e.to_string());
                let mut vectors = Vec::new();
                for segment in searcher.segment_readers() {
                    let id = segment.segment_id().uuid_string();
                    let own = SegmentVectors::open(searcher.index().directory(), &id)?;
                    vectors.extend(own.sizes().map(|(name, bytes)| (name.to_string(), bytes)));
                }
                Ok((searcher.space_usage().map_err(failed)?, vectors))
            };
            let (space, vectors) = tokio::task::spawn_blocking(look).await.map_err(join_err)??;
            usage.total += space.total().get_bytes();
            for (name, bytes) in vectors {
                usage.total += bytes;
                usage.fields.entry(name).or_default().vectors += bytes;
            }
            for segment in space.segments() {
                usage.store += segment.store().total().get_bytes();
                let mut add = |per_field: &PerFieldSpaceUsage, kind: fn(&mut FieldUsage) -> &mut u64| {
                    for field in per_field.fields() {
                        let sizes = usage.fields.entry(field.field_name().to_string()).or_default();
                        *kind(sizes) += field.total().get_bytes();
                    }
                };
                add(segment.termdict(), |sizes| &mut sizes.terms);
                add(segment.postings(), |sizes| &mut sizes.postings);
                add(segment.positions(), |sizes| &mut sizes.positions);
                add(segment.fast_fields(), |sizes| &mut sizes.columns);
                add(segment.fieldnorms(), |sizes| &mut sizes.norms);
            }
        }
        for (name, sizes) in &mut usage.fields {
            let words = [FieldType::Text, FieldType::Keyword, FieldType::Boolean, FieldType::Binary];
            let field = mapper.field(part_of(name));
            sizes.is_number = field.is_some_and(|(_, field_type)| !words.contains(&field_type));
        }
        Ok(usage)
    }
}

fn part_of(name: &str) -> &str {
    name.split_once("..").map_or(name, |(field, _)| field)
}
